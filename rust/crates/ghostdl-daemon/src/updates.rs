//! Stable release notifications, on demand. There is no background timer and
//! neither downloaded code nor release text is evaluated or opened as a URL.
use crate::http::HttpClients;
use crate::storage::{atomic_write_bytes, now_unix_secs};
use ghostdl_core::APP_VERSION;
use ghostdl_core::config::ProxyConfig;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

const LATEST: &str = "https://api.github.com/repos/Eureka-o/Ghost-Downloader-RS/releases/latest";
const DAILY: i64 = 24 * 3600;
const RETRY: i64 = 3 * 3600;
const MANUAL_RETRY: i64 = 30;
const MAX_BODY: usize = 512 * 1024;

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}
#[derive(Deserialize)]
struct Asset { name: String }

fn version(input: &str) -> Option<[u32; 3]> {
    let mut parts = input.split('.');
    let mut out = [0; 3];
    for x in &mut out {
        let part = parts.next()?;
        if part.len() > 9 || (part.len() > 1 && part.starts_with('0'))
            || !part.bytes().all(|c| c.is_ascii_digit()) { return None; }
        *x = part.parse().ok()?;
    }
    parts.next().is_none().then_some(out)
}

fn release_version(body: &[u8]) -> Result<String, ()> {
    let release: Release = serde_json::from_slice(body).map_err(|_| ())?;
    let v = release.tag_name.strip_prefix('v').ok_or(())?;
    version(v).ok_or(())?;
    let installer = format!("Ghost-Downloader-RS-v{v}-Windows-x64-Setup.exe");
    let checksums = format!("Ghost-Downloader-RS-v{v}-SHA256SUMS.txt");
    if release.draft || release.prerelease ||
        ![installer, checksums].iter().all(|name| release.assets.iter().any(|file| &file.name == name)) {
        return Err(());
    }
    Ok(v.to_owned())
}

async fn fetch(proxy: &ProxyConfig) -> Result<String, ()> {
    let clients = HttpClients::build(proxy).map_err(|_| ())?;
    let mut response = clients.client_for_direct().get(LATEST)
        .timeout(Duration::from_secs(9))
        .header("User-Agent", concat!("Ghost-Downloader-RS/", env!("CARGO_PKG_VERSION")))
        .header("Accept", "application/vnd.github+json")
        .send().await.map_err(|_| ())?;
    if response.status() != reqwest::StatusCode::OK ||
        response.content_length().is_some_and(|len| len > MAX_BODY as u64) {
        return Err(());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| ())? {
        if body.len() + chunk.len() > MAX_BODY { return Err(()); }
        body.extend_from_slice(&chunk);
    }
    release_version(&body)
}

#[derive(Default, Serialize, Deserialize)]
struct Cache {
    #[serde(skip)]
    loaded: bool,
    attempted: i64,
    checked: i64,
    version: String,
}

impl Cache {
    fn fresh(&self, now: i64, manual: bool) -> bool {
        let delay = if manual { MANUAL_RETRY }
            else if self.checked == self.attempted { DAILY } else { RETRY };
        self.attempted > 0 && (0..delay).contains(&now.saturating_sub(self.attempted))
    }
}

#[derive(Clone, Default)]
pub struct Updates(Arc<Mutex<Cache>>);

impl Updates {
    /// The mutex coalesces a panel and window opened at the same time.
    /// This is run from a separate async task, never on the command dispatcher.
    pub async fn check(&self, path: PathBuf, proxy: ProxyConfig, manual: bool) -> Result<(i64, Option<String>), ()> {
        let mut cache = self.0.lock().await;
        if !cache.loaded {
            if let Ok(bytes) = std::fs::read(&path)
                && bytes.len() < 1024
                && let Ok(stored) = serde_json::from_slice(&bytes) {
                *cache = stored;
            }
            cache.loaded = true;
        }
        let now = now_unix_secs();
        if !cache.fresh(now, manual) {
            let result = fetch(&proxy).await;
            cache.attempted = now;
            if let Ok(v) = result {
                cache.checked = now;
                cache.version = v;
            }
            if let Ok(bytes) = serde_json::to_vec(&*cache) {
                let _ = atomic_write_bytes(&path, &bytes);
            }
        }
        if cache.checked != cache.attempted { return Err(()); }
        let latest = version(&cache.version).ok_or(())?;
        Ok((cache.checked, (latest > version(APP_VERSION).ok_or(())?).then(|| cache.version.clone())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_complete_stable_builds_with_windows_checksums() {
        let mut r = serde_json::json!({
            "tag_name":"v0.10.2", "draft":false, "prerelease":false,
            "assets":[{"name":"Ghost-Downloader-RS-v0.10.2-Windows-x64-Setup.exe"},{"name":"Ghost-Downloader-RS-v0.10.2-SHA256SUMS.txt"}]
        });
        let read = |v: &serde_json::Value| release_version(&serde_json::to_vec(v).unwrap());
        assert_eq!(read(&r).unwrap(), "0.10.2");
        assert!(version("0.10.2") > version("0.9.19"));
        for bad in ["0.10", "00.9.1", "1.2.3-rc1", "4/../", "1.2.3.4", "0.2.+3", ""] {
            assert!(version(bad).is_none());
        }
        r["prerelease"] = true.into();
        assert!(read(&r).is_err());
        r["prerelease"] = false.into();
        r["assets"].as_array_mut().unwrap().pop();
        assert!(read(&r).is_err());
    }

    #[test]
    fn automatic_checks_are_quiet_and_manual_checks_are_bounded() {
        let mut state = Cache { attempted:100, checked:100, ..Cache::default() };
        assert!(state.fresh(100 + DAILY - 1, false));
        assert!(!state.fresh(100 + DAILY, false));
        assert!(!state.fresh(99, false));
        assert!(!state.fresh(100 + MANUAL_RETRY, true));
        assert!(state.fresh(102, true));
        state.checked = 90;
        assert!(!state.fresh(100 + RETRY, false));
    }
}
