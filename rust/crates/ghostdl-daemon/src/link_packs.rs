// SPDX-License-Identifier: GPL-3.0-only
// Link format compatibility with Ghost-Downloader-3 v4.7.1 by XiaoYouChR and
// contributors. Rust port for Ghost Downloader RS, 2026-12-27. See docs/LINKS.md.

use std::sync::LazyLock;

use base64::{Engine as _, alphabet, engine::DecodePaddingMode, engine::GeneralPurpose};
use regex_lite::Regex;
use url::Url;

const MAX_LINK_BYTES: usize = 64 * 1024;
const INVALID_URL: &str = "链接格式无效";
const INVALID_WRAPPER: &str = "无法解析包装链接";
const URL_CREDENTIALS: &str = "链接地址中不能包含用户名或密码";
const NESTED_WRAPPER: &str = "不支持多层包装链接";
const ARXIV_ORIGIN: &str = "https://arxiv.org";
const WRAPPED_BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    base64::engine::general_purpose::PAD.with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

pub use ghostdl_core::config::LinkOptions;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedLink {
    pub url: String,
    pub filename: Option<String>,
    pub provider: String,
}

/// Resolve one link without I/O. `None` leaves the input to the caller's normal validation.
pub fn resolve(raw: &str, options: &LinkOptions) -> Result<Option<ResolvedLink>, String> {
    let raw = checked_text(raw)?;
    if let Some((scheme, body)) = split_scheme(raw) {
        if let Some(wrapper) = Wrapper::from_scheme(scheme) {
            if !options.wrapped_links_enabled {
                return Ok(None);
            }
            let decoded = wrapper.decode(body)?;
            let url = checked_text(wrapper.strip_markers(&decoded).ok_or(INVALID_WRAPPER)?)?;
            let (inner_scheme, inner_body) = split_scheme(url).ok_or(INVALID_WRAPPER)?;
            if Wrapper::from_scheme(inner_scheme).is_some() {
                return Err(NESTED_WRAPPER.into());
            }
            if !is_http(inner_scheme) {
                reject_url_credentials(inner_body)?;
                if ["ftp","ftps","magnet","ed2k"].iter().any(|s|s.eq_ignore_ascii_case(inner_scheme)){
                    // Only a preview is returned. The selected transfer adapter
                    // still validates the complete URI and network consent.
                    return Ok(Some(ResolvedLink{url:url.into(),filename:None,provider:wrapper.provider().into()}));
                }
                // Limit the diagnostic to the scheme. A URL can contain a signed query.
                return Err(if inner_scheme.len() <= 64 {
                    format!(
                        "包装链接使用了不支持的协议 ({})",
                        inner_scheme.to_ascii_lowercase()
                    )
                } else {
                    "包装链接使用了不支持的协议".into()
                });
            }
            return resolve_http(url, inner_body, Some(wrapper.provider()), options);
        }
        if is_http(scheme) {
            return resolve_http(raw, body, None, options);
        }
        if !scheme.eq_ignore_ascii_case("arxiv") {
            return Ok(None);
        }
    }

    if !options.arxiv_enabled {
        return Ok(None);
    }
    let id = split_scheme(raw).map_or(raw, |(_, body)| body);
    Ok(match_paper_id(id)
        .filter(|(_, tail)| tail.is_empty())
        .and_then(|(paper, _)| paper.pdf("")))
}

#[derive(Clone, Copy)]
enum Wrapper {
    Thunder,
    FlashGet,
    Qqdl,
}

impl Wrapper {
    fn from_scheme(scheme: &str) -> Option<Self> {
        if scheme.eq_ignore_ascii_case("thunder") {
            Some(Self::Thunder)
        } else if scheme.eq_ignore_ascii_case("flashget") {
            Some(Self::FlashGet)
        } else if scheme.eq_ignore_ascii_case("qqdl") {
            Some(Self::Qqdl)
        } else {
            None
        }
    }

    fn provider(self) -> &'static str {
        match self {
            Self::Thunder => "thunder",
            Self::FlashGet => "flashget",
            Self::Qqdl => "qqdl",
        }
    }

    fn decode(self, body: &str) -> Result<String, String> {
        let payload = body.strip_prefix("//").ok_or(INVALID_WRAPPER)?;
        let payload = payload.split_once('&').map_or(payload, |(value, _)| value);
        let decode = |value| WRAPPED_BASE64.decode(value).ok().and_then(decode_text);
        let decoded = decode(payload);
        // '/' can also belong to the Base64. Remove a legacy trailing slash
        // only to recover a complete marker pair or an undecodable payload.
        if payload.ends_with('/')
            && decoded
                .as_deref()
                .is_none_or(|text| !self.has_markers(text))
            && let Some(text) = decode(payload.trim_end_matches('/'))
            && (decoded.is_none() || self.has_markers(&text))
        {
            return Ok(text);
        }
        decoded.ok_or_else(|| INVALID_WRAPPER.into())
    }

    fn has_markers(self, text: &str) -> bool {
        match self {
            Self::Thunder => self.strip_markers(text).is_some(),
            Self::FlashGet => {
                text.starts_with("[FLASHGET]")
                    && (text.ends_with("[FLASHGET]") || text.ends_with("[/FLASHGET]"))
            }
            Self::Qqdl => false,
        }
    }

    fn strip_markers(self, text: &str) -> Option<&str> {
        match self {
            Self::Thunder => text.strip_prefix("AA")?.strip_suffix("ZZ"),
            Self::FlashGet => {
                let body = text.strip_prefix("[FLASHGET]").unwrap_or(text);
                Some(
                    body.strip_suffix("[FLASHGET]")
                        .or_else(|| body.strip_suffix("[/FLASHGET]"))
                        .unwrap_or(body),
                )
            }
            Self::Qqdl => Some(text),
        }
    }
}

fn decode_text(bytes: Vec<u8>) -> Option<String> {
    match String::from_utf8(bytes) {
        Ok(text) => Some(text),
        Err(error) => decode_gbk(error.as_bytes()),
    }
}

#[cfg(windows)]
fn decode_gbk(bytes: &[u8]) -> Option<String> {
    const GBK_CODE_PAGE: u32 = 936;
    const MB_ERR_INVALID_CHARS: u32 = 0x0000_0008;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MultiByteToWideChar(
            code_page: u32,
            flags: u32,
            input: *const u8,
            input_len: i32,
            output: *mut u16,
            output_len: i32,
        ) -> i32;
    }

    // CP936 also maps some standalone high bytes and user-defined code points
    // that are outside the upstream GBK decoder's input repertoire.
    let mut rest = bytes;
    while let Some((&first, tail)) = rest.split_first() {
        rest = match first {
            0x00..=0x7f => tail,
            0x81..=0xfe => match tail.split_first()? {
                (0x40..=0x7e | 0x80..=0xfe, next) => next,
                _ => return None,
            },
            _ => return None,
        };
    }
    let capacity = i32::try_from(bytes.len()).ok()?;
    let mut wide = vec![0; bytes.len()];
    // GBK emits at most one UTF-16 code unit per input byte. Both pointers
    // remain valid for the stated lengths, and the buffers do not overlap.
    let written = unsafe {
        MultiByteToWideChar(
            GBK_CODE_PAGE,
            MB_ERR_INVALID_CHARS,
            bytes.as_ptr(),
            capacity,
            wide.as_mut_ptr(),
            capacity,
        )
    };
    if written == 0 {
        return None;
    }
    let wide = wide.get(..usize::try_from(written).ok()?)?;
    if wide.iter().any(|unit| matches!(unit, 0xe000..=0xf8ff)) {
        return None;
    }
    String::from_utf16(wide).ok()
}

#[cfg(not(windows))]
fn decode_gbk(_: &[u8]) -> Option<String> {
    None
}

fn checked_text(raw: &str) -> Result<&str, String> {
    if raw.len() > MAX_LINK_BYTES {
        return Err("链接过长".into());
    }
    if raw.chars().any(char::is_control) {
        return Err("链接包含控制字符".into());
    }
    Ok(raw.trim_matches(' '))
}

fn split_scheme(raw: &str) -> Option<(&str, &str)> {
    let (scheme, body) = raw.split_once(':')?;
    let mut chars = scheme.bytes();
    if !chars.next()?.is_ascii_alphabetic()
        || !chars.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'))
    {
        return None;
    }
    Some((scheme, body))
}

fn is_http(scheme: &str) -> bool {
    scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
}

fn reject_url_credentials(body: &str) -> Result<(), String> {
    if let Some(authority) = body.strip_prefix("//") {
        let end = authority.find(['/', '?', '#']).unwrap_or(authority.len());
        if authority[..end].contains('@') {
            return Err(URL_CREDENTIALS.into());
        }
    }
    Ok(())
}

fn resolve_http(
    raw: &str,
    body: &str,
    wrapper: Option<&str>,
    options: &LinkOptions,
) -> Result<Option<ResolvedLink>, String> {
    let after_slashes = body.strip_prefix("//").ok_or(INVALID_URL)?;
    let authority_end = after_slashes
        .find(['/', '?', '#'])
        .unwrap_or(after_slashes.len());
    if authority_end == 0 || raw.contains([' ', '\\', '<', '>', '"']) {
        return Err(INVALID_URL.into());
    }
    reject_url_credentials(body)?;
    // Reject encoded ASCII controls as well as incomplete escapes without
    // decoding or reserializing the path and query of a signed download URL.
    for (offset, _) in raw.match_indices('%') {
        let escape = raw.get(offset + 1..offset + 3).ok_or(INVALID_URL)?;
        if !escape.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(INVALID_URL.into());
        }
        if u8::from_str_radix(escape, 16)
            .map_err(|_| INVALID_URL)?
            .is_ascii_control()
        {
            return Err("链接包含编码后的控制字符".into());
        }
    }
    let parsed = Url::parse(raw).map_err(|_| INVALID_URL)?;
    if options.arxiv_enabled {
        let path_and_suffix = &after_slashes[authority_end..];
        if let Some(paper) = resolve_arxiv_url(&parsed, path_and_suffix) {
            return Ok(Some(paper));
        }
    }
    Ok(wrapper.map(|provider| ResolvedLink {
        url: raw.into(),
        filename: None,
        provider: provider.into(),
    }))
}

struct PaperId<'a> {
    archive: &'a str,
    serial: &'a str,
    version: &'a str,
}

impl PaperId<'_> {
    fn pdf(&self, suffix: &str) -> Option<ResolvedLink> {
        if self.archive.len() + self.serial.len() + self.version.len() + ".pdf".len() > 255 {
            return None;
        }
        let Self {
            archive,
            serial,
            version,
        } = self;
        let separator = if archive.is_empty() { "" } else { "/" };
        Some(ResolvedLink {
            url: format!("{ARXIV_ORIGIN}/pdf/{archive}{separator}{serial}{version}{suffix}"),
            filename: Some(format!("{archive}{serial}{version}.pdf")),
            provider: "arxiv".into(),
        })
    }
}

fn match_paper_id(text: &str) -> Option<(PaperId<'_>, &str)> {
    static ID: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^(?:(?<modern>[0-9]{2}(?:0[1-9]|1[0-2])\.[0-9]{4,5})|",
            r"(?<archive>[a-z]+(?:-[a-z]+)*)(?:\.[A-Z]{2})?/",
            r"(?<legacy>[0-9]{2}(?:0[1-9]|1[0-2])[0-9]{3}))",
            r"(?<version>v[0-9]+)?"
        ))
        .expect("valid arXiv paper identifier expression")
    });
    let captures = ID.captures(text)?;
    let archive = captures.name("archive").map_or("", |m| m.as_str());
    let serial = captures
        .name("modern")
        .or_else(|| captures.name("legacy"))?
        .as_str();
    let version = captures.name("version").map_or("", |m| m.as_str());
    Some((
        PaperId {
            archive,
            serial,
            version,
        },
        &text[captures.get(0)?.end()..],
    ))
}

fn resolve_arxiv_url(url: &Url, path_and_suffix: &str) -> Option<ResolvedLink> {
    if url.port().is_some() {
        return None;
    }
    let host = url.host_str()?;
    let host = host.strip_prefix("www.").unwrap_or(host);
    let suffix_start = path_and_suffix
        .find(['?', '#'])
        .unwrap_or(path_and_suffix.len());
    let (path, suffix) = path_and_suffix.split_at(suffix_start);
    let paper = match host {
        "arxiv.org" | "export.arxiv.org" => {
            let rest = path.strip_prefix('/')?.split_once('/')?;
            if !matches!(rest.0, "abs" | "pdf" | "html") {
                return None;
            }
            paper_from_path(rest.1)?
        }
        // The caller can still use the original link. Query values from other
        // services may contain credentials scoped to their original host.
        "huggingface.co" if url.query().is_none_or(str::is_empty) => {
            let (paper, tail) = match_paper_id(path.strip_prefix("/papers/")?)?;
            if !matches!(tail, "" | "/") {
                return None;
            }
            paper
        }
        "alphaxiv.org" if url.query().is_none_or(str::is_empty) => path
            .match_indices('/')
            .rev()
            .find_map(|(i, _)| paper_from_path(&path[i + 1..]))?,
        _ => return None,
    };
    paper.pdf(suffix)
}

fn paper_from_path(path: &str) -> Option<PaperId<'_>> {
    let (paper, tail) = match_paper_id(path)?;
    let tail = tail.strip_prefix(".pdf").unwrap_or(tail);
    (tail.is_empty() || tail.starts_with('/')).then_some(paper)
}
