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

    let version = env!("CARGO_PKG_VERSION");
    let numbers = format!("{},{},{},0",
        env!("CARGO_PKG_VERSION_MAJOR"), env!("CARGO_PKG_VERSION_MINOR"), env!("CARGO_PKG_VERSION_PATCH"));
    let resources = format!(r#"1 ICON "{icon_path}"
1 VERSIONINFO
 FILEVERSION {numbers}
 PRODUCTVERSION {numbers}
 FILEOS 0x40004
 FILETYPE 1
 BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904B0"
        BEGIN
            VALUE "FileDescription", "Ghost Downloader RS"
            VALUE "FileVersion", "{version}"
            VALUE "ProductName", "Ghost Downloader RS"
            VALUE "ProductVersion", "{version}"
            VALUE "OriginalFilename", "Ghost-Downloader-RS.exe"
            VALUE "InternalName", "ghostdl-daemon"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x409, 1200
    END
 END
"#);
    fs::write(&rc, resources).expect("Failed to write resource script");

    embed_resource::compile(rc, embed_resource::NONE)
        .manifest_required()
        .expect("Unable to embed application icon");
}
