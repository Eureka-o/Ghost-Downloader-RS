use std::{env, fs, path::PathBuf};

fn main() {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let icon = root
        .join("../../../app/assets/logo.ico")
        .canonicalize()
        .expect("Missing official app/assets/logo.ico");

    println!("cargo:rerun-if-changed={}", icon.display());

    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let rc = out.join("ghost-downloader.rc");
    let icon_path = icon
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .replace('\\', "/");

    fs::write(&rc, format!("1 ICON \"{icon_path}\"\n")).expect("Failed to write resource script");

    embed_resource::compile(rc, embed_resource::NONE)
        .manifest_required()
        .expect("Unable to embed application icon");
}
