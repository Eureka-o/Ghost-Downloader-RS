use super::policy::permanent;
use ghostdl_core::task::TaskError;
use regex_lite::Regex;
use std::sync::LazyLock;

pub(super) const MAX_MANIFEST: usize = 1024 * 1024;
static HLS_URI: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(?:^|[:,])\s*(?:[a-z0-9-]*uri|server-uri)\s*=\s*"([^"]+)""#).unwrap()
});

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Manifest {
    Hls,
    Xml,
}

pub(super) fn protected() -> TaskError {
    permanent("media_protected", "受保护或加密的媒体不可用")
}

pub(super) fn invalid() -> TaskError {
    permanent(
        "media_unsafe_manifest",
        "清单必须使用同一来源的无凭据相对资源地址",
    )
}

pub(super) fn kind(path: &str, content_type: &str, first: &[u8]) -> Option<Manifest> {
    let path = path.to_ascii_lowercase();
    let ty = content_type.to_ascii_lowercase();
    let prefix = std::str::from_utf8(&first[..first.len().min(512)])
        .unwrap_or("")
        .trim_start_matches('\u{feff}')
        .trim_start()
        .to_ascii_lowercase();
    if path.ends_with(".m3u8")
        || path.ends_with(".m3u")
        || ty.contains("mpegurl")
        || prefix.starts_with("#extm3u")
    {
        Some(Manifest::Hls)
    } else if [".mpd", ".ismc", ".ism/manifest", ".isml/manifest"]
        .iter()
        .any(|ext| path.ends_with(ext))
        || ty.contains("dash+xml")
        || ty.contains("sstr+xml")
        || prefix.contains("<mpd")
        || prefix.contains("<smoothstreamingmedia")
    {
        Some(Manifest::Xml)
    } else {
        None
    }
}

pub(super) fn relative(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 2048
        && !value.starts_with('/')
        && !value.contains([':', '\\', '#', '&', '<', '>', '"', '\''])
        && !value
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
        && !value
            .split('/')
            .any(|component| component == ".." || component.eq_ignore_ascii_case("%2e%2e"))
}

pub(super) fn validate(kind: Manifest, bytes: &[u8]) -> Result<(), TaskError> {
    validate_with(kind, bytes, relative)
}

pub(super) fn validate_with(
    kind: Manifest,
    bytes: &[u8],
    allow: impl FnMut(&str) -> bool,
) -> Result<(), TaskError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| invalid())?
        .trim_start_matches('\u{feff}');
    if bytes.len() > MAX_MANIFEST || text.contains('\0') {
        return Err(invalid());
    }
    match kind {
        Manifest::Hls => validate_hls(text, allow),
        Manifest::Xml => validate_xml(text, allow),
    }
}

fn validate_hls(text: &str, mut allow: impl FnMut(&str) -> bool) -> Result<(), TaskError> {
    static URI_KEY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)(?:^|[:,])\s*[a-z0-9-]*uri\s*=").unwrap());
    if text.lines().next().map(str::trim) != Some("#EXTM3U") {
        return Err(invalid());
    }
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let upper = line.to_ascii_uppercase();
        if upper.starts_with("#EXT-X-KEY:") || upper.starts_with("#EXT-X-SESSION-KEY:") {
            return Err(protected());
        }
        if upper.starts_with("#EXT-X-DEFINE:") || upper.starts_with("#EXT-X-CONTENT-STEERING:") {
            return Err(invalid());
        }
        if line.starts_with('#') {
            if HLS_URI.captures_iter(line).any(|item| !allow(&item[1])) {
                return Err(invalid());
            }
            if URI_KEY.find_iter(line).count() != HLS_URI.captures_iter(line).count() {
                return Err(invalid());
            }
        } else if !allow(line) {
            return Err(invalid());
        }
    }
    Ok(())
}

pub(super) fn rewrite_hls(
    bytes: &[u8],
    rewrite: impl Fn(&str) -> Option<String>,
) -> Result<Vec<u8>, TaskError> {
    validate_with(Manifest::Hls, bytes, |reference| {
        rewrite(reference).is_some()
    })?;
    let text = std::str::from_utf8(bytes)
        .map_err(|_| invalid())?
        .trim_start_matches('\u{feff}');
    let mut output = String::with_capacity(bytes.len());
    for line in text.lines().map(str::trim) {
        if line.starts_with('#') {
            let mut end = 0;
            for item in HLS_URI.captures_iter(line) {
                let reference = item.get(1).ok_or_else(invalid)?;
                output.push_str(&line[end..reference.start()]);
                output.push_str(&rewrite(reference.as_str()).ok_or_else(invalid)?);
                end = reference.end();
            }
            output.push_str(&line[end..]);
        } else if !line.is_empty() {
            output.push_str(&rewrite(line).ok_or_else(invalid)?);
        }
        output.push('\n');
        if output.len() > MAX_MANIFEST {
            return Err(invalid());
        }
    }
    Ok(output.into_bytes())
}

pub(super) fn is_live(kind: Manifest, bytes: &[u8]) -> bool {
    static DYNAMIC: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?is)<mpd\b[^>]*\btype\s*=\s*["']dynamic["']|<smoothstreamingmedia\b[^>]*\bislive\s*=\s*["']true["']"#).unwrap()
    });
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    match kind {
        Manifest::Hls => {
            text.lines().any(|line| line.trim().starts_with("#EXTINF:"))
                && !text.lines().any(|line| line.trim() == "#EXT-X-ENDLIST")
        }
        Manifest::Xml => DYNAMIC.is_match(text),
    }
}

fn validate_xml(text: &str, mut allow: impl FnMut(&str) -> bool) -> Result<(), TaskError> {
    static ATTR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)\b(media|initialization|sourceurl|url|href|index)\s*=\s*(?:"([^"]*)"|'([^']*)')"#).unwrap()
    });
    static BASE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?is)<(?:[a-z0-9_-]+:)?(?:baseurl|location|patchlocation)\b[^>]*>([^<]*)<")
            .unwrap()
    });
    let lower = text.to_ascii_lowercase();
    if [
        "contentprotection",
        "<protection",
        ":protection",
        "cenc:",
        "pssh",
        "playready",
        "widevine",
        "fairplay",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return Err(protected());
    }
    if (!lower.contains("<mpd") && !lower.contains("<smoothstreamingmedia"))
        || lower.contains("<!")
        || text.contains('&')
    {
        return Err(invalid());
    }
    if ATTR.captures_iter(text).any(|item| {
        let value = item.get(2).or_else(|| item.get(3)).unwrap().as_str();
        !value.is_empty() && !allow(value)
    }) || BASE.captures_iter(text).any(|item| !allow(item[1].trim()))
    {
        return Err(invalid());
    }
    Ok(())
}

pub(super) fn encrypted_iso_box(bytes: &[u8]) -> bool {
    bytes.windows(8).any(|head| {
        let size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
        (8..=4 * 1024 * 1024).contains(&size)
            && matches!(
                &head[4..],
                b"pssh" | b"sinf" | b"senc" | b"tenc" | b"encv" | b"enca"
            )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_keys_external_resources_and_xml_entities() {
        assert!(validate(Manifest::Hls, b"#EXTM3U\n#EXTINF:4,\nseg.ts\n").is_ok());
        let encrypted = b"#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n";
        assert_eq!(
            validate(Manifest::Hls, encrypted).unwrap_err().code,
            "media_protected"
        );
        assert!(
            validate(
                Manifest::Hls,
                b"#EXTM3U\n#EXT-X-MAP:URI=\"file:///C:/fixture\"\n"
            )
            .is_err()
        );
        assert!(validate(Manifest::Hls, b"#EXTM3U\nhttp://127.0.0.1/private\n").is_err());
        assert!(
            validate(
                Manifest::Xml,
                b"<MPD><SegmentTemplate media=\"seg-$Number$.m4s\"/></MPD>"
            )
            .is_ok()
        );
        assert!(
            validate(
                Manifest::Xml,
                b"<MPD><BaseURL>https://example.com/</BaseURL></MPD>"
            )
            .is_err()
        );
        assert!(validate(Manifest::Xml, b"<!DOCTYPE MPD><MPD/>").is_err());
        assert_eq!(
            validate(Manifest::Xml, b"<MPD><ContentProtection/></MPD>")
                .unwrap_err()
                .code,
            "media_protected"
        );
        assert!(encrypted_iso_box(b"\x00\x00\x00\x20pssh"));
    }
}
