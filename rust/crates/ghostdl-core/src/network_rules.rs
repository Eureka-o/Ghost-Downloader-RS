// SPDX-License-Identifier: GPL-3.0-only
//! Validated, opt-in settings shared by the download engine and the editor.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::net::{IpAddr, Ipv6Addr};

pub const MAX_PRESETS: usize = 32;
pub const MAX_HOSTS: usize = 32;
pub const MAX_HEADER_VALUE_BYTES: usize = 512;
pub const PRESET_HEADERS: &[&str] = &[
    "accept",
    "accept-language",
    "cache-control",
    "dnt",
    "pragma",
    "sec-gpc",
    "user-agent",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ConnectionSettings {
    pub connect_timeout_secs: u16,
    pub read_timeout_secs: u16,
    pub pool_idle_timeout_secs: u16,
    pub pool_max_idle_per_host: u16,
}

impl Default for ConnectionSettings {
    fn default() -> Self {
        Self {
            connect_timeout_secs: 10,
            read_timeout_secs: 30,
            pool_idle_timeout_secs: 15,
            pool_max_idle_per_host: 2,
        }
    }
}

impl ConnectionSettings {
    pub fn validate(&self) -> Result<(), NetworkRuleError> {
        let valid = (1..=120).contains(&self.connect_timeout_secs)
            && (1..=600).contains(&self.read_timeout_secs)
            && (1..=300).contains(&self.pool_idle_timeout_secs)
            && self.pool_max_idle_per_host <= 16;
        valid.then_some(()).ok_or(NetworkRuleError::ConnectionRange)
    }
}

#[derive(Clone, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct HeaderPreset {
    pub name: String,
    pub headers: BTreeMap<String, String>,
}

impl fmt::Debug for HeaderPreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HeaderPreset")
            .field("header_count", &self.headers.len())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SitePreset {
    pub name: String,
    pub enabled: bool,
    /// Exact DNS names or IP literals, or `*.example.test` to include the apex and subdomains.
    pub hosts: Vec<String>,
    pub header_preset: Option<String>,
    pub user_agent: Option<String>,
}

impl fmt::Debug for SitePreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SitePreset")
            .field("enabled", &self.enabled)
            .field("host_count", &self.hosts.len())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct NetworkRules {
    pub header_presets: Vec<HeaderPreset>,
    pub active_header_preset: Option<String>,
    pub site_presets: Vec<SitePreset>,
    pub connection: ConnectionSettings,
    /// UI convenience only. The proxy selected in AppConfig still controls routing.
    pub recent_custom_proxy: Option<String>,
}

impl fmt::Debug for NetworkRules {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NetworkRules")
            .field("header_preset_count", &self.header_presets.len())
            .field("site_preset_count", &self.site_presets.len())
            .field("connection", &self.connection)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NetworkRuleError {
    TooManyPresets,
    InvalidName,
    DuplicateName,
    InvalidHost,
    DuplicateHost,
    InvalidHeader,
    DuplicateHeader,
    UnknownHeaderPreset,
    InvalidProxy,
    ConnectionRange,
}

impl fmt::Display for NetworkRuleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TooManyPresets => "Use at most 32 header presets and 32 site presets.",
            Self::InvalidName => "Use a preset name of 1 to 96 bytes without control characters.",
            Self::DuplicateName => "Preset names must be unique within each list.",
            Self::InvalidHost => "Use 1 to 32 DNS names or IP addresses, with an optional leading wildcard for DNS suffixes.",
            Self::DuplicateHost => "Each host pattern must occur only once in a site preset.",
            Self::InvalidHeader => "Use a supported preset header and a printable ASCII value of 1 to 512 bytes.",
            Self::DuplicateHeader => "A preset header name can occur only once.",
            Self::UnknownHeaderPreset => "Select an existing header preset.",
            Self::InvalidProxy => "Use an HTTP or HTTPS proxy address without credentials, a path, or a query.",
            Self::ConnectionRange => "Use 1–120 s for connection, 1–600 s for reads, 1–300 s for idle timeout, and 0–16 idle connections per host.",
        })
    }
}

impl std::error::Error for NetworkRuleError {}

impl NetworkRules {
    pub fn validate(&self) -> Result<(), NetworkRuleError> {
        use NetworkRuleError as Error;
        self.connection.validate()?;
        if self.header_presets.len() > MAX_PRESETS || self.site_presets.len() > MAX_PRESETS {
            return Err(Error::TooManyPresets);
        }
        validate_names(
            self.header_presets
                .iter()
                .map(|preset| preset.name.as_str()),
        )?;
        validate_names(self.site_presets.iter().map(|preset| preset.name.as_str()))?;
        for preset in &self.header_presets {
            validate_headers(&preset.headers)?;
        }
        let has_preset = |name: &str| self.header_preset(name).is_some();
        if self
            .active_header_preset
            .as_deref()
            .is_some_and(|name| !has_preset(name))
        {
            return Err(Error::UnknownHeaderPreset);
        }
        for preset in &self.site_presets {
            if preset.hosts.is_empty() || preset.hosts.len() > MAX_HOSTS {
                return Err(Error::InvalidHost);
            }
            let mut hosts = HashSet::new();
            for host in &preset.hosts {
                if !hosts.insert(normalize_host_pattern(host)?) {
                    return Err(Error::DuplicateHost);
                }
            }
            if preset
                .header_preset
                .as_deref()
                .is_some_and(|name| !has_preset(name))
            {
                return Err(Error::UnknownHeaderPreset);
            }
            if preset
                .user_agent
                .as_deref()
                .is_some_and(|value| !valid_value(value))
            {
                return Err(Error::InvalidHeader);
            }
        }
        if let Some(proxy) = &self.recent_custom_proxy {
            normalize_proxy_endpoint(proxy)?;
        }
        Ok(())
    }

    pub fn header_preset(&self, name: &str) -> Option<&HeaderPreset> {
        self.header_presets
            .iter()
            .find(|preset| preset.name.eq_ignore_ascii_case(name))
    }

    /// Uses list order. A wildcard matches only at a DNS label boundary.
    /// Call with the original request hostname, never a redirect or mirror hostname.
    pub fn site_for_host(&self, host: &str) -> Option<&SitePreset> {
        let mut enabled = self.site_presets.iter().filter(|preset| preset.enabled);
        let first = enabled.next()?;
        let host = normalize_host(host)?;
        std::iter::once(first).chain(enabled).find(|preset| {
            preset.hosts.iter().any(|pattern| {
                normalize_host_pattern(pattern).is_ok_and(|pattern| {
                    if let Some(suffix) = pattern.strip_prefix("*.") {
                        host == suffix
                            || host
                                .strip_suffix(suffix)
                                .is_some_and(|base| base.ends_with('.'))
                    } else {
                        host == pattern
                    }
                })
            })
        })
    }

    /// Apply only to a per-request config snapshot after a cross-origin link
    /// conversion. Connection settings still apply to the converted request.
    pub fn disable_request_presets(&mut self) {
        self.active_header_preset = None;
        self.site_presets.clear();
    }

    /// Returns only reusable public headers. Apply explicit request headers last.
    pub fn headers_for_host(&self, host: &str) -> BTreeMap<String, String> {
        let mut headers = BTreeMap::new();
        let site = self.site_for_host(host);
        for name in [
            self.active_header_preset.as_deref(),
            site.and_then(|preset| preset.header_preset.as_deref()),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(preset) = self.header_preset(name) {
                headers.extend(preset.headers.iter().filter_map(|(key, value)| {
                    let key = key.to_ascii_lowercase();
                    (PRESET_HEADERS.contains(&key.as_str()) && valid_value(value))
                        .then(|| (key, value.clone()))
                }));
            }
        }
        if let Some(agent) = site
            .and_then(|preset| preset.user_agent.as_deref())
            .filter(|v| valid_value(v))
        {
            headers.insert("user-agent".into(), agent.into());
        }
        headers
    }

    pub fn remember_proxy(&mut self, raw: &str) -> Result<(), NetworkRuleError> {
        self.recent_custom_proxy = Some(normalize_proxy_endpoint(raw)?);
        Ok(())
    }
}

fn validate_names<'a>(names: impl Iterator<Item = &'a str>) -> Result<(), NetworkRuleError> {
    let mut seen = HashSet::new();
    for name in names {
        if name.is_empty()
            || name.len() > 96
            || name.trim() != name
            || name.chars().any(char::is_control)
        {
            return Err(NetworkRuleError::InvalidName);
        }
        if !seen.insert(name.to_ascii_lowercase()) {
            return Err(NetworkRuleError::DuplicateName);
        }
    }
    Ok(())
}

fn valid_value(value: &str) -> bool {
    !value.trim().is_empty()
        && value.len() <= MAX_HEADER_VALUE_BYTES
        && value.bytes().all(|byte| (b' '..=b'~').contains(&byte))
}

pub fn validate_headers(headers: &BTreeMap<String, String>) -> Result<(), NetworkRuleError> {
    if headers.len() > PRESET_HEADERS.len() {
        return Err(NetworkRuleError::InvalidHeader);
    }
    let mut keys = HashSet::new();
    for (key, value) in headers {
        let key = key.to_ascii_lowercase();
        if !PRESET_HEADERS.contains(&key.as_str()) || !valid_value(value) {
            return Err(NetworkRuleError::InvalidHeader);
        }
        if !keys.insert(key) {
            return Err(NetworkRuleError::DuplicateHeader);
        }
    }
    Ok(())
}

fn normalize_host(host: &str) -> Option<String> {
    if let Some(ip) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return ip.parse::<Ipv6Addr>().ok().map(|ip| ip.to_string());
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Some(ip.to_string());
    }
    let host = host.strip_suffix('.').unwrap_or(host);
    let valid = !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        });
    valid.then(|| host.to_ascii_lowercase())
}

pub fn normalize_host_pattern(pattern: &str) -> Result<String, NetworkRuleError> {
    let (wildcard, host) = pattern
        .strip_prefix("*.")
        .map_or((false, pattern), |s| (true, s));
    let host = normalize_host(host).ok_or(NetworkRuleError::InvalidHost)?;
    if wildcard {
        if !host.contains('.') || host.parse::<IpAddr>().is_ok() {
            return Err(NetworkRuleError::InvalidHost);
        }
        Ok(format!("*.{host}"))
    } else {
        Ok(host)
    }
}

/// Canonicalizes a reusable endpoint without ever accepting user info or paths.
pub fn normalize_proxy_endpoint(raw: &str) -> Result<String, NetworkRuleError> {
    let error = NetworkRuleError::InvalidProxy;
    let raw = raw.trim();
    if raw.len() > 272 {
        return Err(error);
    }
    let (scheme, authority) = raw.split_once("://").ok_or(error)?;
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https") {
        return Err(error);
    }
    let authority = authority.strip_suffix('/').unwrap_or(authority);
    let (host, port) = if authority.starts_with('[') {
        let end = authority.find(']').ok_or(error)? + 1;
        let tail = &authority[end..];
        let port = if tail.is_empty() {
            None
        } else {
            Some(tail.strip_prefix(':').ok_or(error)?)
        };
        (&authority[..end], port)
    } else if let Some((host, port)) = authority.split_once(':') {
        if host.is_empty() {
            return Err(error);
        }
        (host, Some(port))
    } else {
        (authority, None)
    };
    let absolute_name = host.ends_with('.');
    let host = normalize_host(host).ok_or(error)?;
    let host = if host.contains(':') {
        format!("[{host}]")
    } else if absolute_name {
        format!("{host}.")
    } else {
        host
    };
    let mut endpoint = format!("{scheme}://{host}");
    if let Some(port) = port {
        let port = port
            .bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| port.parse::<u16>().ok())
            .flatten()
            .filter(|port| *port != 0)
            .ok_or(error)?;
        endpoint.push(':');
        endpoint.push_str(&port.to_string());
    }
    Ok(endpoint)
}

