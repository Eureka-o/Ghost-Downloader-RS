// SPDX-License-Identifier: GPL-3.0-only

use ghostdl_core::filename::sanitize_windows_filename;
use ghostdl_core::task::TaskError;
use std::fmt::Write as _;

const MAX_LINK_BYTES: usize = 32 * 1024;
const MAX_FILE_SIZE: u64 = 256 << 30;

#[derive(Debug)]
pub(super) struct Link {
    name: String,
    pub(super) size: u64,
    pub(super) hash: String,
}

impl Link {
    pub(super) fn parse(raw: &str) -> Result<Self, TaskError> {
        const SCHEME: &str = "ed2k://";
        let raw = raw.trim();
        if raw.len() > MAX_LINK_BYTES
            || raw.chars().any(char::is_control)
            || !raw
                .get(..SCHEME.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(SCHEME))
        {
            return Err(invalid_link());
        }
        let body = &raw[SCHEME.len()..];
        // Browsers sometimes escape all field separators. For an ordinary link,
        // an escaped pipe belongs to the name and is decoded only after splitting.
        let repaired;
        let body = if body.starts_with("%7C") || body.starts_with("%7c") {
            repaired = body.replace("%7C", "|").replace("%7c", "|");
            repaired.as_str()
        } else {
            body
        };
        let mut fields = body.split('|');
        if fields.next() != Some("")
            || !fields
                .next()
                .is_some_and(|tag| tag.eq_ignore_ascii_case("file"))
        {
            return Err(invalid_link());
        }
        let name = decode_name(fields.next().ok_or_else(invalid_link)?)?;
        let size = fields
            .next()
            .filter(|field| field.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|field| field.parse::<u64>().ok())
            .filter(|size| (1..=MAX_FILE_SIZE).contains(size))
            .ok_or_else(invalid_link)?;
        let hash = fields
            .next()
            .filter(|field| field.len() == 32 && field.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .ok_or_else(invalid_link)?
            .to_ascii_uppercase();
        Ok(Self { name, size, hash })
    }

    pub(super) fn filename(&self) -> String {
        sanitize_windows_filename(&self.name, "ed2k")
    }

    pub(super) fn canonical(&self) -> String {
        let mut url = String::from("ed2k://|file|");
        for byte in self.name.bytes() {
            if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                url.push(char::from(byte));
            } else {
                let _ = write!(url, "%{byte:02X}");
            }
        }
        // Source hints and other optional fields are intentionally omitted.
        let _ = write!(url, "|{}|{}|/", self.size, self.hash);
        url
    }
}

fn decode_name(value: &str) -> Result<String, TaskError> {
    let mut bytes = value.as_bytes().iter().copied();
    let mut decoded = Vec::with_capacity(value.len());
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = bytes.next().and_then(hex).ok_or_else(invalid_link)?;
            let low = bytes.next().and_then(hex).ok_or_else(invalid_link)?;
            decoded.push((high << 4) | low);
        } else {
            decoded.push(byte);
        }
    }
    let name = String::from_utf8(decoded).map_err(|_| invalid_link())?;
    if name.trim().is_empty() || name.chars().any(char::is_control) {
        return Err(invalid_link());
    }
    Ok(name)
}

fn hex(byte: u8) -> Option<u8> {
    char::from(byte).to_digit(16).map(|n| n as u8)
}

pub(super) fn invalid_link() -> TaskError {
    TaskError::permanent("ed2k_invalid_link", "不是有效的 eD2k 文件链接", None)
}
