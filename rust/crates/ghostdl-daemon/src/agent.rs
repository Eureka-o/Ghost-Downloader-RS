// SPDX-License-Identifier: GPL-3.0-only

pub fn instance_name(raw: &str) -> Option<String> {
    (raw.len() <= 32
        && raw.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && raw.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
        .then(|| raw.to_ascii_lowercase())
}

/// The instance comes from the CLI parser or the internal daemon argument parser.
pub fn pipe_name(instance: Option<&str>) -> String {
    let base = ghostdl_core::ipc::agent_ipc_pipe_name();
    match instance {
        Some(name) => format!("{base}.Instance.{name}"),
        None => base,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_names_are_normalized_and_restricted() {
        assert_eq!(instance_name("RePaIr_2-A").as_deref(), Some("repair_2-a"));
        assert_eq!(instance_name("A").as_deref(), Some("a"));
        assert!(instance_name(&"a".repeat(32)).is_some());
        assert!(instance_name(&"a".repeat(33)).is_none());
        for invalid in ["", "-x", "_x", "x.y", "x/y", "x\\y", "x y", "x\0y", "修复"] {
            assert!(instance_name(invalid).is_none(), "{invalid:?}");
        }
    }
}
