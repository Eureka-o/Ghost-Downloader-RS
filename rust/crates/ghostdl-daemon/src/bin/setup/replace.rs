// SPDX-License-Identifier: GPL-3.0-only
use super::bundle::{check_folder, digest, require};
use std::{
    collections::BTreeMap,
    fs, io,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
};
use windows_sys::Win32::Storage::FileSystem::MoveFileW;

type Files = BTreeMap<String, String>;

fn move_file(from: &Path, to: &Path) -> io::Result<()> {
    let src: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let dst: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    // std::fs::rename may replace a new file that appeared after validation.
    if unsafe { MoveFileW(src.as_ptr(), dst.as_ptr()) } == 0 {
        return Err(io::Error::other(format!("{}: {}", from.display(), io::Error::last_os_error())));
    }
    Ok(())
}

pub fn check_targets(root: &Path, folders: &[String], old: &Files, new: &Files) -> io::Result<()> {
    for folder in folders {
        check_folder(&root.join(folder))?;
    }
    for name in new.keys() {
        if !old.contains_key(name) {
            require(digest(&root.join(name))?.is_none(), "a new program file conflicts with an existing file")?;
        }
    }
    Ok(())
}

pub fn apply(
    root: &Path,
    stage: &Path,
    folders: &[String],
    old: &Files,
    new: &Files,
    register: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let mut created = Vec::new();
    let mut backups: Vec<(PathBuf, PathBuf, &String)> = Vec::new();
    let mut published: Vec<(PathBuf, PathBuf, &String)> = Vec::new();
    let result = (|| {
        for folder in folders {
            let target = root.join(folder);
            if !check_folder(&target)? {
                fs::create_dir(&target)?;
                created.push(target);
            }
        }
        for (name, hash) in old {
            let path = root.join(name);
            require(digest(&path)?.as_ref() == Some(hash), "program file changed during upgrade")?;
            if new.get(name) == Some(hash) {
                continue;
            }
            let backup = stage.join(format!("saved-{}", backups.len()));
            move_file(&path, &backup)?;
            backups.push((path, backup, hash));
        }
        // Expose the launcher last so it cannot start with half an updated UI.
        let mut changed: Vec<_> = new.iter().filter(|(name, hash)| old.get(*name) != Some(*hash)).collect();
        changed.sort_by_key(|(name, _)| name.eq_ignore_ascii_case("Ghost-Downloader-RS.exe"));
        for (name, hash) in changed {
            let from = stage.join(name);
            let to = root.join(name);
            move_file(&from, &to)?;
            published.push((to, from, hash));
        }
        for (path, _, hash) in &published {
            require(digest(path)?.as_ref() == Some(*hash), "invalid replacement")?;
        }
        register()
    })();

    if let Err(error) = result {
        let mut restored = true;
        for (target, staged, hash) in published.iter().rev() {
            restored &= digest(target).is_ok_and(|v| v.as_ref() == Some(*hash))
                && move_file(target, staged).is_ok();
        }
        for (target, backup, _) in backups.iter().rev() {
            restored &= move_file(backup, target).is_ok();
        }
        for folder in created.iter().rev() {
            let _ = fs::remove_dir(folder);
        }
        if !restored {
            return Err(io::Error::other(format!("{error}; backups retained in {}", stage.display())));
        }
        return Err(error);
    }

    for (_, backup, hash) in backups {
        if digest(&backup).is_ok_and(|value| value.as_ref() == Some(hash)) {
            let _ = fs::remove_file(backup);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;
    use tempfile::tempdir;

    fn fixture(dir: &Path, entries: &[(&str, &str)]) -> Files {
        entries.iter().map(|(name, contents)| {
            let path = dir.join(name);
            fs::write(&path, contents).unwrap();
            (name.to_string(), digest(&path).unwrap().unwrap())
        }).collect()
    }

    #[test]
    fn locked_file_and_registration_failure_restore_previous_files() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let stage = root.join("stage");
        fs::create_dir(&stage).unwrap();
        let old = fixture(root, &[("a", "old"), ("b", "removed")]);
        let new = fixture(&stage, &[("a", "new"), ("c", "added")]);
        fs::write(root.join("other.part"), "mine").unwrap();

        let lock = fs::OpenOptions::new().read(true).share_mode(1).open(root.join("b")).unwrap();
        assert!(apply(root, &stage, &[], &old, &new, || panic!("registration too early")).is_err());
        drop(lock);
        assert!(apply(root, &stage, &[], &old, &new, || Err(io::Error::other("registry"))).is_err());
        assert_eq!(fs::read(root.join("a")).unwrap(), b"old");
        assert_eq!(fs::read(root.join("b")).unwrap(), b"removed");
        assert!(!root.join("c").exists());
        apply(root, &stage, &[], &old, &new, || Ok(())).unwrap();
        assert_eq!(fs::read(root.join("a")).unwrap(), b"new");
        assert_eq!(fs::read(root.join("c")).unwrap(), b"added");
        assert_eq!(fs::read(root.join("other.part")).unwrap(), b"mine");
        assert!(!root.join("b").exists());
    }
}
