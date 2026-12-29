use ghostdl_core::config::{ProxyConfig, ProxyMode};
use ghostdl_core::filename::resolve_filename;
use ghostdl_core::network_rules::ConnectionSettings;
use ghostdl_core::task::{ProbeResult, ProviderKind, TaskError};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, Response, StatusCode};
use std::collections::BTreeMap;
use std::time::Duration;
use url::Url;

pub const DEFAULT_USER_AGENT: &str = concat!(
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Ghost Downloader RS/",
    env!("CARGO_PKG_VERSION"),
    " Safari/537.36"
);
pub const MAX_REDIRECT_HOPS: usize = 10;

#[derive(Clone)]
pub struct HttpClients {
    pub primary: Client,
    pub direct: Client,
    pub bypass_proxy_for_mirrors: bool,
}

impl HttpClients {
    fn custom_proxy(proxy: &ProxyConfig) -> Result<Option<reqwest::Proxy>, String> {
        if proxy.mode != ProxyMode::Custom {
            return Ok(None);
        }
        proxy.custom_url.as_deref().map(str::trim).filter(|s| !s.is_empty())
            .map(|url| reqwest::Proxy::all(url).map_err(|_| "无效的自定义代理地址".to_owned()))
            .transpose()
    }

    pub fn validate(proxy: &ProxyConfig) -> Result<(), String> {
        Self::custom_proxy(proxy).map(|_| ())
    }

    /// Reuse the matching pool from inspection through transfer. Never share a
    /// pool across routes or retain credentials from a per-task custom proxy.
    pub fn for_route(
        primary: &mut Option<Self>,
        alternate: &mut Option<(ProxyConfig, Self)>,
        default: &ProxyConfig,
        route: &ProxyConfig,
        connection: &ConnectionSettings,
    ) -> Result<Self, TaskError> {
        if default == route {
            return Self::acquire_with_connection(primary, route, connection);
        }
        if let Some((key, clients)) = alternate.as_ref()
            && key == route
        {
            return Ok(clients.clone());
        }
        let clients = Self::acquire_with_connection(&mut None, route, connection)?;
        if route.mode != ProxyMode::Custom && route.custom_url.is_none() {
            *alternate = Some((route.clone(), clients.clone()));
        }
        Ok(clients)
    }

    /// Invalidate the cache when either the proxy or the connection settings change.
    pub fn acquire_with_connection(
        cache: &mut Option<Self>,
        proxy: &ProxyConfig,
        connection: &ConnectionSettings,
    ) -> Result<Self, TaskError> {
        if let Some(c) = cache {
            return Ok(c.clone());
        }
        let clients = Self::build_with_connection(proxy, connection)
            .map_err(|e| TaskError::retryable("client_initialization", e, None))?;
        *cache = Some(clients.clone());
        Ok(clients)
    }

    pub fn build(proxy: &ProxyConfig) -> Result<Self, String> {
        Self::build_with_connection(proxy, &ConnectionSettings::default())
    }

    pub fn build_with_connection(
        proxy: &ProxyConfig,
        connection: &ConnectionSettings,
    ) -> Result<Self, String> {
        let custom = Self::custom_proxy(proxy)?;
        let use_proxy = proxy.mode == ProxyMode::System || custom.is_some();
        let builder = base_builder(connection)?;
        let builder = match custom {
            Some(p) => builder.proxy(p),
            None if use_proxy => builder,
            None => builder.no_proxy(),
        };
        let primary = builder.build().map_err(|e| format!("创建网络连接失败：{e}"))?;
        let direct = if use_proxy && proxy.bypass_proxy_for_mirrors {
            base_builder(connection)?.no_proxy().build().map_err(|e| format!("创建直连失败：{e}"))?
        } else {
            primary.clone()
        };
        Ok(Self {
            primary,
            direct,
            bypass_proxy_for_mirrors: proxy.bypass_proxy_for_mirrors,
        })
    }

    pub fn client_for_mirror(&self) -> &Client {
        if self.bypass_proxy_for_mirrors {
            &self.direct
        } else {
            &self.primary
        }
    }

    pub fn client_for_direct(&self) -> &Client {
        &self.primary
    }
}

fn base_builder(connection: &ConnectionSettings) -> Result<reqwest::ClientBuilder, String> {
    let builder = Client::builder()
        .tls_backend_native()
        .redirect(reqwest::redirect::Policy::none());
    crate::network_rules::configure_client(builder, connection).map_err(|error| error.to_string())
}

#[derive(Clone)]
pub enum CredentialPolicy {
    /// Keep user headers on same origin; strip auth/cookies on cross-origin redirects.
    // Bind the authority once, before probing. A range worker can start from
    // the resolved CDN URL and must never promote that URL to a credential origin.
    OriginalOriginOnly(url::Origin),
    /// Strip auth/cookies/sensitive headers on every hop (all third-party GitHub proxies).
    Anonymous,
    /// Attach HF Bearer token ONLY on official https://huggingface.co:443 or explicitly trusted mirror.
    TrustedHuggingFaceOrigins {
        trusted_mirror: Option<Url>,
        hf_token: Option<String>,
    },
    /// Presets are allowed only on the original authority. HF credentials
    /// retain the stricter official HTTPS destination check.
    HuggingFaceTransfer {
        original_origin: url::Origin,
        hf_token: Option<String>,
    },
}

impl std::fmt::Debug for CredentialPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::OriginalOriginOnly(_) => "OriginalOriginOnly",
            Self::Anonymous => "Anonymous",
            Self::TrustedHuggingFaceOrigins { .. } => "TrustedHuggingFaceOrigins",
            Self::HuggingFaceTransfer { .. } => "HuggingFaceTransfer",
        })
    }
}

pub fn allow_hf_auth(next: &Url, trusted_mirror: Option<&Url>) -> bool {
    if next.scheme() != "https" {
        return false;
    }
    let official = next.host_str().is_some_and(|h| h.eq_ignore_ascii_case("huggingface.co"))
        && next.port_or_known_default() == Some(443);
    official
        || trusted_mirror.is_some_and(|m| m.scheme() == "https" && m.origin() == next.origin())
}

pub fn build_hop_headers(
    user_headers: &BTreeMap<String, String>,
    initial_url: &Url,
    hop_url: &Url,
    policy: &CredentialPolicy,
    extra_headers: &[(&str, &str)],
) -> HeaderMap {
    let mut map = HeaderMap::new();
    let origin = match policy {
        CredentialPolicy::OriginalOriginOnly(origin)
        | CredentialPolicy::HuggingFaceTransfer { original_origin: origin, .. } => Some(origin),
        _ => None,
    };
    let allow_user_headers = !user_headers.is_empty() && origin.is_some_and(|origin| {
        let hop_origin = hop_url.origin();
        *origin == hop_origin && initial_url.origin() == hop_origin
    });
    let mut has_ua = false;

    for (k, v) in user_headers {
        let lower = k.trim().to_ascii_lowercase();
        if lower.is_empty()
            || matches!(
                lower.as_str(),
                "host" | "content-length" | "transfer-encoding" | "connection" | "range" | "if-range" | "accept-encoding"
            )
        {
            continue;
        }
        // Treat every user-supplied header as potentially private. Do not
        // forward arbitrary site-specific credentials to a redirect or mirror.
        if !allow_user_headers || lower == "proxy-authorization" {
            continue;
        }
        if lower == "user-agent" {
            has_ua = true;
        }
        if let (Ok(name), Ok(mut val)) = (HeaderName::from_bytes(lower.as_bytes()), HeaderValue::from_str(v)) {
            val.set_sensitive(true);
            map.insert(name, val);
        }
    }

    if !has_ua {
        map.insert(
            reqwest::header::USER_AGENT,
            HeaderValue::from_static(DEFAULT_USER_AGENT),
        );
    }

    let (trusted_mirror, hf_token) = match policy {
        CredentialPolicy::TrustedHuggingFaceOrigins { trusted_mirror, hf_token } =>
            (trusted_mirror.as_ref(), hf_token.as_deref()),
        CredentialPolicy::HuggingFaceTransfer { hf_token, .. } => (None, hf_token.as_deref()),
        _ => (None, None),
    };
    if let Some(tok) = hf_token.filter(|s| !s.trim().is_empty())
        && allow_hf_auth(hop_url, trusted_mirror)
    {
        if let Ok(mut value) = HeaderValue::from_str(&format!("Bearer {tok}")) {
            value.set_sensitive(true);
            map.insert(reqwest::header::AUTHORIZATION, value);
        }
    }

    for (k, v) in extra_headers {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            map.insert(name, val);
        }
    }

    map
}

pub async fn send_with_redirects(
    client: &Client,
    initial_url_str: &str,
    user_headers: &BTreeMap<String, String>,
    policy: &CredentialPolicy,
    extra_headers: &[(&str, &str)],
    timeout: Option<Duration>,
) -> Result<(Response, Url), TaskError> {
    follow_redirects(client, initial_url_str, user_headers, policy, extra_headers, timeout, None).await
}

async fn follow_redirects(
    client: &Client,
    initial_url_str: &str,
    user_headers: &BTreeMap<String, String>,
    policy: &CredentialPolicy,
    extra_headers: &[(&str, &str)],
    timeout: Option<Duration>,
    header_timeout: Option<Duration>,
) -> Result<(Response, Url), TaskError> {
    let initial_url = parse_http_url(initial_url_str)?;
    let mut current_url = initial_url.clone();

    for hop in 0..=MAX_REDIRECT_HOPS {
        let headers = build_hop_headers(user_headers, &initial_url, &current_url, policy, extra_headers);
        let mut req = client.get(current_url.clone()).headers(headers);
        if let Some(t) = timeout {
            req = req.timeout(t);
        }
        let resp = if let Some(limit) = header_timeout {
            tokio::time::timeout(limit, req.send()).await
                .map_err(|_| TaskError::retryable("timeout", "等待下载响应超时", None))?
        } else {
            req.send().await
        }.map_err(classify_reqwest_error)?;
        let status = resp.status();

        if matches!(
            status,
            StatusCode::MOVED_PERMANENTLY
                | StatusCode::FOUND
                | StatusCode::SEE_OTHER
                | StatusCode::TEMPORARY_REDIRECT
                | StatusCode::PERMANENT_REDIRECT
        ) {
            if hop == MAX_REDIRECT_HOPS {
                return Err(TaskError::permanent(
                    "too_many_redirects",
                    "重定向次数过多",
                    Some(status.as_u16()),
                ));
            }
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| {
                    TaskError::permanent(
                        "invalid_redirect",
                        "服务器返回重定向但缺少 Location 头",
                        Some(status.as_u16()),
                    )
                })?;
            let next_url = current_url.join(loc).map_err(|e| {
                TaskError::permanent(
                    "invalid_redirect",
                    format!("无效的重定向目标: {e}"),
                    Some(status.as_u16()),
                )
            })?;
            validate_http_scheme(&next_url)?;

            // Reject HTTPS -> HTTP downgrade when HF auth policy is active.
            if matches!(policy, CredentialPolicy::TrustedHuggingFaceOrigins { .. } | CredentialPolicy::HuggingFaceTransfer { .. })
                && current_url.scheme() == "https"
                && next_url.scheme() != "https"
            {
                return Err(TaskError::permanent(
                    "https_downgrade",
                    "拒绝从 HTTPS 降级重定向到 HTTP",
                    Some(status.as_u16()),
                ));
            }
            current_url = next_url;
            continue;
        }

        return Ok((resp, current_url));
    }

    Err(TaskError::permanent(
        "too_many_redirects",
        "重定向次数过多",
        None,
    ))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContentRange {
    Satisfied {
        first: u64,
        last: u64,
        total: Option<u64>,
    },
    Unsatisfied {
        total: u64,
    },
}

/// Parses RFC 9110 `Content-Range` header values:
/// - `bytes 1-1/1024`
/// - `bytes 0-100/*`
/// - `bytes */1024`
pub fn parse_content_range(raw: &str) -> Option<ContentRange> {
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix("bytes ")
        .or_else(|| {
            if trimmed.len() > 6 && trimmed[..6].eq_ignore_ascii_case("bytes ") {
                Some(&trimmed[6..])
            } else {
                None
            }
        })?
        .trim();

    let (range_part, total_part) = rest.split_once('/')?;
    let range_part = range_part.trim();
    let total_part = total_part.trim();

    if range_part == "*" {
        let total = total_part.parse::<u64>().ok()?;
        return Some(ContentRange::Unsatisfied { total });
    }

    let (first_s, last_s) = range_part.split_once('-')?;
    let first = first_s.trim().parse::<u64>().ok()?;
    let last = last_s.trim().parse::<u64>().ok()?;
    if first > last {
        return None;
    }
    let total = if total_part == "*" {
        None
    } else {
        let t = total_part.parse::<u64>().ok()?;
        if last >= t {
            return None;
        }
        Some(t)
    };
    Some(ContentRange::Satisfied { first, last, total })
}

pub fn parse_strong_etag(headers: &HeaderMap) -> Option<String> {
    let val = headers.get(reqwest::header::ETAG)?.to_str().ok()?.trim();
    if val.is_empty() || val.starts_with("W/") || val.starts_with("w/") {
        return None;
    }
    Some(val.to_string())
}

pub fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub fn is_identity_encoding(headers: &HeaderMap) -> bool {
    match header_str(headers, "content-encoding") {
        None => true,
        Some(enc) => enc.eq_ignore_ascii_case("identity"),
    }
}

pub fn parse_content_length(headers: &HeaderMap) -> Option<u64> {
    header_str(headers, "content-length")?.parse::<u64>().ok()
}

pub fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let raw = header_str(headers, "retry-after")?;
    raw.parse::<u64>()
        .ok()
        .map(|s| Duration::from_secs(s.clamp(1, 60)))
}

/// Keep the already-open body local to the transfer. IPC exposes only info.
pub struct HttpProbe {
    pub info: ProbeResult,
    pub full_response: Option<Response>,
}

impl From<ProbeResult> for HttpProbe {
    fn from(info: ProbeResult) -> Self {
        Self { info, full_response: None }
    }
}

async fn probe_range(
    client: &Client,
    url: &str,
    headers: &BTreeMap<String, String>,
    policy: &CredentialPolicy,
    range: &str,
) -> Result<(Response, Url), TaskError> {
    // Limit time to headers on each hop. A server ignoring Range can
    // return a large body which must use the normal per-read timeout.
    follow_redirects(
        client, url, headers, policy, &[("range", range), ("accept-encoding", "identity")],
        None, Some(Duration::from_secs(15)),
    ).await
}

#[allow(clippy::too_many_arguments)]
pub async fn probe_http_resource(
    client: &Client,
    request_url: &str,
    original_url: &str,
    user_headers: &BTreeMap<String, String>,
    policy: &CredentialPolicy,
    explicit_filename: Option<&str>,
    fallback_id: &str,
    provider: ProviderKind,
    active_route: &str,
) -> Result<HttpProbe, TaskError> {
    let (mut resp, mut final_url) =
        probe_range(client, request_url, user_headers, policy, "bytes=1-1").await?;

    let mut requested_pos: u64 = 1;

    if resp.status() == StatusCode::RANGE_NOT_SATISFIABLE {
        let cr = header_str(resp.headers(), "content-range").and_then(parse_content_range);
        match cr {
            Some(ContentRange::Unsatisfied { total: 0 }) => {
                let filename = resolve_filename(
                    explicit_filename,
                    header_str(resp.headers(), "content-disposition"),
                    header_str(resp.headers(), "content-location"),
                    final_url.as_str(),
                    original_url,
                    fallback_id,
                );
                return Ok(ProbeResult {
                    original_url: original_url.to_string(),
                    final_url: final_url.to_string(),
                    filename,
                    file_size: Some(0),
                    supports_range: false,
                    provider,
                    active_route: active_route.to_string(),
                    strong_etag: parse_strong_etag(resp.headers()),
                    last_modified: header_str(resp.headers(), "last-modified").map(str::to_string),
                    content_type: header_str(resp.headers(), "content-type").map(str::to_string),
                    pinned_revision: None,
                    expected_sha256: None,
                }.into());
            }
            _ => {
                // Retry with bytes=0-0 (e.g. 1-byte file or strict range server).
                let (r2, u2) =
                    probe_range(client, request_url, user_headers, policy, "bytes=0-0").await?;
                resp = r2;
                final_url = u2;
                requested_pos = 0;

                if resp.status() == StatusCode::RANGE_NOT_SATISFIABLE {
                    if matches!(
                        header_str(resp.headers(), "content-range").and_then(parse_content_range),
                        Some(ContentRange::Unsatisfied { total: 0 })
                    ) {
                        let filename = resolve_filename(
                            explicit_filename,
                            header_str(resp.headers(), "content-disposition"),
                            header_str(resp.headers(), "content-location"),
                            final_url.as_str(),
                            original_url,
                            fallback_id,
                        );
                        return Ok(ProbeResult {
                            original_url: original_url.to_string(),
                            final_url: final_url.to_string(),
                            filename,
                            file_size: Some(0),
                            supports_range: false,
                            provider,
                            active_route: active_route.to_string(),
                            strong_etag: parse_strong_etag(resp.headers()),
                            last_modified: header_str(resp.headers(), "last-modified")
                                .map(str::to_string),
                            content_type: header_str(resp.headers(), "content-type")
                                .map(str::to_string),
                            pinned_revision: None,
                            expected_sha256: None,
                        }.into());
                    }
                }
            }
        }
    }

    let status = resp.status();
    if !status.is_success() {
        return Err(classify_http_status(status, resp.headers()));
    }

    let headers = resp.headers();
    let (file_size, supports_range) = if status == StatusCode::PARTIAL_CONTENT {
        match header_str(headers, "content-range").and_then(parse_content_range) {
            Some(ContentRange::Satisfied {
                first,
                last,
                total: Some(total),
            }) if first == requested_pos
                && last == requested_pos
                && is_identity_encoding(headers) =>
            {
                (Some(total), true)
            }
            Some(ContentRange::Satisfied {
                first,
                last,
                total: Some(total),
            }) if first <= requested_pos
                && last >= requested_pos
                && is_identity_encoding(headers) =>
            {
                (Some(total), true)
            }
            _ => (None, false),
        }
    } else {
        // 200 OK (ignored Range header) -> sequential download.
        let size = if is_identity_encoding(headers) {
            parse_content_length(headers)
        } else {
            None
        };
        (size, false)
    };

    let filename = resolve_filename(
        explicit_filename,
        header_str(headers, "content-disposition"),
        header_str(headers, "content-location"),
        final_url.as_str(),
        original_url,
        fallback_id,
    );

    let info = ProbeResult {
        original_url: original_url.to_string(),
        final_url: final_url.to_string(),
        filename,
        file_size,
        supports_range,
        provider,
        active_route: active_route.to_string(),
        strong_etag: parse_strong_etag(headers),
        last_modified: header_str(headers, "last-modified").map(str::to_string),
        content_type: header_str(headers, "content-type").map(str::to_string),
        pinned_revision: None,
        expected_sha256: None,
    };
    let full = status == StatusCode::OK && is_identity_encoding(headers)
        && !headers.contains_key("content-range");
    Ok(HttpProbe { info, full_response: full.then_some(resp) })
}

pub fn parse_http_url(raw: &str) -> Result<Url, TaskError> {
    let url = Url::parse(raw.trim())
        .map_err(|e| TaskError::permanent("invalid_url", format!("无效的下载链接: {e}"), None))?;
    validate_http_scheme(&url)?;
    Ok(url)
}

pub fn validate_http_scheme(url: &Url) -> Result<(), TaskError> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err(TaskError::permanent("url_credentials", "请勿将登录凭据放在下载链接中", None));
    }
    if !matches!(url.scheme(), "http" | "https") {
        return Err(TaskError::permanent(
            "unsupported_scheme",
            format!("仅支持 HTTP/HTTPS 链接，不支持 {}://", url.scheme()),
            None,
        ));
    }
    Ok(())
}

pub fn classify_http_status(status: StatusCode, headers: &HeaderMap) -> TaskError {
    let code_num = status.as_u16();
    if header_str(headers, "cf-mitigated").is_some() {
        return TaskError::permanent(
            "cloudflare_challenge",
            "目标站点触发了 Cloudflare 人机验证，请先在浏览器中完成验证后再重试",
            Some(code_num),
        );
    }
    match code_num {
        400 | 401 | 403 | 404 | 405 | 410 | 451 => TaskError::permanent(
            format!("http_{code_num}"),
            match code_num {
                401 => "服务器要求身份验证 (HTTP 401)".to_string(),
                403 => "服务器拒绝访问 (HTTP 403)".to_string(),
                404 => "目标文件不存在 (HTTP 404)".to_string(),
                410 => "目标资源已失效 (HTTP 410)".to_string(),
                451 => "目标资源因法律原因不可用 (HTTP 451)".to_string(),
                _ => format!("HTTP 请求错误 ({code_num})"),
            },
            Some(code_num),
        ),
        408 | 429 | 500 | 502 | 503 | 504 => TaskError::retryable(
            format!("http_{code_num}"),
            format!("服务器暂时不可用 (HTTP {code_num})"),
            Some(code_num),
        ),
        _ if status.is_server_error() => TaskError::retryable(
            format!("http_{code_num}"),
            format!("服务器内部错误 (HTTP {code_num})"),
            Some(code_num),
        ),
        _ => TaskError::permanent(
            format!("http_{code_num}"),
            format!("HTTP 请求失败 ({code_num})"),
            Some(code_num),
        ),
    }
}

pub fn classify_reqwest_error(err: reqwest::Error) -> TaskError {
    let err = err.without_url();
    if err.is_timeout() {
        TaskError::retryable("timeout", format!("网络请求超时: {err}"), None)
    } else if err.is_connect() || err.is_body() || err.is_request() {
        let msg = err.to_string();
        if msg.to_ascii_lowercase().contains("certificate")
            || msg.to_ascii_lowercase().contains("tls")
            || msg.to_ascii_lowercase().contains("ssl")
        {
            TaskError::permanent("tls_error", format!("TLS 证书校验失败: {err}"), None)
        } else {
            TaskError::retryable("network_error", format!("网络连接失败: {err}"), None)
        }
    } else {
        TaskError::retryable("http_error", format!("网络错误: {err}"), err.status().map(|s| s.as_u16()))
    }
}
