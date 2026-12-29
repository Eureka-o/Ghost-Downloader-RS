use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const CONFIG_SCHEMA_VERSION: u32 = 2;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LinkOptions {
    pub wrapped_links_enabled: bool,
    pub arxiv_enabled: bool,
}

impl Default for LinkOptions {
    fn default() -> Self {
        Self {
            wrapped_links_enabled: true,
            arxiv_enabled: true,
        }
    }
}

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
        Self::System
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
            mode: ProxyMode::default(),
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
    #[serde(default = "default_true")]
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
            should_draft_taken_download: true,
            pair_token: String::new(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GithubConfig {
    /// Public downloads prefer one mirror. Sensitive requests stay on their origin.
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
    /// Public downloads prefer one mirror. Sensitive requests stay on their origin.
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

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default = "default_download_folder")]
    pub download_folder: PathBuf,
    #[serde(default)]
    pub reuse_folder:bool,
    #[serde(default)]
    pub clipboard_suggestions:bool,
    #[serde(default)]
    pub clipboard_ignore:Vec<String>,
    #[serde(default)]
    pub clipboard_inspect:bool,
    #[serde(default)]
    pub setup_complete:bool,
    #[serde(default)]
    pub settings_order: Vec<u8>,
    #[serde(default)]
    pub settings_collapsed: Vec<u8>,
    #[serde(default)]
    pub conflict_policy: ConflictPolicy,
    #[serde(default)]
    pub categories: crate::category::Categories,
    #[serde(default)]
    pub link_packs: LinkOptions,
    #[serde(default)]
    pub ed2k:Ed2kConfig,
    #[serde(default)]
    pub torrent_enabled:bool,
    #[serde(default)]
    pub torrent:crate::task::TorrentOptions,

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
    /// A zero value disables speed-driven failover, not recovery on errors.
    #[serde(default = "default_mirror_floor")]
    pub mirror_min_bps: u64,
    #[serde(default)]
    pub speed_limit_enabled: bool,
    #[serde(default)]
    pub speed_limit_bps: Option<u64>,
    #[serde(default = "default_true")]
    pub sparse_files: bool,
    #[serde(default)]
    pub preserve_modified: bool,

    #[serde(default)]
    pub proxy: ProxyConfig,
    #[serde(default)]
    pub network:crate::network_rules::NetworkRules,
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
    pub auto_exit_idle: bool,
    #[serde(default = "default_idle_exit_secs")]
    pub idle_exit_secs: u64,
    #[serde(default="default_close_action")]
    pub close_action:String,
    #[serde(default)]
    pub download_panel:bool,
    #[serde(default)]
    pub notify_complete: bool,
    #[serde(default="default_notice_mode")]
    pub notice_mode:String,
    #[serde(default)]
    pub notice_sound:bool,
    #[serde(default)]
    pub hide_tray_icon: bool,
    #[serde(default="default_true")]
    pub recycle_deleted:bool,
    #[serde(default)]
    pub clean_missing:bool,
    #[serde(default)]
    pub delete_with_file:bool,
    #[serde(default = "default_true")]
    pub notify_failure: bool,
    #[serde(default = "default_true")]
    pub efficiency_mode: bool,
    #[serde(default = "default_true")]
    pub trim_idle_working_set: bool,
    #[serde(default="default_language")]
    pub language:String,
    #[serde(default="default_backdrop")]
    pub backdrop:String,
    #[serde(default)]
    pub theme: ThemeMode,
    #[serde(default = "default_true")]
    pub update_checks: bool,
    #[serde(default)]
    pub skipped_version: Option<String>,
    #[serde(default)]
    pub remind_after: i64,
}

/// No P2P worker is started at login. These settings are consulted only
/// when an eD2k transfer has been requested and the user has opted in.
#[derive(Clone,Debug,Default,PartialEq,Eq,Serialize,Deserialize)]
#[serde(default,rename_all="camelCase")]
pub struct Ed2kConfig {
    pub enabled:bool,
    pub allow_upload:bool,
    pub allow_incoming:bool,
    pub listen_port:u16,
    pub enable_kad:bool,
    pub enable_upnp:bool,
    pub upload_limit_bps:u64,
    pub server_lists:Vec<PathBuf>,
    pub node_lists:Vec<PathBuf>,
}

fn default_idle_exit_secs() -> u64 {
    15
}
fn default_close_action()->String{"background".to_string()}
fn default_notice_mode()->String{"system".into()}
fn default_language()->String{"auto".to_string()}
fn default_backdrop()->String{"auto".to_string()}
impl Default for AppConfig {
    fn default() -> Self {
        Self {
            schema_version: CONFIG_SCHEMA_VERSION,
            download_folder: default_download_folder(),
            clipboard_suggestions:false,clipboard_ignore:vec![],clipboard_inspect:false,
            reuse_folder:false,setup_complete:false,settings_order:Vec::new(),settings_collapsed:Vec::new(),
            conflict_policy: ConflictPolicy::Rename,
            categories: Default::default(),
            link_packs: Default::default(),
            ed2k:Default::default(),
            torrent_enabled:false,
            torrent:Default::default(),
            max_active_tasks: default_max_active_tasks(),
            initial_workers: default_initial_workers(),
            max_workers: default_max_workers(),
            max_global_workers: default_max_global_workers(),
            min_segment_bytes: default_min_segment_bytes(),
            auto_speedup: true,
            mirror_min_bps: default_mirror_floor(),
            speed_limit_enabled: false,
            speed_limit_bps: None,
            sparse_files: true,
            preserve_modified: false,
            proxy: ProxyConfig::default(),
            network:Default::default(),
            browser: BrowserConfig::default(),
            github: GithubConfig::default(),
            huggingface: HuggingFaceConfig::default(),
            start_in_tray: true,
            auto_start: false,
            auto_exit_idle: true,
            idle_exit_secs: default_idle_exit_secs(),
            close_action:default_close_action(),
            download_panel:false,
            notify_complete: false,
            notice_mode:default_notice_mode(),
            notice_sound:false,
            hide_tray_icon: false,
            recycle_deleted:true,
            clean_missing:false,
            delete_with_file:false,
            notify_failure: true,
            efficiency_mode: true,
            trim_idle_working_set: true,
            language:default_language(),
            backdrop:default_backdrop(),
            theme: ThemeMode::Auto,
            update_checks: true,
            skipped_version: None,
            remind_after: 0,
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
        cfg.categories.validate().map_err(String::from)?;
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
        self.idle_exit_secs = self.idle_exit_secs.clamp(1, 3600);
        self.clipboard_ignore.retain(|k|matches!(k.as_str(),"http"|"github"|"huggingface"|"media"|"torrent"));
        self.clipboard_ignore.sort();self.clipboard_ignore.dedup();
        for keys in [&mut self.settings_order,&mut self.settings_collapsed]{
            let mut seen=[false;128];
            keys.retain(|&k|k<128 && !std::mem::replace(&mut seen[k as usize],true));
        }
        if self.notice_mode == "app" {
            self.notice_mode = "popup".to_string();
        } else if !matches!(self.notice_mode.as_str(), "off" | "system" | "popup") {
            self.notice_mode = default_notice_mode();
        }
        if !matches!(self.close_action.as_str(),"background"|"quit"|"ask"){self.close_action=default_close_action();}
        if !matches!(self.language.as_str(),"en"|"zh-CN"|"auto"){self.language=default_language();}
        if !matches!(self.backdrop.as_str(),"auto"|"off"|"mica"|"acrylic"){self.backdrop=default_backdrop();}
        self.schema_version = CONFIG_SCHEMA_VERSION;
        self.mirror_min_bps = self.mirror_min_bps.min(1_000_000_000);
        self.max_active_tasks = self.max_active_tasks.clamp(1, 16);
        self.max_workers = self.max_workers.clamp(1, 64);
        self.initial_workers = self.initial_workers.clamp(1, self.max_workers.min(32));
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

#[cfg(windows)]
fn windows_known_downloads_folder() -> Option<PathBuf> {
    use std::ffi::{OsString, c_void};
    use std::os::windows::ffi::OsStringExt;
    use std::ptr::null_mut;

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    const FOLDERID_DOWNLOADS: Guid = Guid {
        data1: 0x374D_E290,
        data2: 0x123F,
        data3: 0x4565,
        data4: [0x91, 0x64, 0x39, 0xC4, 0x92, 0x5E, 0x46, 0x7B],
    };

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHGetKnownFolderPath(
            rfid: *const Guid,
            dw_flags: u32,
            h_token: *mut c_void,
            ppsz_path: *mut *mut u16,
        ) -> i32;
    }
    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoTaskMemFree(pv: *mut c_void);
    }

    let mut psz_path: *mut u16 = null_mut();
    let hr = unsafe { SHGetKnownFolderPath(&FOLDERID_DOWNLOADS, 0, null_mut(), &mut psz_path) };
    if psz_path.is_null() {
        return None;
    }
    let result = if hr >= 0 {
        unsafe {
            let mut len = 0usize;
            while *psz_path.add(len) != 0 {
                len += 1;
            }
            let wide = std::slice::from_raw_parts(psz_path, len);
            (!wide.is_empty()).then(|| PathBuf::from(OsString::from_wide(wide)))
        }
    } else {
        None
    };
    unsafe {
        CoTaskMemFree(psz_path.cast());
    }
    result.filter(|p| !p.as_os_str().is_empty())
}

pub fn default_download_folder() -> PathBuf {
    #[cfg(windows)]
    if let Some(dl) = windows_known_downloads_folder() {
        return dl;
    }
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
fn default_mirror_floor() -> u64 {1_000_000}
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
    512 * 1024
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_download_folder_resolves_windows_known_folder() {
        let folder = default_download_folder();
        assert!(!folder.as_os_str().is_empty());
        assert!(folder.is_absolute());
        #[cfg(windows)]
        if let Some(known) = windows_known_downloads_folder() {
            assert_eq!(folder, known);
        }
    }

    #[test]
    fn new_profiles_follow_the_system_and_old_explicit_routes_survive() {
        let fresh = AppConfig::default();
        assert_eq!(fresh.proxy.mode, ProxyMode::System);
        assert!(fresh.proxy.bypass_proxy_for_mirrors);
        for raw in ["{}", r#"{"proxy":{}}"#] {
            let cfg: AppConfig = serde_json::from_str(raw).unwrap();
            assert_eq!(cfg.proxy, fresh.proxy);
        }
        for mode in ["direct", "custom", "system"] {
            let cfg: AppConfig = serde_json::from_value(serde_json::json!({
                "proxy": {"mode": mode, "customUrl": "http://127.0.0.1:18181", "bypassProxyForMirrors": false}
            })).unwrap();
            assert_eq!(serde_json::to_value(&cfg.proxy.mode).unwrap(), mode);
            assert!(!cfg.proxy.bypass_proxy_for_mirrors);
        }
    }

    #[test]
    fn default_config_enables_auto_exit_and_serializes_browser_fields() {
        let cfg = AppConfig::default();
        assert!(cfg.auto_exit_idle);
        let value = serde_json::to_value(&cfg).unwrap();
        assert_eq!(value["autoExitIdle"], true);
        assert_eq!(value["idleExitSecs"], 15);
        assert!(serde_json::from_str::<AppConfig>("{}").unwrap().auto_exit_idle);
        assert!(!serde_json::from_str::<AppConfig>(r#"{"autoExitIdle":false}"#).unwrap().auto_exit_idle);
        assert_eq!(value["hideTrayIcon"], false);
        assert_eq!(value["browser"]["port"], 14370);
        assert_eq!(value["browser"]["autoSelectPort"], true);
        assert_eq!(value["browser"]["pairToken"], "");
        assert!(cfg.browser.should_draft_taken_download);
        assert_eq!(cfg.initial_workers, 8);
        assert_eq!(cfg.min_segment_bytes, 512 * 1024);
        let parsed: AppConfig = serde_json::from_str("{}").unwrap();
        assert!(parsed.browser.should_draft_taken_download);
        assert_eq!(parsed.idle_exit_secs, 15);
        let mut lowered = AppConfig {
            initial_workers: 8,
            max_workers: 3,
            max_global_workers: 2,
            ..AppConfig::default()
        };
        lowered.normalize();
        assert_eq!(lowered.max_workers, 3);
        assert_eq!(lowered.initial_workers, 3);
        assert_eq!(lowered.max_global_workers, 3);
    }

    #[test]
    fn desktop_idle_delay_and_browser_preferences_survive_upgrades() {
        let mut cfg: AppConfig = serde_json::from_str(
            r#"{"autoExitIdle":false,"browser":{"shouldDraftTakenDownload":false}}"#,
        ).unwrap();
        cfg.normalize();
        assert!(!cfg.auto_exit_idle);
        assert_eq!(cfg.idle_exit_secs, 15);
        assert!(!cfg.browser.should_draft_taken_download);
        for (value, expected) in [(0, 1), (47, 47), (3601, 3600)] {
            cfg.idle_exit_secs = value;
            cfg.normalize();
            assert_eq!(cfg.idle_exit_secs, expected);
        }
        let partial: AppConfig = serde_json::from_str(r#"{"browser":{"port":14370}}"#).unwrap();
        assert!(partial.browser.should_draft_taken_download);
    }

    #[test]
    fn notice_mode_normalizes_legacy_app_to_popup() {
        let mut cfg = AppConfig {
            notice_mode: "app".into(),
            ..AppConfig::default()
        };
        cfg.normalize();
        assert_eq!(cfg.notice_mode, "popup");
        cfg.normalize();
        assert_eq!(cfg.notice_mode, "popup");
        cfg.notice_mode = "invalid".into();
        cfg.normalize();
        assert_eq!(cfg.notice_mode, "system");
    }
}
