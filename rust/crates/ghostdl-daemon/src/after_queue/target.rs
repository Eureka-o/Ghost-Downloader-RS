use super::error;
use ghostdl_core::task::TaskError;
use std::path::{Component, Path, Prefix};

// These are plain-text formats. The preview displays their contents as text.
const TEXT_EXTENSIONS: &[&str] = &[
    "txt", "log", "md", "csv", "json", "xml", "ini", "yaml", "yml",
];

pub(super) fn validate_path(path: &Path) -> Result<(), TaskError> {
    let mut components = path.components();
    let local = matches!(components.next(), Some(Component::Prefix(prefix))
        if matches!(prefix.kind(), Prefix::Disk(_)))
        && components.next() == Some(Component::RootDir);
    let safe = components.all(|item| {
        matches!(item, Component::Normal(name)
        if name.to_str().is_some_and(valid_component))
    });
    let allowed = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            TEXT_EXTENSIONS
                .iter()
                .any(|suffix| extension.eq_ignore_ascii_case(suffix))
        });
    if !local || !safe || !allowed {
        return Err(error(
            "schedule_file",
            "Choose a plain-text file on a local drive.",
        ));
    }
    Ok(())
}

fn valid_component(text: &str) -> bool {
    if text.is_empty()
        || text.ends_with(['.', ' '])
        || text.chars().any(|ch| {
            ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*' | '/' | '\\')
        })
    {
        return false;
    }
    let stem = text
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}
