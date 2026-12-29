// SPDX-License-Identifier: GPL-3.0-only

pub(super) fn name(pid: u32) -> Vec<u16> {
    format!(r"Local\GhostDownloaderRS.McpExit.{pid}")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect()
}
