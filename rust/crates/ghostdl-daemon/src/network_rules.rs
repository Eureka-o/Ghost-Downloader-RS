// SPDX-License-Identifier: GPL-3.0-only
//! Resolve network preferences before routing a user-initiated HTTP transfer.

use ghostdl_core::config::{ProxyConfig, ProxyMode};
use ghostdl_core::network_rules::{
    ConnectionSettings, NetworkRuleError, NetworkRules, normalize_proxy_endpoint,
};
#[cfg(test)]
use ghostdl_core::task::TaskError;
use reqwest::ClientBuilder;
use std::collections::BTreeMap;
use std::time::Duration;

/// The caller owns TLS, redirect and proxy mode policy. Apply this to the primary
/// and mirror-bypass builders before creating either pool.
pub fn configure_client(
    builder: ClientBuilder,
    connection: &ConnectionSettings,
) -> Result<ClientBuilder, NetworkRuleError> {
    connection.validate()?;
    let seconds = |value: u16| Duration::from_secs(u64::from(value));
    Ok(builder
        .connect_timeout(seconds(connection.connect_timeout_secs))
        .read_timeout(seconds(connection.read_timeout_secs))
        .pool_idle_timeout(seconds(connection.pool_idle_timeout_secs))
        .pool_max_idle_per_host(usize::from(connection.pool_max_idle_per_host)))
}

/// Validate new custom proxy selections before persisting them. Direct and
/// system modes ignore the inactive endpoint.
pub fn validate_proxy(proxy: &ProxyConfig) -> Result<(), NetworkRuleError> {
    if proxy.mode == ProxyMode::Custom {
        let endpoint = proxy
            .custom_url
            .as_deref()
            .ok_or(NetworkRuleError::InvalidProxy)?;
        let endpoint = normalize_proxy_endpoint(endpoint)?;
        let parsed = url::Url::parse(&endpoint).map_err(|_| NetworkRuleError::InvalidProxy)?;
        if parsed.host().is_none() {
            return Err(NetworkRuleError::InvalidProxy);
        }
        reqwest::Proxy::all(endpoint).map_err(|_| NetworkRuleError::InvalidProxy)?;
    }
    Ok(())
}

/// Resolve once against the original URL. Pass the result to the existing
/// per-hop header builder with the original credential origin. Keep it in
/// request state so redirects, routing probes and persisted tasks cannot pick
/// up a CDN's rules or make the selected preset permanent.
#[cfg(test)]
pub fn resolve_headers(
    rules: &NetworkRules,
    original_url: &str,
    explicit_headers: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, TaskError> {
    let url = crate::http::parse_http_url(original_url)?;
    Ok(resolve_header_overrides(rules, &url, explicit_headers)
        .map_or_else(|| explicit_headers.clone(), |overrides| overrides.0))
}

#[derive(Clone)]
pub(crate) struct HeaderOverrides(BTreeMap<String, String>);

impl std::fmt::Debug for HeaderOverrides {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeaderOverrides")
            .field("count", &self.0.len())
            .finish_non_exhaustive()
    }
}

impl HeaderOverrides {
    pub(crate) fn as_map(&self) -> &BTreeMap<String, String> {
        &self.0
    }
}

pub(crate) fn resolve_header_overrides(
    rules: &NetworkRules,
    original_url: &url::Url,
    explicit_headers: &BTreeMap<String, String>,
) -> Option<HeaderOverrides> {
    if rules.active_header_preset.is_none() && rules.site_presets.is_empty() {
        return None;
    }
    let mut headers = rules.headers_for_host(original_url.host_str()?);
    if headers.is_empty() {
        return None;
    }
    // Use the same case-folding as build_hop_headers so explicit input wins
    // even when the preset used another spelling of the field name.
    for (name, value) in explicit_headers {
        headers.insert(name.trim().to_ascii_lowercase(), value.clone());
    }
    Some(HeaderOverrides(headers))
}

