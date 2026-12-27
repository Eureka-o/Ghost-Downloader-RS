// SPDX-License-Identifier: GPL-3.0-only

use super::UpgradeError;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fmt;
use url::Url;

const SITE: &str = "https://github.com/Eureka-o/Ghost-Downloader-RS/releases";
pub(super) const LATEST: &str = "https://api.github.com/repos/Eureka-o/Ghost-Downloader-RS/releases/latest";
pub(super) const RELEASE_LIMIT: u64 = 512 * 1024;
pub(super) const CHECKSUMS_LIMIT: u64 = 32 * 1024;
pub(super) const SETUP_LIMIT: u64 = 512 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Version([u32; 3]);

impl Version {
    pub(super) fn parse(input: &str) -> Option<Self> {
        let mut parts = input.split('.');
        let mut version = [0; 3];
        for number in &mut version {
            let part = parts.next()?;
            if part.len() > 9
                || (part.len() > 1 && part.starts_with('0'))
                || !part.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            *number = part.parse().ok()?;
        }
        parts.next().is_none().then_some(Self(version))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [major, minor, patch] = self.0;
        write!(f, "{major}.{minor}.{patch}")
    }
}

#[derive(Clone, Debug)]
pub struct Release {
    pub(super) version: Version,
    notes: String,
    setup: Asset,
    pub(super) checksums: Asset,
}

#[derive(Clone, Debug)]
pub(super) struct Asset {
    pub(super) name: String,
    pub(super) url: Url,
    pub(super) size: u64,
    pub(super) sha256: [u8; 32],
}

impl Release {
    pub fn version(&self) -> String {
        self.version.to_string()
    }
    pub fn notes(&self) -> &str {
        &self.notes
    }
    #[cfg(test)]
    pub fn release_page(&self) -> String {
        format!("{SITE}/tag/v{}", self.version)
    }
    pub fn setup_size(&self) -> u64 {
        self.setup.size
    }

    pub(super) fn setup(&self) -> &Asset {
        &self.setup
    }

    pub(super) fn verify_checksums(&self, bytes: &[u8]) -> Result<(), UpgradeError> {
        if bytes.len() as u64 != self.checksums.size {
            return Err(UpgradeError::Size);
        }
        if <[u8; 32]>::from(Sha256::digest(bytes)) != self.checksums.sha256 {
            return Err(UpgradeError::Digest);
        }
        let text = std::str::from_utf8(bytes).map_err(|_| UpgradeError::InvalidChecksums)?;
        let mut setup = None;
        // The project publishes one GNU-style SHA-256 line for Setup with no path components.
        for line in text.lines() {
            let (hex, name) = line
                .split_once("  ")
                .or_else(|| line.split_once(" *"))
                .ok_or(UpgradeError::InvalidChecksums)?;
            let digest = parse_hex(hex).ok_or(UpgradeError::InvalidChecksums)?;
            if name != self.setup.name || setup.replace(digest).is_some() {
                return Err(UpgradeError::InvalidChecksums);
            }
        }
        let Some(setup) = setup else {
            return Err(UpgradeError::InvalidChecksums);
        };
        if setup != self.setup.sha256 {
            return Err(UpgradeError::Digest);
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct ApiRelease {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    body: Option<String>,
    assets: Vec<ApiAsset>,
}

#[derive(Deserialize)]
struct ApiAsset {
    id: u64,
    name: String,
    state: String,
    size: u64,
    digest: Option<String>,
    browser_download_url: String,
}

pub(super) fn parse(bytes: &[u8]) -> Result<Release, UpgradeError> {
    let raw: ApiRelease =
        serde_json::from_slice(bytes).map_err(|_| UpgradeError::InvalidRelease)?;
    if raw.draft || raw.prerelease || raw.assets.len() > 128 {
        return Err(UpgradeError::InvalidRelease);
    }
    let version = raw
        .tag_name
        .strip_prefix('v')
        .and_then(Version::parse)
        .ok_or(UpgradeError::InvalidRelease)?;
    let prefix = format!("Ghost-Downloader-RS-v{version}");
    let read = |suffix: &str, max| {
        let name = format!("{prefix}-{suffix}");
        let mut assets = raw.assets.iter().filter(|asset| asset.name == name);
        let asset = assets.next().ok_or(UpgradeError::InvalidRelease)?;
        let expected = format!("{SITE}/download/v{version}/{name}");
        if assets.next().is_some()
            || asset.id == 0
            || asset.state != "uploaded"
            || asset.browser_download_url != expected
        {
            return Err(UpgradeError::InvalidRelease);
        }
        if !(1..=max).contains(&asset.size) {
            return Err(UpgradeError::Size);
        }
        let sha256 = asset
            .digest
            .as_deref()
            .and_then(|s| s.strip_prefix("sha256:"))
            .and_then(parse_hex)
            .ok_or(UpgradeError::InvalidRelease)?;
        let url = Url::parse(&expected).map_err(|_| UpgradeError::InvalidRelease)?;
        Ok((
            asset.id,
            Asset {
                name,
                url,
                size: asset.size,
                sha256,
            },
        ))
    };
    let (setup_id, setup) = read("Windows-x64-Setup.exe", SETUP_LIMIT)?;
    let (sums_id, checksums) = read("SHA256SUMS.txt", CHECKSUMS_LIMIT)?;
    if setup_id == sums_id {
        return Err(UpgradeError::InvalidRelease);
    }
    let notes = raw
        .body
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .take(32_768)
        .collect();
    Ok(Release {
        version,
        notes,
        setup,
        checksums,
    })
}

pub(super) fn parse_hex(input: &str) -> Option<[u8; 32]> {
    if input.len() != 64 || !input.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut digest = [0; 32];
    for (index, byte) in digest.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&input[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(digest)
}
