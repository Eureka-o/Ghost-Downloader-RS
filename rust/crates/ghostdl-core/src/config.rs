use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const CONFIG_SCHEMA_VERSION: u32 = 2;
pub const GITHUB_AUTO: &str = "__auto__";
pub const GITHUB_CUSTOM: &str = "__custom__";
pub const DEFAULT_HF_MIRROR: &str = "https://hf-mirror.com";

pub const GITHUB_SITES: [&str; 21] = [
    "https://gh-proxy.com",
    "https://gh-proxy.org",
    "https://cdn.gh-proxy.org",
    "https://edgeone.gh-proxy.org",
    "https://hk.gh-proxy.org",
    "https://ghfast.top",
    "https://ghfile.geekertao.top",
    "https://gh.chjina.com",
    "https://gh.monlor.com",
    "https://gh.jasonzeng.dev",
    "https://ghproxy.monkeyray.net",
    "https://github.ednovas.xyz",
    "https://gh.nxnow.top",
    "https://ghproxy.cxkpro.top",
    "https://fastgit.cc",
    "https://gh.zwy.one",
    "https://gitproxy.mrhjx.cn",
    "https://github.boki.moe",
    "https://gh.xxooo.cf",
    "https://gh.llkk.cc",
    "https://wget.la",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ConflictPolicy {
    Ask,
    Rename,
    Overwrite,
    Skip,
}

impl Default for ConflictPolicy {
    fn default() -> Self {
        Self::Rename
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyMode {
    /// Direct connection without using Windows system proxy or HTTP(S)_PROXY env vars.
    Direct,
    /// Follow system / environment proxy settings.
    System,
    /// Use an explicit custom proxy URL (e.g. http://127.0.0.1:7890).
    Custom,
}

impl Default for ProxyMode {
    fn default() -> Self {
        Self::Direct
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyConfig {
    #[serde(default)]
    pub mode: ProxyMode,
    #[serde(default)]
    pub custom_url: Option<String>,
    /// Mirror sites (GitHub proxies & HF mirrors) always bypass system proxy when enabled.
    #[serde(default = "default_true")]
    pub bypass_proxy_for_mirrors: bool,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            mode: ProxyMode::Direct,
            custom_url: None,
            bypass_proxy_for_mirrors: true,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_browser_port")]
    pub port: u16,
    #[serde(default = "default_true")]
    pub auto_select_port: bool,
    #[serde(default)]
    pub should_draft_taken_download: bool,
    #[serde(default)]
    pub pair_token: String,
}

impl Default for BrowserConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            port: 14370,
            auto_select_port: true,
            should_draft_taken_download: false,
            pair_token: String::new(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GithubConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_github_site")]
    pub selected_site: String,
    #[serde(default)]
    pub custom_site: Option<String>,
}

impl Default for GithubConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            selected_site: GITHUB_AUTO.to_string(),
            custom_site: None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HuggingFaceConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_hf_mirror")]
    pub mirror: String,
    #[serde(default)]
    pub custom_mirror: Option<String>,
    /// Whether an HF access token is currently stored in the protected daemon store.
    #[serde(default)]
    pub has_token: bool,
    #[serde(default)]
    pub allow_token_on_mirror: bool,
}

impl Default for HuggingFaceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mirror: DEFAULT_HF_MIRROR.to_string(),
            custom_mirror: None,
            has_token: false,
            allow_token_on_mirror: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    Auto,
    Dark,
    Light,
}

impl Default for ThemeMode {
    fn default() -> Self {
        Self::Auto
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default = "default_download_folder")]
    pub download_folder: PathBuf,
    #[serde(default)]
    pub conflict_policy: ConflictPolicy,

    #[serde(default = "default_max_active_tasks")]
    pub max_active_tasks: u16,
    #[serde(default = "default_initial_workers")]
    pub initial_workers: u16,
    #[serde(default = "default_max_workers")]
    pub max_workers: u16,
    #[serde(default = "default_max_global_workers")]
    pub max_global_workers: u16,
    #[serde(default = "default_min_segment_bytes")]
    pub min_segment_bytes: u64,
    #[serde(default = "default_true")]
    pub auto_speedup: bool,
    #[serde(default)]
    pub speed_limit_enabled: bool,
    #[serde(default)]
    pub speed_limit_bps: Option<u64>,
    #[serde(default = "default_true")]
    pub sparse_files: bool,

    #[serde(default)]
    pub proxy: ProxyConfig,
    #[serde(default)]
    pub browser: BrowserConfig,
    #[serde(default)]
    pub github: GithubConfig,
    #[serde(default)]
    pub huggingface: HuggingFaceConfig,

    #[serde(default = "default_true")]
    pub start_in_tray: bool,
    #[serde(default)]
    pub auto_start: bool,
    #[serde(default = "default_true")]
    pub efficiency_mode: bool,
    #[serde(default = "default_true")]
    pub trim_idle_working_set: bool,
    #[serde(default)]
    pub theme: ThemeMode,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            schema_version: CONFIG_SCHEMA_VERSION,
            download_folder: default_download_folder(),
            conflict_policy: ConflictPolicy::Rename,
            max_active_tasks: default_max_active_tasks(),
            initial_workers: default_initial_workers(),
            max_workers: default_max_workers(),
            max_global_workers: default_max_global_workers(),
            min_segment_bytes: default_min_segment_bytes(),
            auto_speedup: true,
            speed_limit_enabled: false,
            speed_limit_bps: None,
            sparse_files: true,
            proxy: ProxyConfig::default(),
            browser: BrowserConfig::default(),
            github: GithubConfig::default(),
            huggingface: HuggingFaceConfig::default(),
            start_in_tray: true,
            auto_start: false,
            efficiency_mode: true,
            trim_idle_working_set: true,
            theme: ThemeMode::Auto,
        }
    }
}

impl AppConfig {
    /// Parses JSON config bytes and migrates v1 speed limit state into v2.
    pub fn from_json_with_migration(raw: &[u8]) -> Result<Self, String> {
        let value: serde_json::Value =
            serde_json::from_slice(raw).map_err(|e| format!("parse config json failed: {e}"))?;
        let old_schema = value
            .get("schemaVersion")
            .and_then(|v| v.as_u64())
            .unwrap_or(1);
        let has_enabled_key = value.get("speedLimitEnabled").is_some();
        let mut cfg: Self = serde_json::from_value(value)
            .map_err(|e| format!("deserialize config failed: {e}"))?;
        if old_schema < 2 && !has_enabled_key && cfg.speed_limit_bps.is_some_and(|v| v > 0) {
            cfg.speed_limit_enabled = true;
        }
        cfg.normalize();
        Ok(cfg)
    }

    pub fn effective_speed_limit_bps(&self) -> Option<u64> {
        if self.speed_limit_enabled {
            self.speed_limit_bps.filter(|&v| v > 0)
        } else {
            None
        }
    }

    pub fn normalize(&mut self) {
        self.schema_version = CONFIG_SCHEMA_VERSION;
        self.max_active_tasks = self.max_active_tasks.clamp(1, 16);
        self.initial_workers = self.initial_workers.clamp(1, 32);
        self.max_workers = self.max_workers.clamp(self.initial_workers, 64);
        self.max_global_workers = self.max_global_workers.clamp(self.max_workers, 128);
        self.min_segment_bytes = self.min_segment_bytes.clamp(64 * 1024, 100 * 1024 * 1024);
        if self.speed_limit_bps == Some(0) {
            self.speed_limit_bps = None;
        }
        if self.browser.port == 0 {
            self.browser.port = 14370;
        }
        if self
            .proxy
            .custom_url
            .as_deref()
            .is_some_and(|s| s.trim().is_empty())
        {
            self.proxy.custom_url = None;
        }
        if self
            .github
            .custom_site
            .as_deref()
            .is_some_and(|s| s.trim().is_empty())
        {
            self.github.custom_site = None;
        }
        if self.github.selected_site.trim().is_empty() {
            self.github.selected_site = GITHUB_AUTO.to_string();
        }
        if self
            .huggingface
            .custom_mirror
            .as_deref()
            .is_some_and(|s| s.trim().is_empty())
        {
            self.huggingface.custom_mirror = None;
        }
        if self.huggingface.mirror.trim().is_empty() {
            self.huggingface.mirror = DEFAULT_HF_MIRROR.to_string();
        }
        if self.download_folder.as_os_str().is_empty() {
            self.download_folder = default_download_folder();
        }
    }
}

pub fn default_download_folder() -> PathBuf {
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let dl = PathBuf::from(&profile).join("Downloads");
        if dl.exists() {
            return dl;
        }
        return PathBuf::from(profile);
    }
    PathBuf::from(".")
}

fn default_true() -> bool {
    true
}
fn default_schema_version() -> u32 {
    CONFIG_SCHEMA_VERSION
}
fn default_browser_port() -> u16 {
    14370
}
fn default_github_site() -> String {
    GITHUB_AUTO.to_string()
}
fn default_hf_mirror() -> String {
    DEFAULT_HF_MIRROR.to_string()
}
fn default_max_active_tasks() -> u16 {
    3
}
fn default_initial_workers() -> u16 {
    8
}
fn default_max_workers() -> u16 {
    16
}
fn default_max_global_workers() -> u16 {
    32
}
fn default_min_segment_bytes() -> u64 {
    2 * 1024 * 1024
}
