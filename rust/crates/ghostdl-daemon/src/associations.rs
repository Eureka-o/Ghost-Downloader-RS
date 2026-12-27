// SPDX-License-Identifier: GPL-3.0-only

//! Explicit per-user registration as a Windows Default apps candidate.

#[path = "associations/input.rs"]
mod input;
#[path = "associations/layout.rs"]
mod layout;
#[path = "associations/registry.rs"]
mod registry;

pub use input::{AssociationInvocation, parse_invocation, validate_invocation};
use ghostdl_core::task::TaskError;
use layout::{Registry, Slot, Value};
use serde::{Deserialize, Serialize};
use std::{path::Path, sync::Mutex};

const APP_URI_ROOT: &str = r"Software\Classes\ghostdownloader";
const APP_URI_COMMAND: &str = r"Software\Classes\ghostdownloader\shell\open\command";

/// Requested declarations. Windows keeps the selected default separately.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct AssociationConfig {
    pub torrent: bool,
    pub magnet: bool,
    pub ed2k: bool,
    pub app_uri: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AssociationKind {
    Torrent,
    Magnet,
    Ed2k,
    AppUri,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AssociationStatus {
    pub available: bool,
    pub registered: AssociationConfig,
    pub conflicted: bool,
}

static OPERATION: Mutex<()> = Mutex::new(());

/// Read only. Call when the user opens or refreshes association settings.
pub fn status() -> Result<AssociationStatus, TaskError> {
    let _operation = OPERATION.lock().unwrap_or_else(|error| error.into_inner());
    let registry = registry::CURRENT_USER;
    let Some(installed) = input::installed(&registry)? else {
        return Ok(AssociationStatus::default());
    };
    layout::status(&registry, &installed.command_path)
}

/// Call from trusted desktop IPC in response to an explicit user action.
/// An installed executable is derived locally. The request supplies no paths.
pub fn apply(config: AssociationConfig) -> Result<AssociationStatus, TaskError> {
    let _operation = OPERATION.lock().unwrap_or_else(|error| error.into_inner());
    let _setup = registry::SetupLock::acquire()?;
    let registry = registry::CURRENT_USER;
    let installed = input::installed(&registry)?.ok_or_else(|| {
        error("association_install", "仅可在可验证的已安装应用中更改关联声明")
    })?;
    layout::check_machine(&registry::LOCAL_MACHINE, config)?;
    let changed = layout::apply(&registry, &installed.command_path, config)?;
    if changed {
        registry::notify();
    }
    layout::status(&registry, &installed.command_path)
}

/// Read live per-user `ghostdownloader://` registration for the current executable.
pub fn app_uri_status() -> Result<bool, TaskError> {
    let _operation = OPERATION.lock().unwrap_or_else(|error| error.into_inner());
    let Some(exe) = validated_app_exe() else {
        return Ok(false);
    };
    Ok(registry::CURRENT_USER
        .read(&Slot::new(APP_URI_COMMAND, ""))?
        .and_then(|value| value.as_text())
        .is_some_and(|command| app_uri_matches_exe(&command, &exe)))
}

/// Register or remove per-user `ghostdownloader://` protocol wake in installed or portable mode.
pub fn apply_app_uri(enabled: bool) -> Result<bool, TaskError> {
    let _operation = OPERATION.lock().unwrap_or_else(|error| error.into_inner());
    if enabled {
        let exe = validated_app_exe()
            .ok_or_else(|| error("association_install", "无法验证当前应用的可执行程序"))?;
        let command = format!("\"{exe}\" \"%1\"");
        registry::write_user_value(APP_URI_ROOT, "", &Value::text("URL:Ghost Downloader RS"))?;
        registry::write_user_value(APP_URI_ROOT, "URL Protocol", &Value::text(""))?;
        registry::write_user_value(APP_URI_COMMAND, "", &Value::text(&command))?;
        registry::notify();
        return Ok(true);
    }
    let Some(command) = registry::CURRENT_USER
        .read(&Slot::new(APP_URI_COMMAND, ""))?
        .and_then(|value| value.as_text())
    else {
        return Ok(false);
    };
    if !is_ghost_app_uri_command(&command) {
        return Ok(false);
    }
    let changed = registry::delete_app_uri_keys()?;
    if changed {
        registry::notify();
    }
    Ok(changed)
}

fn validated_app_exe() -> Option<String> {
    let current = std::env::current_exe().ok()?;
    if !current
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("Ghost-Downloader-RS.exe"))
    {
        return None;
    }
    let raw = current.to_str()?;
    if raw.contains(['%', '"']) || raw.chars().any(char::is_control) {
        return None;
    }
    input::validate_path(&current).ok()?;
    Some(raw.to_owned())
}

fn parse_app_uri_exe(command: &str) -> Option<&str> {
    let rest = command.trim().strip_prefix('"')?;
    let (exe, tail) = rest.split_once('"')?;
    if exe.is_empty() || exe.chars().any(char::is_control) {
        return None;
    }
    let tail = tail.strip_prefix(' ')?.trim_start();
    matches!(tail, "\"%1\"" | "--open-associated app-uri \"%1\"").then_some(exe)
}

fn app_uri_matches_exe(command: &str, current_exe: &str) -> bool {
    parse_app_uri_exe(command).is_some_and(|exe| exe.eq_ignore_ascii_case(current_exe))
}

fn is_ghost_app_uri_command(command: &str) -> bool {
    parse_app_uri_exe(command).is_some_and(|exe| {
        Path::new(exe)
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("Ghost-Downloader-RS.exe"))
    })
}

fn error(code: &str, message: &str) -> TaskError {
    TaskError::permanent(code, message, None)
}

fn conflict() -> TaskError {
    error("association_conflict", "关联声明与现有注册冲突，已保留现有注册")
}

#[cfg(test)]
mod app_uri_tests {
    use super::*;

    #[test]
    fn app_uri_command_matching_accepts_nsis_and_associated_formats_only() {
        let exe = r"C:\Program Files\Ghost Downloader RS\Ghost-Downloader-RS.exe";
        let nsis = format!("\"{exe}\" \"%1\"");
        let assoc = format!("\"{exe}\" --open-associated app-uri \"%1\"");
        let lower = exe.to_ascii_lowercase();
        assert!(app_uri_matches_exe(&nsis, &lower));
        assert!(app_uri_matches_exe(&assoc, &lower));
        assert!(is_ghost_app_uri_command(&nsis));
        assert!(is_ghost_app_uri_command(&assoc));

        let other_dir = r"D:\Portable\ghost-downloader-rs.exe";
        let other_nsis = format!("\"{other_dir}\" \"%1\"");
        assert!(!app_uri_matches_exe(&other_nsis, exe));
        assert!(is_ghost_app_uri_command(&other_nsis));

        let third_party = r#""C:\Other\Downloader.exe" "%1""#;
        let extra_flag = format!("\"{exe}\" --evil \"%1\"");
        let missing_arg = format!("\"{exe}\"");
        for bad in [third_party, &extra_flag, &missing_arg, ""] {
            assert!(!app_uri_matches_exe(bad, exe));
            assert!(!is_ghost_app_uri_command(bad));
        }
    }

    #[test]
    fn real_current_user_classes_read_succeeds() {
        assert!(app_uri_status().is_ok());
        // Exercise HKCU\Software\Classes directly since cargo test exe name fails validated_app_exe().
        assert!(registry::CURRENT_USER.read(&Slot::new(APP_URI_COMMAND, "")).is_ok());
    }
}

