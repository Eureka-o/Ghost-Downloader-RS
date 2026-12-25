use percent_encoding::percent_decode_str;
use std::collections::BTreeMap;
use std::path::Path;

const WINDOWS_RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Extract filename from RFC 6266 / RFC 2231 `Content-Disposition` header value.
pub fn parse_content_disposition(header: &str) -> Option<String> {
    let params = split_header_params(header);
    let mut ext_value: Option<String> = None;
    let mut plain_value: Option<String> = None;
    let mut numbered_ext: BTreeMap<u32, (bool, String)> = BTreeMap::new();

    for raw_param in params.into_iter().skip(1) {
        let Some((raw_key, raw_val)) = raw_param.split_once('=') else {
            continue;
        };
        let key = raw_key.trim().to_ascii_lowercase();
        let val = unquote_header_value(raw_val.trim());
        if key == "filename*" {
            ext_value = decode_ext_value(&val);
        } else if key == "filename" {
            if !val.is_empty() {
                plain_value = Some(val);
            }
        } else if let Some(rest) = key.strip_prefix("filename*") {
            let is_encoded = rest.ends_with('*');
            let idx_str = rest.trim_end_matches('*');
            if let Ok(idx) = idx_str.parse::<u32>() {
                numbered_ext.insert(idx, (is_encoded, val));
            }
        }
    }

    if let Some(v) = ext_value.filter(|s| !s.trim().is_empty()) {
        return Some(v);
    }

    if !numbered_ext.is_empty() {
        let mut combined = String::new();
        let mut any_encoded = false;
        for (idx, (enc, part)) in numbered_ext {
            if idx == 0 && enc {
                any_encoded = true;
            }
            combined.push_str(&part);
        }
        let decoded = if any_encoded {
            decode_ext_value(&combined)
        } else {
            Some(combined)
        };
        if let Some(v) = decoded.filter(|s| !s.trim().is_empty()) {
            return Some(v);
        }
    }

    plain_value.filter(|s| !s.trim().is_empty())
}

fn split_header_params(header: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut escaped = false;
    for ch in header.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && in_quotes {
            cur.push(ch);
            escaped = true;
            continue;
        }
        if ch == '"' {
            in_quotes = !in_quotes;
            cur.push(ch);
            continue;
        }
        if ch == ';' && !in_quotes {
            out.push(std::mem::take(&mut cur));
            continue;
        }
        cur.push(ch);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn unquote_header_value(val: &str) -> String {
    if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
        let inner = &val[1..val.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut escaped = false;
        for ch in inner.chars() {
            if escaped {
                out.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else {
                out.push(ch);
            }
        }
        out
    } else {
        val.to_string()
    }
}

fn decode_ext_value(val: &str) -> Option<String> {
    let parts: Vec<&str> = val.splitn(3, '\'').collect();
    let encoded = if parts.len() == 3 { parts[2] } else { val };
    let decoded = percent_decode_str(encoded).decode_utf8_lossy().into_owned();
    (!decoded.trim().is_empty()).then_some(decoded)
}

pub fn extract_response_content_disposition_from_url(url: &str) -> Option<String> {
    let query = url.split_once('?')?.1.split('#').next()?;
    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        if k.eq_ignore_ascii_case("response-content-disposition") {
            let decoded = percent_decode_str(&v.replace('+', " "))
                .decode_utf8_lossy()
                .into_owned();
            if let Some(name) = parse_content_disposition(&decoded) {
                return Some(name);
            }
        }
    }
    None
}

pub fn extract_url_basename(url: &str) -> Option<String> {
    let without_frag = url.split('#').next().unwrap_or(url);
    let without_query = without_frag.split('?').next().unwrap_or(without_frag);
    let after_scheme = without_query
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(without_query);
    let path_part = after_scheme.split_once('/')?.1;
    let last_seg = path_part.rsplit('/').find(|s| !s.is_empty())?;
    let decoded = percent_decode_str(last_seg).decode_utf8_lossy().into_owned();
    let trimmed = decoded.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

pub fn resolve_filename(
    explicit: Option<&str>,
    content_disposition: Option<&str>,
    content_location: Option<&str>,
    final_url: &str,
    original_url: &str,
    fallback_id: &str,
) -> String {
    let candidate = explicit
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| content_disposition.and_then(parse_content_disposition))
        .or_else(|| extract_response_content_disposition_from_url(final_url))
        .or_else(|| extract_response_content_disposition_from_url(original_url))
        .or_else(|| content_location.and_then(extract_url_basename))
        .or_else(|| extract_url_basename(final_url))
        .or_else(|| extract_url_basename(original_url))
        .unwrap_or_else(|| format!("download_{fallback_id}"));

    sanitize_windows_filename(&candidate, fallback_id)
}

/// Apply an optional browser `title` while preserving any existing file suffix (case-insensitive).
pub fn preserve_title_suffix(title: &str, existing_name: &str, fallback_id: &str) -> String {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return sanitize_windows_filename(existing_name, fallback_id);
    }
    let clean_title = sanitize_windows_filename(trimmed, fallback_id);
    let suffix = Path::new(existing_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{e}"));

    match suffix {
        Some(ext) if !clean_title.to_ascii_lowercase().ends_with(&ext.to_ascii_lowercase()) => {
            sanitize_windows_filename(&format!("{clean_title}{ext}"), fallback_id)
        }
        _ => clean_title,
    }
}

/// Sanitize a raw filename safely for Windows NTFS.
pub fn sanitize_windows_filename(raw: &str, fallback_id: &str) -> String {
    // Strip any path components separated by '/' or '\'.
    let base = raw
        .rsplit(|c| c == '/' || c == '\\')
        .find(|seg| !seg.is_empty())
        .unwrap_or("");

    let mut cleaned = String::with_capacity(base.len());
    for ch in base.chars() {
        if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }

    let trimmed = cleaned.trim().trim_end_matches(|c| c == '.' || c == ' ');
    let mut name = if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        format!("download_{fallback_id}")
    } else {
        trimmed.to_string()
    };

    // Guard Windows reserved device names (including with extensions like `CON.txt`).
    let stem = name.split('.').next().unwrap_or(&name).to_ascii_uppercase();
    if WINDOWS_RESERVED.contains(&stem.as_str()) {
        name = format!("_{name}");
    }

    truncate_utf16_preserving_ext(&name, 180)
}

fn truncate_utf16_preserving_ext(name: &str, max_units: usize) -> String {
    if name.encode_utf16().count() <= max_units {
        return name.to_string();
    }
    let (stem, ext) = match name.rfind('.') {
        Some(dot) if dot > 0 && name.len() - dot <= 16 => (&name[..dot], &name[dot..]),
        _ => (name, ""),
    };
    let ext_units = ext.encode_utf16().count();
    let budget = max_units.saturating_sub(ext_units).max(1);
    let mut out = String::new();
    let mut used = 0;
    for ch in stem.chars() {
        let len = ch.len_utf16();
        if used + len > budget {
            break;
        }
        out.push(ch);
        used += len;
    }
    out.push_str(ext);
    out
}

/// Return a non-colliding filename in `folder` by appending ` (1)`, ` (2)`, etc.
pub fn unique_filename(folder: &Path, desired: &str) -> String {
    if !folder.join(desired).exists() {
        return desired.to_string();
    }
    let (stem, ext) = match desired.rfind('.') {
        Some(dot) if dot > 0 => (&desired[..dot], &desired[dot..]),
        _ => (desired, ""),
    };
    for idx in 1u32..10_000 {
        let candidate = format!("{stem} ({idx}){ext}");
        if !folder.join(&candidate).exists() {
            return candidate;
        }
    }
    format!("{stem}_dup{ext}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rfc6266_and_2231() {
        let h = r#"attachment; filename="fallback.bin"; filename*=UTF-8''%E6%B5%8B%E8%AF%95%20file.zip"#;
        assert_eq!(parse_content_disposition(h).as_deref(), Some("测试 file.zip"));

        let h2 = r#"attachment; filename="a;b\"c.tar.gz""#;
        assert_eq!(parse_content_disposition(h2).as_deref(), Some(r#"a;b"c.tar.gz"#));
    }

    #[test]
    fn preserves_title_suffix_case_insensitively() {
        assert_eq!(preserve_title_suffix("Clip", "v.mp4", "1"), "Clip.mp4");
        assert_eq!(preserve_title_suffix("Clip.MP4", "v.mp4", "1"), "Clip.MP4");
    }

    #[test]
    fn sanitizes_windows_names() {
        assert_eq!(sanitize_windows_filename("../../CON.txt", "x"), "_CON.txt");
        assert_eq!(sanitize_windows_filename("foo:bar*?.zip..", "x"), "foo_bar__.zip");
    }
}
