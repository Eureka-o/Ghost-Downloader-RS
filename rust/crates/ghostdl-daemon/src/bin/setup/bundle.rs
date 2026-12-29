// SPDX-License-Identifier: GPL-3.0-only
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, OpenOptions},
    io::{self, BufReader, ErrorKind},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
};

#[derive(Deserialize)]
pub struct Bundle {
    pub folders: Vec<String>,
    pub files: Vec<(String, String)>,
}

fn check_entry(path: &Path, directory: bool) -> io::Result<bool> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || metadata.is_dir() != directory
    {
        return Err(io::Error::other(format!("unexpected entry: {}", path.display())));
    }
    Ok(true)
}

pub fn check_folder(path: &Path) -> io::Result<bool> {
    check_entry(path, true)
}

pub fn digest(path: &Path) -> io::Result<Option<String>> {
    if !check_entry(path, false)? {
        return Ok(None);
    }
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let mut hash = Sha256::new();
    io::copy(&mut BufReader::with_capacity(256 * 1024, file), &mut hash)?;
    Ok(Some(format!("{:x}", hash.finalize())))
}

pub fn require(condition: bool, message: &str) -> io::Result<()> {
    if condition { Ok(()) } else { Err(io::Error::other(message)) }
}

fn folders(files: &[String]) -> Vec<String> {
    let mut paths = BTreeSet::new();
    let mut ordered = Vec::new();
    for name in files {
        for (end, _) in name.match_indices('\\') {
            if paths.insert(&name[..end]) {
                ordered.push(name[..end].to_owned());
            }
        }
    }
    ordered
}

fn legacy_names(first_release: bool) -> Vec<String> {
    // Verified RS installers. 1: only v0.2.1, 2: v0.2.2 and v0.2.3.
    // Never enumerate the user's directory as a payload.
    include_str!("legacy-files.txt").lines()
        .filter_map(|s| match s.split_once(':') {
            Some((prefix, file)) => ((prefix == "1") == first_release).then_some(file),
            None => Some(s),
        })
        .map(str::to_owned)
        .collect()
}

impl Bundle {
    // Rebuild the exact canonical bytes used by build_installer_manifest.py.
    pub fn id(&self) -> String {
        let dirs = self.folders.iter().map(|path| format!("  !insertmacro CheckFolder \"{path}\""));
        let files = self.files.iter().map(|(path, hash)| {
            format!("  !insertmacro ${{action}} \"{path}\" \"{hash}\"")
        });
        let content = dirs.chain(files).collect::<Vec<_>>().join("\n");
        format!("{:x}", Sha256::digest(content.as_bytes()))
    }

    pub fn verify_stage(&self, root: &Path, installed: &BTreeMap<String, String>) -> io::Result<()> {
        for folder in &self.folders {
            require(check_folder(&root.join(folder))?, "missing staged directory")?;
        }
        for (name, hash) in &self.files {
            // Only a verified, identical installed file can stand in for a staged copy.
            if let Some(staged) = digest(&root.join(name))? {
                require(&staged == hash, "staged file mismatch")?;
            } else {
                require(installed.get(name) == Some(hash), "missing replacement file")?;
            }
        }
        Ok(())
    }

    pub fn installed(&self, root: &Path, version: &str, expected: &str) -> io::Result<BTreeMap<String, String>> {
        if self.id() == expected {
            // Repair may recreate missing files, but never replace a modified file.
            let mut present = BTreeMap::new();
            for (name, hash) in &self.files {
                if let Some(actual) = digest(&root.join(name))? {
                    require(&actual == hash, "changed installed file")?;
                    present.insert(name.clone(), actual);
                }
            }
            return Ok(present);
        }
        let (names, dirs) = match version {
            "0.2.1" | "0.2.2" | "0.2.3" => {
                let names = legacy_names(version == "0.2.1");
                let dirs = folders(&names);
                (names, dirs)
            }
            _ => (self.files.iter().map(|(name, _)| name.clone()).collect(), self.folders.clone()),
        };
        for dir in &dirs {
            require(check_folder(&root.join(dir))?, "missing installed directory")?;
        }
        let mut files = Vec::new();
        for name in names {
            let hash = digest(&root.join(&name))?
                .ok_or_else(|| io::Error::other(format!("missing installed file: {name}")))?;
            files.push((name, hash));
        }
        let installed = Self { folders: dirs, files };
        require(installed.id() == expected, "old program files do not match registration")?;
        Ok(installed.files.into_iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skipped_extraction_requires_an_identical_verified_file() {
        let stage = tempfile::tempdir().unwrap();
        let name = "app.dll".to_owned();
        let hash = format!("{:x}", Sha256::digest(b"new"));
        let bundle = Bundle { folders: vec![], files: vec![(name.clone(), hash.clone())] };
        let mut old = BTreeMap::new();
        assert!(bundle.verify_stage(stage.path(), &old).is_err());
        old.insert(name.clone(), format!("{:x}", Sha256::digest(b"old")));
        assert!(bundle.verify_stage(stage.path(), &old).is_err());
        old.insert(name.clone(), hash);
        bundle.verify_stage(stage.path(), &old).unwrap();
        fs::write(stage.path().join(&name), b"changed").unwrap();
        assert!(bundle.verify_stage(stage.path(), &old).is_err());
        fs::write(stage.path().join(&name), b"new").unwrap();
        bundle.verify_stage(stage.path(), &BTreeMap::new()).unwrap();
    }

    #[test]
    fn legacy_inventory_keeps_the_two_distinct_python_layouts() {
        let first = legacy_names(true);
        let later = legacy_names(false);
        assert_eq!((first.len(), later.len()), (85, 81));
        assert_eq!(folders(&first).len(), 52);
        assert_eq!(folders(&first), folders(&later));
        assert!(first.iter().any(|s| s == "ffi.dll"));
        assert!(!later.iter().any(|s| s == "ffi.dll"));
        assert!(later.iter().any(|s| s == "libffi-8.dll"));
    }
}
