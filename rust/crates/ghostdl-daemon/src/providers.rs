use crate::http::{
    CredentialPolicy, HttpClients, HttpProbe, header_str, parse_http_url, probe_http_resource,
    send_with_redirects,
};
use crate::network_rules::{HeaderOverrides, resolve_header_overrides};
use futures_util::stream::{FuturesUnordered, StreamExt};
use ghostdl_core::config::{
    AppConfig, DEFAULT_HF_MIRROR, GITHUB_AUTO, GITHUB_CUSTOM, GITHUB_SITES, GithubConfig,
    HuggingFaceConfig,
};
use ghostdl_core::task::{MirrorProbeResult, ProviderKind, TaskError};
use regex_lite::Regex;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use url::Url;

const GITHUB_BENCHMARK_URL: &str =
    "https://raw.githubusercontent.com/octocat/Hello-World/master/README";
const HF_BENCHMARK_PATH: &str = "/api/models/hf-internal-testing/tiny-random-gpt2";

#[derive(Clone, Debug)]
pub struct DownloadCandidate {
    pub url: String,
    pub route_label: String,
    pub is_mirror: bool,
    pub policy: CredentialPolicy,
}

#[derive(Clone, Debug)]
pub struct PlannedDownload {
    pub provider: ProviderKind,
    pub candidates: Vec<DownloadCandidate>,
    pub pinned_revision: Option<String>,
    pub expected_sha256: Option<String>,
    pub hint_size: Option<u64>,
    configured_headers: Option<HeaderOverrides>,
}

impl PlannedDownload {
    pub(crate) fn configured_headers(&self) -> Option<&BTreeMap<String, String>> {
        self.configured_headers.as_ref().map(HeaderOverrides::as_map)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HfKind {
    Models,
    Datasets,
    Spaces,
}

impl HfKind {
    pub fn api_segment(self) -> &'static str {
        match self {
            Self::Models => "models",
            Self::Datasets => "datasets",
            Self::Spaces => "spaces",
        }
    }

    pub fn resolve_prefix(self) -> &'static str {
        match self {
            Self::Models => "",
            Self::Datasets => "datasets/",
            Self::Spaces => "spaces/",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HfOperation {
    Resolve,
    Blob,
    Tree,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HfTarget {
    pub kind: HfKind,
    pub repo_id: String,
    pub revision: String,
    pub operation: HfOperation,
    pub path: String,
}

#[derive(Deserialize)]
struct HfRepoInfo {
    sha: String,
    #[serde(default)]
    siblings: Vec<HfSibling>,
}

#[derive(Deserialize)]
struct HfSibling {
    rfilename: String,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    lfs: Option<HfLfs>,
}

#[derive(Deserialize)]
struct HfLfs {
    #[serde(default)]
    sha256: Option<String>,
    #[serde(default)]
    size: Option<u64>,
}

pub fn detect_provider(url_str: &str, hf_cfg: &HuggingFaceConfig) -> ProviderKind {
    if url_str.trim().get(..7).is_some_and(|s|s.eq_ignore_ascii_case("ed2k://")){return ProviderKind::Ed2k;}
    let Ok(url) = Url::parse(url_str.trim()) else {
        return ProviderKind::Direct;
    };
    if matches!(url.scheme(),"ftp"|"ftps"){return ProviderKind::Ftp;}
    if url.scheme()=="ed2k"{return ProviderKind::Ed2k;}
    if url.scheme()=="magnet"{return ProviderKind::Torrent;}
    if canonicalize_github_url(&url).is_some() {
        return ProviderKind::Github;
    }
    if parse_hf_target(&url, hf_cfg).is_some() {
        return ProviderKind::HuggingFace;
    }
    ProviderKind::Direct
}

/// Recognizes official GitHub download URLs and converts `/blob/` to `/raw/`.
/// Rejects lookalike hosts (e.g. `github.com.evil.org`).
pub fn canonicalize_github_url(url: &Url) -> Option<String> {
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    match host.as_str() {
        "raw.githubusercontent.com"
        | "gist.githubusercontent.com"
        | "objects.githubusercontent.com" => {
            if url.path().len() > 1 {
                Some(url.to_string())
            } else {
                None
            }
        }
        "github.com" => {
            let segs: Vec<&str> = url.path_segments()?.collect();
            if segs.len() < 4 || segs[0].is_empty() || segs[1].is_empty() {
                return None;
            }
            let valid = matches!(
                (segs.get(2).copied(), segs.get(3).copied(), segs.get(4).copied()),
                (Some("releases"), Some("download"), Some(_))
                    | (Some("releases"), Some("latest"), Some("download"))
                    | (Some("archive"), Some(_), _)
                    | (Some("raw"), Some(_), _)
                    | (Some("blob"), Some(_), _)
            );
            if !valid {
                return None;
            }
            if segs[2] == "blob" {
                let mut rewritten = url.clone();
                let mut new_segs = segs;
                new_segs[2] = "raw";
                rewritten.set_path(&format!("/{}", new_segs.join("/")));
                Some(rewritten.to_string())
            } else {
                Some(url.to_string())
            }
        }
        _ => None,
    }
}

fn needs_origin(url: &Url, headers: &BTreeMap<String, String>) -> bool {
    // Query names are not standardized. Recognize only harmless download
    // switches instead of trying to enumerate token and signature names.
    !headers.is_empty() || url.fragment().is_some() || url.query().is_some_and(|query|
        !matches!(query, "" | "download=true" | "download=1" | "raw=true" | "raw=1"))
}

pub fn github_proxy_url(site: &str, target_url: &str) -> String {
    let trimmed = site.trim();
    if trimmed.contains("{url}") {
        trimmed.replace("{url}", target_url)
    } else {
        format!("{}/{}", trimmed.trim_end_matches('/'), target_url)
    }
}

pub fn parse_hf_target(url: &Url, hf_cfg: &HuggingFaceConfig) -> Option<HfTarget> {
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    let mirror_host = Url::parse(&hf_cfg.mirror)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()));
    let custom_host = hf_cfg
        .custom_mirror
        .as_deref()
        .and_then(|s| Url::parse(s).ok())
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()));

    let host_ok = host == "huggingface.co"
        || host == "hf-mirror.com"
        || mirror_host.as_deref() == Some(host.as_str())
        || custom_host.as_deref() == Some(host.as_str());
    if !host_ok {
        return None;
    }

    static HF_RE: OnceLock<Regex> = OnceLock::new();
    let re = HF_RE.get_or_init(|| {
        Regex::new(
            r"^/(?:(?P<kind>models|datasets|spaces)/)?(?P<repo>[^/]+(?:/[^/]+)?)/(?P<op>resolve|blob|tree)/(?P<rev>[^/]+)(?:/(?P<path>.*))?$",
        )
        .expect("valid hf regex")
    });

    let caps = re.captures(url.path())?;
    let kind = match caps.name("kind").map(|m| m.as_str()) {
        Some("datasets") => HfKind::Datasets,
        Some("spaces") => HfKind::Spaces,
        _ => HfKind::Models,
    };
    let repo_id = caps.name("repo")?.as_str().to_string();
    let op = match caps.name("op")?.as_str() {
        "resolve" => HfOperation::Resolve,
        "blob" => HfOperation::Blob,
        "tree" => HfOperation::Tree,
        _ => return None,
    };
    let revision = caps.name("rev")?.as_str().to_string();
    let path = caps
        .name("path")
        .map(|m| m.as_str().trim_start_matches('/').to_string())
        .unwrap_or_default();

    // Validate components against traversal.
    for part in repo_id
        .split('/')
        .chain(std::iter::once(revision.as_str()))
        .chain(path.split('/').filter(|s| !s.is_empty()))
    {
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
    }

    Some(HfTarget {
        kind,
        repo_id,
        revision,
        operation: op,
        path,
    })
}

pub fn active_hf_mirror(hf_cfg: &HuggingFaceConfig) -> String {
    let raw = hf_cfg
        .custom_mirror
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            let m = hf_cfg.mirror.trim();
            if m.is_empty() {
                DEFAULT_HF_MIRROR
            } else {
                m
            }
        });
    raw.trim_end_matches('/').to_string()
}

pub async fn plan_download(
    clients: &HttpClients,
    raw_url: &str,
    user_headers: &BTreeMap<String, String>,
    config: &AppConfig,
    hf_token: Option<&str>,
    pinned_revision: Option<&str>,
) -> Result<PlannedDownload, TaskError> {
    let parsed = parse_http_url(raw_url)?;
    let configured_headers = resolve_header_overrides(&config.network, &parsed, user_headers);
    let effective_headers = configured_headers.as_ref().map_or(user_headers, HeaderOverrides::as_map);

    if let Some(canonical_gh) = canonicalize_github_url(&parsed) {
        let mut plan = plan_github(&parsed, &canonical_gh, effective_headers, &config.github);
        plan.configured_headers = configured_headers;
        return Ok(plan);
    }

    if !needs_origin(&parsed, user_headers)
        && let Some(hf_target) = parse_hf_target(&parsed, &config.huggingface) {
        // Public presets must not bypass revision pinning or protected-file
        // authentication. Send them only to the original official endpoint.
        let force_official = configured_headers.is_some() && crate::http::allow_hf_auth(&parsed, None);
        let mut plan = plan_huggingface(
            clients,
            &hf_target,
            &config.huggingface,
            hf_token,
            pinned_revision,
            force_official,
        )
        .await?;
        if force_official {
            if let Some(official) = plan.candidates.iter_mut().find(|candidate| !candidate.is_mirror) {
                official.policy = CredentialPolicy::HuggingFaceTransfer {
                    original_origin: parsed.origin(),
                    hf_token: hf_token.map(str::to_owned),
                };
            }
            plan.configured_headers = configured_headers;
        }
        return Ok(plan);
    }

    Ok(PlannedDownload {
        provider: ProviderKind::Direct,
        candidates: vec![DownloadCandidate {
            url: parsed.to_string(),
            route_label: "直连".to_string(),
            is_mirror: false,
            policy: CredentialPolicy::OriginalOriginOnly(parsed.origin()),
        }],
        pinned_revision: None,
        expected_sha256: None,
        hint_size: None,
        configured_headers,
    })
}

fn plan_github(
    original_url: &Url,
    canonical_url: &str,
    user_headers: &BTreeMap<String, String>,
    gh_cfg: &GithubConfig,
) -> PlannedDownload {
    let direct = DownloadCandidate {
        url: canonical_url.to_string(),
        route_label: "GitHub 直连".to_string(),
        is_mirror: false,
        policy: CredentialPolicy::OriginalOriginOnly(original_url.origin()),
    };

    if !gh_cfg.enabled || needs_origin(original_url, user_headers) {
        return PlannedDownload {
            provider: ProviderKind::Github,
            candidates: vec![direct],
            pinned_revision: None,
            expected_sha256: None,
            hint_size: None,
            configured_headers: None,
        };
    }

    let mut candidates = Vec::new();
    match gh_cfg.selected_site.as_str() {
        GITHUB_AUTO => {
            // Resolve the preferred route without any I/O. A user-initiated
            // benchmark is the only operation that probes the whole list.
            let site=GITHUB_SITES[0];
            candidates.push(DownloadCandidate {
                url:github_proxy_url(site,canonical_url),
                route_label:format!("GitHub 加速 ({})",short_host(site)),
                is_mirror:true,
                policy:CredentialPolicy::Anonymous,
            });
        }
        GITHUB_CUSTOM => {
            if let Some(custom) = gh_cfg
                .custom_site
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                candidates.push(DownloadCandidate {
                    url: github_proxy_url(custom, canonical_url),
                    route_label: format!("GitHub 自定义加速 ({})", short_host(custom)),
                    is_mirror: true,
                    policy: CredentialPolicy::Anonymous,
                });
            }
        }
        selected => {
            candidates.push(DownloadCandidate {
                url: github_proxy_url(selected, canonical_url),
                route_label: format!("GitHub 加速 ({})", short_host(selected)),
                is_mirror: true,
                policy: CredentialPolicy::Anonymous,
            });
        }
    }

    candidates.push(direct);

    PlannedDownload {
        provider: ProviderKind::Github,
        candidates,
        pinned_revision: None,
        expected_sha256: None,
        hint_size: None,
        configured_headers: None,
    }
}

async fn plan_huggingface(
    clients: &HttpClients,
    target: &HfTarget,
    hf_cfg: &HuggingFaceConfig,
    hf_token: Option<&str>,
    existing_pinned_revision: Option<&str>,
    force_official: bool,
) -> Result<PlannedDownload, TaskError> {
    if target.operation == HfOperation::Tree || target.path.is_empty() {
        return Err(TaskError::permanent(
            "hf_tree_unsupported",
            "请在新建下载中选择「文件列表」，展开并勾选仓库文件",
            None,
        ));
    }

    let mirror_base = active_hf_mirror(hf_cfg);
    // Tokens are never sent to a third-party mirror, even for imported legacy settings.
    let policy = CredentialPolicy::TrustedHuggingFaceOrigins {
        trusted_mirror: None,
        hf_token: hf_token.map(str::to_string),
    };

    let mut pinned = existing_pinned_revision.map(str::to_string);
    let mut expected_sha256: Option<String> = None;
    let mut hint_size: Option<u64> = None;
    let use_mirror = hf_cfg.enabled && hf_token.is_none() && !force_official;

    if pinned.is_none() {
        let api_rel = format!(
            "/api/{}/{}/revision/{}?blobs=true",
            target.kind.api_segment(),
            target.repo_id,
            target.revision
        );
        let mut bases: Vec<(&str, bool)> = Vec::new();
        if use_mirror {
            bases.push((mirror_base.as_str(), true));
        }
        bases.push(("https://huggingface.co", false));

        let empty_headers = BTreeMap::new();
        let mut last_auth_err: Option<TaskError> = None;

        for (base, is_mirror) in bases {
            let api_url = format!("{base}{api_rel}");
            let client = if is_mirror {
                clients.client_for_mirror()
            } else {
                clients.client_for_direct()
            };
            match send_with_redirects(
                client,
                &api_url,
                &empty_headers,
                &policy,
                &[("accept", "application/json")],
                Some(Duration::from_secs(if is_mirror {4} else {10})),
            )
            .await
            {
                Ok((resp, _)) => {
                    let status = resp.status();
                    if status.is_success() {
                        if let Ok(bytes) = resp.bytes().await {
                            if let Ok(info) = serde_json::from_slice::<HfRepoInfo>(&bytes) {
                                if !info.sha.trim().is_empty() {
                                    pinned = Some(info.sha);
                                }
                                if let Some(sib) =
                                    info.siblings.iter().find(|s| s.rfilename == target.path)
                                {
                                    expected_sha256 =
                                        sib.lfs.as_ref().and_then(|l| l.sha256.clone());
                                    hint_size = sib
                                        .lfs
                                        .as_ref()
                                        .and_then(|l| l.size)
                                        .or(sib.size);
                                }
                                last_auth_err = None;
                                break;
                            }
                        }
                    } else if matches!(status.as_u16(), 401 | 403) {
                        let err = TaskError::permanent(
                            "hf_auth_required",
                            "该 HuggingFace 仓库为受限或私有仓库，请在设置中配置有效的 HF Access Token 并确认已申请访问权限",
                            Some(status.as_u16()),
                        );
                        // If official origin (or mirror when token was allowed) rejected with 401/403, stop immediately.
                        if !is_mirror || hf_cfg.allow_token_on_mirror {
                            return Err(err);
                        }
                        last_auth_err = Some(err);
                    }
                }
                Err(_) => continue,
            }
        }

        if let Some(err) = last_auth_err {
            return Err(err);
        }
    }

    let rev = pinned.as_deref().unwrap_or(&target.revision);
    let resolve_rel = format!(
        "/{}{}/resolve/{}/{}",
        target.kind.resolve_prefix(),
        target.repo_id,
        rev,
        target.path
    );

    let mut candidates = Vec::new();
    if use_mirror {
        candidates.push(DownloadCandidate {
            url: format!("{mirror_base}{resolve_rel}"),
            route_label: format!("HF 镜像 ({})", short_host(&mirror_base)),
            is_mirror: true,
            policy: policy.clone(),
        });
    }
    candidates.push(DownloadCandidate {
        url: format!("https://huggingface.co{resolve_rel}"),
        route_label: "HuggingFace 官方".to_string(),
        is_mirror: false,
        policy,
    });

    Ok(PlannedDownload {
        provider: ProviderKind::HuggingFace,
        candidates,
        pinned_revision: pinned,
        expected_sha256,
        hint_size,
        configured_headers: None,
    })
}

pub async fn probe_route(
    candidate:&DownloadCandidate,
    probe:impl std::future::Future<Output=Result<HttpProbe,TaskError>>
) -> Result<HttpProbe,TaskError> {
    if !candidate.is_mirror {return probe.await;}
    let result=tokio::time::timeout(Duration::from_secs(4),probe).await
        .map_err(|_|TaskError::retryable("mirror_timeout","首选镜像响应过慢",None))??;
    let url=candidate.url.split(['?','#']).next().unwrap_or("").to_ascii_lowercase();
    if result.info.content_type.as_deref().is_some_and(|v|v.to_ascii_lowercase().starts_with("text/html"))
        && !url.ends_with(".html") && !url.ends_with(".htm") {
        return Err(TaskError::retryable("mirror_html","镜像响应为网页，已改用原站",None));
    }
    Ok(result)
}

pub async fn probe_planned_url(
    clients: &HttpClients,
    raw_url: &str,
    user_headers: &BTreeMap<String, String>,
    config: &AppConfig,
    hf_token: Option<&str>,
    explicit_filename: Option<&str>,
    fallback_id: &str,
) -> Result<(PlannedDownload, usize, HttpProbe), TaskError> {
    let plan = plan_download(clients, raw_url, user_headers, config, hf_token, None).await?;
    let effective_headers = plan.configured_headers().unwrap_or(user_headers);
    let mut last_err = None;

    for (idx, cand) in plan.candidates.iter().enumerate() {
        let client = if cand.is_mirror {
            clients.client_for_mirror()
        } else {
            clients.client_for_direct()
        };
        match probe_route(cand, probe_http_resource(
            client,
            &cand.url,
            raw_url,
            effective_headers,
            &cand.policy,
            explicit_filename,
            fallback_id,
            plan.provider,
            &cand.route_label,
        ))
        .await
        {
            Ok(mut probe) => {
                probe.info.pinned_revision = plan.pinned_revision.clone();
                probe.info.expected_sha256 = plan.expected_sha256.clone();
                if probe.info.file_size.is_none() {
                    probe.info.file_size = plan.hint_size;
                }
                return Ok((plan, idx, probe));
            }
            Err(err) => {
                // Authoritative HF 401/403 from official origin -> clear message & stop.
                if plan.provider == ProviderKind::HuggingFace
                    && !cand.is_mirror
                    && matches!(err.http_status, Some(401 | 403))
                {
                    return Err(TaskError::permanent(
                        "hf_auth_required",
                        "该 HuggingFace 仓库为受限或私有仓库，请在设置中配置有效的 HF Access Token 并确认已申请访问权限",
                        err.http_status,
                    ));
                }
                // For direct non-mirror permanent errors, stop immediately.
                if !cand.is_mirror && !err.retryable {
                    return Err(err);
                }
                last_err = Some(err);
            }
        }
    }

    Err(last_err.unwrap_or_else(|| TaskError::retryable("probe_failed", "所有下载线路探测均失败", None)))
}

pub async fn probe_github_mirrors(clients: &HttpClients) -> Vec<MirrorProbeResult> {
    let client = clients.client_for_mirror().clone();
    let empty_headers = BTreeMap::new();
    let mut futs = FuturesUnordered::new();

    for &site in &GITHUB_SITES {
        let client_c = client.clone();
        let headers_c = empty_headers.clone();
        let probe_url = github_proxy_url(site, GITHUB_BENCHMARK_URL);
        futs.push(async move {
            let started = Instant::now();
            let res = send_with_redirects(
                &client_c,
                &probe_url,
                &headers_c,
                &CredentialPolicy::Anonymous,
                &[("range", "bytes=0-0"), ("accept-encoding", "identity")],
                Some(Duration::from_secs(4)),
            )
            .await;
            let elapsed = started.elapsed().as_millis() as u64;
            match res {
                Ok((resp, _)) => {
                    let status = resp.status();
                    let ct = header_str(resp.headers(), "content-type")
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    let ok = status.is_success() && !ct.contains("text/html");
                    MirrorProbeResult {
                        site: site.to_string(),
                        ok,
                        latency_ms: ok.then_some(elapsed),
                        status_code: Some(status.as_u16()),
                        error: (!ok).then(|| {
                            if ct.contains("text/html") {
                                "返回异常 HTML 页面".to_string()
                            } else {
                                format!("HTTP {}", status.as_u16())
                            }
                        }),
                    }
                }
                Err(e) => MirrorProbeResult {
                    site: site.to_string(),
                    ok: false,
                    latency_ms: None,
                    status_code: e.http_status,
                    error: Some(e.message),
                },
            }
        });
    }

    let mut out = Vec::with_capacity(GITHUB_SITES.len());
    while let Some(item) = futs.next().await {
        out.push(item);
    }
    out.sort_by_key(|r| (!r.ok, r.latency_ms.unwrap_or(u64::MAX)));
    out
}

pub async fn probe_hf_mirrors(
    clients: &HttpClients,
    hf_cfg: &HuggingFaceConfig,
) -> Vec<MirrorProbeResult> {
    let mut sites = vec![DEFAULT_HF_MIRROR.to_string()];
    let active = active_hf_mirror(hf_cfg);
    if !sites.iter().any(|s| s.eq_ignore_ascii_case(&active)) {
        sites.push(active);
    }
    sites.push("https://huggingface.co".to_string());

    let empty_headers = BTreeMap::new();
    let mut futs = FuturesUnordered::new();

    for site in sites {
        let is_mirror = !site.eq_ignore_ascii_case("https://huggingface.co");
        let client = if is_mirror {
            clients.client_for_mirror().clone()
        } else {
            clients.client_for_direct().clone()
        };
        let headers_c = empty_headers.clone();
        let probe_url = format!("{}{HF_BENCHMARK_PATH}", site.trim_end_matches('/'));
        futs.push(async move {
            let started = Instant::now();
            let res = send_with_redirects(
                &client,
                &probe_url,
                &headers_c,
                &CredentialPolicy::Anonymous,
                &[("accept", "application/json")],
                Some(Duration::from_secs(4)),
            )
            .await;
            let elapsed = started.elapsed().as_millis() as u64;
            match res {
                Ok((resp, _)) => {
                    let status = resp.status();
                    let ok = status.is_success();
                    MirrorProbeResult {
                        site,
                        ok,
                        latency_ms: ok.then_some(elapsed),
                        status_code: Some(status.as_u16()),
                        error: (!ok).then(|| format!("HTTP {}", status.as_u16())),
                    }
                }
                Err(e) => MirrorProbeResult {
                    site,
                    ok: false,
                    latency_ms: None,
                    status_code: e.http_status,
                    error: Some(e.message),
                },
            }
        });
    }

    let mut out = Vec::new();
    while let Some(item) = futs.next().await {
        out.push(item);
    }
    out.sort_by_key(|r| (!r.ok, r.latency_ms.unwrap_or(u64::MAX)));
    out
}

fn short_host(site: &str) -> String {
    Url::parse(site)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| site.to_string())
}
