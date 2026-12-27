use super::protocol::{Error, INVALID_PARAMS};
use super::transport::header_name;
use ghostdl_core::config::ConflictPolicy;
use ghostdl_core::filename::sanitize_windows_filename;
use ghostdl_core::task::CreateTaskSpec;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use url::Url;

const MAX_URL: usize = 8192;
const MAX_DIR: usize = 1024;
const MAX_REQUEST_HEADERS: usize = 16;
const MAX_HEADER_VALUE: usize = 2048;

pub(super) fn parse_add(params: &[Value]) -> Result<CreateTaskSpec, Error> {
    let empty = Map::new();
    let (uris, options) = match params {
        [Value::Array(uris)] => (uris, &empty),
        [Value::Array(uris), Value::Object(options)] => (uris, options),
        _ => return Err(INVALID_PARAMS),
    };
    let [Value::String(raw_url)] = uris.as_slice() else {
        return Err(INVALID_PARAMS);
    };
    let url = download_url(raw_url)?;
    let mut spec = CreateTaskSpec {
        url,
        filename: None,
        folder: None,
        headers: BTreeMap::new(),
        workers: None,
        conflict_policy: Some(ConflictPolicy::Rename),
        draft_id: None,
        auto_start: true,
    };

    let mut split = None;
    let mut host_limit = None;
    for (name, value) in options {
        match name.as_str() {
            "dir" => spec.folder = Some(output_dir(value.as_str().ok_or(INVALID_PARAMS)?)?),
            "out" => {
                let name = value
                    .as_str()
                    .filter(|name| valid_component(name))
                    .ok_or(INVALID_PARAMS)?;
                spec.filename = Some(name.into());
            }
            "header" => parse_headers(&mut spec.headers, value)?,
            "referer" | "user-agent" => {} // Explicit header lines take priority over aliases.
            "pause" => spec.auto_start = !parse_bool(value)?,
            "split" => split = Some(parse_workers(value)?),
            "max-connection-per-server" => host_limit = Some(parse_workers(value)?),
            "continue" | "auto-file-renaming" if parse_bool(value)? => {}
            "allow-overwrite" if !parse_bool(value)? => {}
            _ => return Err(INVALID_PARAMS),
        }
    }
    spec.workers = split.into_iter().chain(host_limit).min();
    for name in ["referer", "user-agent"] {
        if let Some(input) = options.get(name) {
            let value = input.as_str().ok_or(INVALID_PARAMS)?;
            if !spec.headers.contains_key(name) {
                add_header(&mut spec.headers, name, value)?;
            } else if !valid_header_value(value) {
                return Err(INVALID_PARAMS);
            }
        }
    }
    Ok(spec)
}

fn download_url(raw: &str) -> Result<String, Error> {
    if raw.len() > MAX_URL || raw.trim() != raw || raw.chars().any(|c| c.is_control() || c == '\\')
    {
        return Err(INVALID_PARAMS);
    }
    let (_, authority) = raw.split_once("://").ok_or(INVALID_PARAMS)?;
    // Require a real authority and explicit scheme separator before handing off to the URL parser.
    if authority.is_empty() || authority.starts_with(['/', '?', '#']) {
        return Err(INVALID_PARAMS);
    }
    let mut url = Url::parse(raw).map_err(|_| INVALID_PARAMS)?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(INVALID_PARAMS);
    }
    url.set_fragment(None);
    let normalized: String = url.into();
    if normalized.len() > MAX_URL {
        Err(INVALID_PARAMS)
    } else {
        Ok(normalized)
    }
}

fn valid_component(name: &str) -> bool {
    if name.is_empty() || sanitize_windows_filename(name, "rpc") != name {
        return false;
    }
    // Win32 also recognizes superscript digits in DOS device names and ignores
    // spaces preceding the extension while matching a device stem.
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return false;
    }
    !stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|number| {
            matches!(
                number,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

fn output_dir(raw: &str) -> Result<PathBuf, Error> {
    if raw.is_empty() || raw.len() > MAX_DIR || raw.trim() != raw || raw.starts_with(['/', '\\']) {
        return Err(INVALID_PARAMS);
    }
    let normalized = raw.replace('/', "\\");
    let bytes = normalized.as_bytes();
    let drive = bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && &bytes[1..3] == b":\\";
    let parts = if drive {
        &normalized[3..]
    } else {
        normalized.as_str()
    };
    let parts = parts.strip_suffix('\\').unwrap_or(parts);
    if !(drive && parts.is_empty()) && !parts.split('\\').all(valid_component) {
        return Err(INVALID_PARAMS);
    }
    Ok(PathBuf::from(normalized))
}

fn parse_headers(headers: &mut BTreeMap<String, String>, value: &Value) -> Result<(), Error> {
    match value {
        Value::String(line) => parse_header_line(headers, line),
        Value::Array(lines) if lines.len() <= MAX_REQUEST_HEADERS => {
            for line in lines {
                parse_header_line(headers, line.as_str().ok_or(INVALID_PARAMS)?)?;
            }
            Ok(())
        }
        _ => Err(INVALID_PARAMS),
    }
}

fn parse_header_line(headers: &mut BTreeMap<String, String>, line: &str) -> Result<(), Error> {
    let (name, value) = line.split_once(':').ok_or(INVALID_PARAMS)?;
    if !valid_header_value(value) {
        return Err(INVALID_PARAMS);
    }
    add_header(headers, name, value.trim_matches([' ', '\t']))
}

fn valid_header_value(value: &str) -> bool {
    value.len() <= MAX_HEADER_VALUE
        && value
            .bytes()
            .all(|b| b == b'\t' || b == b' ' || b.is_ascii_graphic())
}

fn add_header(
    headers: &mut BTreeMap<String, String>,
    name: &str,
    value: &str,
) -> Result<(), Error> {
    if name.len() > 64
        || !header_name(name)
        || !valid_header_value(value)
        || headers.len() >= MAX_REQUEST_HEADERS
    {
        return Err(INVALID_PARAMS);
    }
    let name = name.to_ascii_lowercase();
    if matches!(
        name.as_str(),
        "host"
            | "range"
            | "if-range"
            | "accept-encoding"
            | "content-length"
            | "connection"
            | "proxy-connection"
            | "proxy-authorization"
            | "transfer-encoding"
            | "upgrade"
            | "trailer"
            | "te"
            | "keep-alive"
            | "expect"
    ) || headers.contains_key(&name)
    {
        return Err(INVALID_PARAMS);
    }
    headers.insert(name, value.into());
    Ok(())
}

fn parse_bool(value: &Value) -> Result<bool, Error> {
    match value {
        Value::Bool(flag) => Ok(*flag),
        Value::String(flag) if flag == "true" => Ok(true),
        Value::String(flag) if flag == "false" => Ok(false),
        _ => Err(INVALID_PARAMS),
    }
}

fn parse_workers(value: &Value) -> Result<u16, Error> {
    let parsed = match value {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.parse::<u64>().ok(),
        _ => None,
    };
    parsed
        .filter(|n| (1..=64).contains(n))
        .map(|n| n as u16)
        .ok_or(INVALID_PARAMS)
}
