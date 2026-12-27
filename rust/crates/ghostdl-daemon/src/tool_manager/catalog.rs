// SPDX-License-Identifier: GPL-3.0-only

use super::{MIB, ToolId, error};
use ghostdl_core::task::TaskError;
use serde::Deserialize;
use std::cmp::Ordering;
use url::Url;

pub(super) const MAX_ASSET: u64 = 256 * MIB;
pub(super) const MAX_METADATA: u64 = 2 * MIB;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(super) enum Format {
    Exe,
    Zip,
}

#[derive(Clone, Debug)]
pub(super) struct Asset {
    pub url: Url,
    pub version: String,
    pub sha256: String,
    pub bytes: Option<u64>,
    pub format: Format,
    pub members: Vec<String>,
}

struct ReleasePin {
    repository: &'static str,
    version: &'static str,
    sha256: &'static str,
}

const FFMPEG: ReleasePin = ReleasePin {
    repository: "GyanD/codexffmpeg",
    version: "9.1",
    sha256: "b9bbbb3acece000cbeec994f856649354e52c773807841e78908374b24d658fd",
};
const YT_DLP: ReleasePin = ReleasePin {
    repository: "yt-dlp/yt-dlp",
    version: "2026.12.12",
    sha256: "4ecf269cf8d492df9a1e5c8b52658a2b531bb18cb7739045229707fa3d8c76b6",
};
const ARIA2: ReleasePin = ReleasePin {
    repository: "aria2/aria2",
    version: "1.37.0",
    sha256: "67d015301eef0b612191212d564c5bb0a14b5b9c4796b76454276a4d28d9b288",
};
const KELPIE: ReleasePin = ReleasePin {
    repository: "XiaoYouChR/Kelpie",
    version: "0.2.0",
    sha256: "107749a8306bc96ab2310f8af096e1561bc727f744885893c1d6877ba9120d6d",
};
const DENO: ReleasePin = ReleasePin {
    repository: "denoland/deno",
    version: "2.9.10",
    sha256: "a450f28de01bcad49005eb4a1963883e871c19a0a1f642292882e5d079f3482d",
};

fn pin(tool: ToolId) -> &'static ReleasePin {
    match tool {
        ToolId::Ffmpeg => &FFMPEG,
        ToolId::YtDlp => &YT_DLP,
        ToolId::Aria2c => &ARIA2,
        ToolId::Kelpie => &KELPIE,
        ToolId::Deno => &DENO,
    }
}

pub(super) fn updates(tool: ToolId) -> Url {
    Url::parse(&format!(
        "https://api.github.com/repos/{}/releases/latest",
        pin(tool).repository
    ))
    .expect("compiled release API URL")
}

fn prefix(tool: ToolId) -> &'static str {
    match tool {
        ToolId::Aria2c => "release-",
        ToolId::Kelpie | ToolId::Deno => "v",
        _ => "",
    }
}

fn layout(tool: ToolId, version: &str) -> (String, Format, Vec<String>) {
    match tool {
        ToolId::Ffmpeg => {
            let root = format!("ffmpeg-{version}-essentials_build");
            (
                format!("{root}.zip"),
                Format::Zip,
                tool.files()
                    .iter()
                    .map(|file| format!("{root}/bin/{file}"))
                    .collect(),
            )
        }
        ToolId::Aria2c => {
            let root = format!("aria2-{version}-win-64bit-build1");
            (
                format!("{root}.zip"),
                Format::Zip,
                vec![format!("{root}/aria2c.exe")],
            )
        }
        ToolId::Deno => (
            "deno-x86_64-pc-windows-msvc.zip".into(),
            Format::Zip,
            vec!["deno.exe".into()],
        ),
        ToolId::YtDlp => ("yt-dlp.exe".into(), Format::Exe, vec![]),
        ToolId::Kelpie => ("kelpie-windows-amd64.exe".into(), Format::Exe, vec![]),
    }
}

fn asset(tool: ToolId, version: &str, sha256: String, bytes: Option<u64>) -> Asset {
    let release = pin(tool);
    let (name, format, members) = layout(tool, version);
    Asset {
        url: Url::parse(&format!(
            "https://github.com/{}/releases/download/{}{version}/{name}",
            release.repository,
            prefix(tool),
        ))
        .expect("compiled release URL plus validated version"),
        version: version.into(),
        sha256,
        bytes,
        format,
        members,
    }
}

pub(super) fn pinned(tool: ToolId) -> Asset {
    let release = pin(tool);
    asset(tool, release.version, release.sha256.into(), None)
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<ReleaseAsset>,
}

#[derive(Deserialize)]
struct ReleaseAsset {
    name: String,
    state: String,
    size: u64,
    browser_download_url: String,
    digest: Option<String>,
}

pub(super) fn resolve(tool: ToolId, body: &[u8]) -> Result<Asset, TaskError> {
    let release: Release = serde_json::from_slice(body).map_err(|_| bad_release())?;
    let floor = pin(tool);
    let version = release
        .tag_name
        .strip_prefix(prefix(tool))
        .ok_or_else(bad_release)?;
    if release.draft
        || release.prerelease
        || compare_versions(version, floor.version).is_none_or(|order| order.is_lt())
        || (tool != ToolId::Ffmpeg && version.split('.').count() != 3)
    {
        return Err(bad_release());
    }
    let (name, _, _) = layout(tool, version);
    let mut assets = release.assets.iter().filter(|entry| entry.name == name);
    let release_asset = assets.next().ok_or_else(bad_release)?;
    if assets.next().is_some()
        || release_asset.state != "uploaded"
        || !(1..=MAX_ASSET).contains(&release_asset.size)
    {
        return Err(bad_release());
    }
    let missing_digest = || error("tool_release_digest", "官方发布缺少可验证的 SHA-256");
    let sha256 = match &release_asset.digest {
        Some(value) => {
            let digest = value
                .strip_prefix("sha256:")
                .and_then(normalize_hash)
                .ok_or_else(missing_digest)?;
            if version == floor.version && digest != floor.sha256 {
                return Err(error(
                    "tool_release_digest",
                    "官方发布的 SHA-256 与固定摘要不符",
                ));
            }
            digest
        }
        None if version == floor.version => floor.sha256.into(),
        None => return Err(missing_digest()),
    };
    let asset = asset(tool, version, sha256, Some(release_asset.size));
    if release_asset.browser_download_url != asset.url.as_str() {
        return Err(bad_release());
    }
    Ok(asset)
}

pub(super) fn normalize_hash(raw: &str) -> Option<String> {
    (raw.len() == 64 && raw.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| raw.to_ascii_lowercase())
}

fn version_tuple(raw: &str) -> Option<[u32; 3]> {
    if raw.len() > 32 {
        return None;
    }
    let mut parts = raw.split('.');
    let parse = |n: &str| {
        if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        n.parse::<u32>().ok()
    };
    let major = parse(parts.next()?)?;
    let minor = parse(parts.next()?)?;
    let patch = parts.next().map_or(Some(0), parse)?;
    parts.next().is_none().then_some([major, minor, patch])
}

pub(super) fn compare_versions(left: &str, right: &str) -> Option<Ordering> {
    Some(version_tuple(left)?.cmp(&version_tuple(right)?))
}

fn bad_release() -> TaskError {
    error(
        "tool_release_invalid",
        "官方发布的标签或 Windows x64 资产不符合预期",
    )
}

pub(super) fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8] = b"0123456789abcdef";
    let mut out = String::with_capacity(2 * bytes.len());
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 15) as usize] as char);
    }
    out
}
