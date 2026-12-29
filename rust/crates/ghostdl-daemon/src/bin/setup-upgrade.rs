// SPDX-License-Identifier: GPL-3.0-only
#![windows_subsystem = "windows"]

#[path = "setup/bundle.rs"]
mod bundle;
#[path = "setup/process.rs"]
mod process;
#[path = "setup/registration.rs"]
mod registration;
#[path = "setup/replace.rs"]
mod replace;

use bundle::{Bundle, check_folder, digest, require};
use registration::Registration;
use std::{
    env, fs, io, os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;

fn version(s: &str) -> io::Result<[u32; 3]> {
    let parts = s.split('.').map(str::parse).collect::<Result<Vec<u32>, _>>()
        .map_err(io::Error::other)?;
    parts.try_into().map_err(|_| io::Error::other("invalid installed version"))
}

fn upgrade(root: &Path, stage: &Path, payload: &str, uninstall: &str) -> io::Result<()> {
    require(root.is_absolute() && check_folder(root)? && check_folder(stage)?
        && stage.canonicalize()?.parent() == Some(root.canonicalize()?.as_path()),
        "invalid staging directory")?;
    let _lock = fs::OpenOptions::new().create_new(true).write(true).share_mode(0)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE).open(root.join(".ghost-rs-upgrade.lock"))?;
    let key = Registration::open()?;
    let registered = PathBuf::from(key.read("InstallLocation")?);
    require(registered.canonicalize()? == root.canonicalize()?
        && key.read("DisplayName")? == "Ghost Downloader RS"
        && key.read("UninstallString")? == format!("\"{}\"", registered.join("Uninstall.exe").display()),
        "unexpected installation")?;
    let previous = key.read("DisplayVersion")?;
    let current = env!("CARGO_PKG_VERSION");
    require(version(&previous)? <= version(current)?, "cannot downgrade an installation")?;
    let old_id = key.read("Payload")?;
    let old_uninstaller = key.read("UninstallerSHA256")?;
    let manifest = env::current_exe()?.with_file_name("payload.json");
    let bundle: Bundle = serde_json::from_slice(&fs::read(manifest)?)?;
    require(bundle.id() == payload, "setup manifest mismatch")?;
    let mut old = bundle.installed(root, &previous, &old_id)?;
    bundle.verify_stage(stage, &old)?;
    let mut new = bundle.files.into_iter().collect();
    for (dir, hash, files) in [(root, old_uninstaller.as_str(), &mut old), (stage, uninstall, &mut new)] {
        let actual = digest(&dir.join("Uninstall.exe"))?
            .ok_or_else(|| io::Error::other("missing uninstaller"))?;
        require(actual.eq_ignore_ascii_case(hash), "unexpected uninstaller")?;
        files.insert("Uninstall.exe".to_owned(), actual);
    }
    replace::check_targets(root, &bundle.folders, &old, &new)?;
    process::stop(root).map_err(io::Error::other)?;
    let values = [
        ("UninstallerSHA256", old_uninstaller.as_str(), uninstall),
        ("Payload", old_id.as_str(), payload),
        ("DisplayVersion", previous.as_str(), current),
    ];
    replace::apply(root, stage, &bundle.folders, &old, &new, || {
        for (name, before, _) in values {
            require(key.read(name)? == before, "installation changed during upgrade")?;
        }
        for (index, (name, _, after)) in values.iter().enumerate() {
            if let Err(error) = key.write(name, after) {
                for (name, before, _) in values[..index].iter().rev() {
                    let _ = key.write(name, before);
                }
                return Err(error);
            }
        }
        Ok(())
    })
}

fn main() {
    let args: Vec<_> = env::args().skip(1).collect();
    let [root, stage, payload, uninstall] = args.as_slice() else {
        std::process::exit(2);
    };
    if let Err(reason) = upgrade(Path::new(root), Path::new(stage), payload, uninstall) {
        if let Ok(exe) = env::current_exe() {
            let _ = fs::write(exe.with_file_name("upgrade-error.txt"), reason.to_string());
        }
        std::process::exit(1);
    }
}
