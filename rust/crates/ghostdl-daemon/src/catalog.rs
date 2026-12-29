// SPDX-License-Identifier: GPL-3.0-only

//! Bounded metadata enumeration for explicitly selected download collections.

use crate::http::{
    CredentialPolicy, HttpClients, allow_hf_auth, build_hop_headers, is_identity_encoding,
};
use crate::link_packs::{LinkOptions, ResolvedLink, resolve};
use crate::providers::{HfKind, active_hf_mirror};
use ghostdl_core::config::AppConfig;
use ghostdl_core::filename::sanitize_windows_filename;
use ghostdl_core::task::{CatalogItem, TaskError};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue, LINK};
use serde::{Deserialize, de::DeserializeOwned};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::time::Duration;
use url::{Host, Url};

const HF: &str = "https://huggingface.co";
const GITHUB_API: &str = "https://api.github.com";
const GITHUB: &str = "https://github.com";
const GITHUB_RAW: &str = "https://raw.githubusercontent.com";
const MAX_INPUT: usize = 4096;
const MAX_PAGE_BYTES: usize = 2 * 1024 * 1024;
const MAX_TOTAL_BYTES: usize = 12 * 1024 * 1024;
const MAX_PAGES: usize = 32;
const MAX_ENTRIES: usize = 5000;
const MAX_RELATIVE_PATH: usize = 1024;
const MAX_DEPTH: usize = 24;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const MIRROR_TIMEOUT: Duration = Duration::from_secs(10);
const LIST_TIMEOUT: Duration = Duration::from_secs(45);

/// Cheap format recognition; does not verify that a remote collection exists.
pub fn supports(raw: &str, cfg: &AppConfig) -> bool {
    target(raw, cfg).is_some()
}

pub async fn list(
    clients: &HttpClients,
    raw: &str,
    cfg: &AppConfig,
    token: Option<&str>,
) -> Result<Vec<CatalogItem>, TaskError> {
    let target = target(raw, cfg).ok_or_else(|| {
        TaskError::permanent("catalog_unsupported", "此链接不支持展开下载集合", None)
    })?;
    tokio::time::timeout(LIST_TIMEOUT, list_target(clients, target, cfg, token))
        .await
        .map_err(|_| timeout_error())?
}

enum Target {
    HuggingFace(HfRepo),
    GitHub(GhRepo),
    Paper(ResolvedLink),
}

struct HfRepo {
    kind: HfKind,
    repo: Vec<String>,
    revision: Option<String>,
    folder: Vec<String>,
}

struct GhRepo {
    owner: String,
    repo: String,
    view: GhView,
}

enum GhView {
    Latest,
    Releases,
    Tag(String),
    Tree {
        revision: String,
        folder: Vec<String>,
    },
}

fn target(raw: &str, cfg: &AppConfig) -> Option<Target> {
    let raw = raw.trim();
    if raw.len() > MAX_INPUT || raw.contains(['?', '\\']) || raw.chars().any(char::is_control) {
        return None;
    }
    let mut arxiv = LinkOptions::default();
    arxiv.wrapped_links_enabled = false;
    if let Ok(Some(paper)) = resolve(raw, &arxiv)
        && paper.provider == "arxiv"
    {
        return Some(Target::Paper(paper));
    }

    let (scheme, rest) = raw.split_once("://")?;
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") {
        return None;
    }
    let rest = rest.split('#').next()?;
    let (authority, path) = rest.split_once('/')?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    if url.port().is_some() || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let parts = path
        .strip_suffix('/')
        .unwrap_or(path)
        .split('/')
        .map(decode_segment)
        .collect::<Option<Vec<_>>>()?;
    if parts.len() > MAX_DEPTH + 5 || url.query().is_some() {
        return None;
    }
    let host = url.host_str()?;
    if matches!(host, "github.com" | "www.github.com") {
        return parse_github(parts).map(Target::GitHub);
    }
    if host == "huggingface.co" {
        return parse_hf(&parts).map(Target::HuggingFace);
    }
    if let Some(mirror) = mirror_origin(cfg).filter(|mirror| url.origin() == mirror.origin()) {
        let prefix = mirror.path().trim_matches('/');
        let prefix = if prefix.is_empty() {
            Vec::new()
        } else {
            prefix
                .split('/')
                .map(decode_segment)
                .collect::<Option<Vec<_>>>()?
        };
        if let Some(repo) = parts.strip_prefix(prefix.as_slice()).and_then(parse_hf) {
            return Some(Target::HuggingFace(repo));
        }
    }
    (host == "hf-mirror.com")
        .then(|| parse_hf(&parts))
        .flatten()
        .map(Target::HuggingFace)
}

fn decode_segment(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.len() > MAX_RELATIVE_PATH {
        return None;
    }
    let mut rem = raw.as_bytes();
    let mut bytes = Vec::with_capacity(rem.len());
    while let Some((&first, rest)) = rem.split_first() {
        if first == b'%' {
            let hi = (char::from(*rest.first()?)).to_digit(16)?;
            let lo = (char::from(*rest.get(1)?)).to_digit(16)?;
            bytes.push((hi * 16 + lo) as u8);
            rem = &rest[2..];
        } else {
            bytes.push(first);
            rem = rest;
        }
    }
    let decoded = String::from_utf8(bytes).ok()?;
    if matches!(decoded.as_str(), "." | "..")
        || decoded.contains('\\')
        || decoded.chars().any(char::is_control)
    {
        return None;
    }
    Some(decoded)
}

fn repository_name(name: &str) -> bool {
    (1..=100).contains(&name.len())
        && !matches!(name, "." | "..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

fn revision_name(revision: &str) -> bool {
    (1..=256).contains(&revision.len())
        && !revision.contains(['\\', '?', '#'])
        && !revision.chars().any(char::is_control)
        && revision
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".."))
}

fn parse_hf(parts: &[String]) -> Option<HfRepo> {
    let (kind, parts) = match parts.split_first()? {
        (prefix, tail) if prefix == "datasets" => (HfKind::Datasets, tail),
        (prefix, tail) if prefix == "spaces" => (HfKind::Spaces, tail),
        (prefix, tail) if prefix == "models" => (HfKind::Models, tail),
        _ => (HfKind::Models, parts),
    };
    // A namespace can itself be named `tree`. The operation follows the repo ID.
    let operation = [2, 1].into_iter().find(|&i| {
        parts
            .get(i)
            .is_some_and(|op| matches!(op.as_str(), "tree" | "blob" | "resolve"))
            && parts.get(i + 1).is_some()
    });
    let (repo, revision, folder) = if let Some(index) = operation {
        if parts[index] != "tree" || !revision_name(&parts[index + 1]) {
            return None;
        }
        (
            &parts[..index],
            Some(parts[index + 1].clone()),
            &parts[index + 2..],
        )
    } else {
        (parts, None, &[][..])
    };
    if !(1..=2).contains(&repo.len())
        || !repo.iter().all(|name| repository_name(name))
        || (kind != HfKind::Models && repo.len() != 2)
        || (repo.len() == 1
            && matches!(
                repo[0].as_str(),
                "api"
                    | "docs"
                    | "models"
                    | "datasets"
                    | "spaces"
                    | "papers"
                    | "settings"
                    | "login"
                    | "join"
                    | "blog"
                    | "collections"
                    | "organizations"
            ))
        || !folder.iter().all(|part| safe_component(part))
    {
        return None;
    }
    Some(HfRepo {
        kind,
        repo: repo.to_vec(),
        revision,
        folder: folder.to_vec(),
    })
}

fn parse_github(parts: Vec<String>) -> Option<GhRepo> {
    let [owner, repo, rest @ ..] = parts.as_slice() else {
        return None;
    };
    if !repository_name(owner) || !repository_name(repo) {
        return None;
    }
    let view = match rest {
        [] => GhView::Latest,
        [segment] if segment == "releases" => GhView::Releases,
        [release, latest] if release == "releases" && latest == "latest" => GhView::Latest,
        [release, tag, names @ ..] if release == "releases" && tag == "tag" => {
            let tag = names.join("/");
            if !revision_name(&tag) {
                return None;
            }
            GhView::Tag(tag)
        }
        [tree, revision, folder @ ..]
            if tree == "tree"
                && revision_name(revision)
                && folder.iter().all(|part| safe_component(part)) =>
        {
            GhView::Tree {
                revision: revision.clone(),
                folder: folder.to_vec(),
            }
        }
        _ => return None,
    };
    Some(GhRepo {
        owner: owner.clone(),
        repo: repo.clone(),
        view,
    })
}

fn mirror_origin(cfg: &AppConfig) -> Option<Url> {
    let url = Url::parse(&active_hf_mirror(&cfg.huggingface)).ok()?;
    let Host::Domain(host) = url.host()? else {
        return None;
    };
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !host.contains('.')
        || [".localhost", ".local", ".internal", ".home.arpa"]
            .iter()
            .any(|suffix| host.trim_end_matches('.').ends_with(suffix))
    {
        return None;
    }
    Some(url)
}

fn endpoint(base: &Url, segments: impl IntoIterator<Item = impl AsRef<str>>) -> Url {
    let mut out = base.clone();
    out.path_segments_mut()
        .expect("HTTPS catalog origin")
        .pop_if_empty()
        .extend(segments);
    out
}

fn fixed_base(raw: &str) -> Url {
    Url::parse(raw).expect("fixed HTTPS service URL")
}

fn invalid_response() -> TaskError {
    TaskError::permanent("catalog_response", "集合服务返回了无效的元数据", None)
}

fn limit_error() -> TaskError {
    TaskError::permanent(
        "catalog_limit",
        "集合超过展开上限，请选择更小的目录或单个发行版本",
        None,
    )
}

fn timeout_error() -> TaskError {
    TaskError::retryable("catalog_timeout", "展开集合超时", None)
}

fn unsafe_path() -> TaskError {
    TaskError::permanent(
        "catalog_path",
        "集合包含无效的文件路径或相互冲突的文件名",
        None,
    )
}

fn safe_component(part: &str) -> bool {
    if part.is_empty()
        || part == "."
        || part == ".."
        || sanitize_windows_filename(part, "catalog") != part
    {
        return false;
    }
    let stem = part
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

fn checked_path(path: &str) -> Result<Vec<&str>, TaskError> {
    if path.len() > MAX_RELATIVE_PATH {
        return Err(unsafe_path());
    }
    let parts: Vec<_> = path.split('/').collect();
    if parts.len() > MAX_DEPTH || !parts.iter().all(|part| safe_component(part)) {
        return Err(unsafe_path());
    }
    Ok(parts)
}

fn commit(value: &str) -> Result<&str, TaskError> {
    if matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(value)
    } else {
        Err(invalid_response())
    }
}

fn sha256(value: &str) -> Option<String> {
    let hash = value.strip_prefix("sha256:").unwrap_or(value);
    (hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| hash.to_ascii_lowercase())
}

#[derive(Default)]
struct Items {
    map: BTreeMap<String, CatalogItem>,
}

impl Items {
    fn push(
        &mut self,
        url: Url,
        relative_path: String,
        size: Option<u64>,
        sha256: Option<String>,
    ) -> Result<(), TaskError> {
        checked_path(&relative_path)?;
        let key = relative_path.to_uppercase();
        if self.map.contains_key(&key) {
            return Err(unsafe_path());
        }
        if self.map.len() >= MAX_ENTRIES {
            return Err(limit_error());
        }
        self.map.insert(
            key,
            CatalogItem {
                url: url.into(),
                relative_path,
                size,
                sha256,
                padding: false,
                torrent_root: None,
            },
        );
        Ok(())
    }

    fn finish(self) -> Result<Vec<CatalogItem>, TaskError> {
        for key in self.map.keys() {
            if key
                .match_indices('/')
                .any(|(offset, _)| self.map.contains_key(&key[..offset]))
            {
                return Err(unsafe_path());
            }
        }
        if self.map.is_empty() {
            return Err(TaskError::permanent(
                "catalog_empty",
                "此集合没有可下载的文件",
                None,
            ));
        }
        Ok(self.map.into_values().collect())
    }
}

struct Page {
    bytes: Vec<u8>,
    next: Option<String>,
}

trait Metadata: Sync {
    fn get(
        &self,
        url: Url,
        mirror: bool,
        token: Option<&str>,
        byte_limit: usize,
    ) -> impl Future<Output = Result<Page, TaskError>> + Send;
}

impl Metadata for HttpClients {
    async fn get(
        &self,
        url: Url,
        mirror: bool,
        token: Option<&str>,
        byte_limit: usize,
    ) -> Result<Page, TaskError> {
        let client = if mirror {
            self.client_for_mirror()
        } else {
            self.client_for_direct()
        };
        let mut headers = build_hop_headers(
            &BTreeMap::new(),
            &url,
            &url,
            &CredentialPolicy::Anonymous,
            &[
                ("accept", "application/json"),
                ("accept-encoding", "identity"),
            ],
        );
        if let Some(token) = token {
            if mirror || !allow_hf_auth(&url, None) {
                return Err(invalid_response());
            }
            let mut value =
                HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| invalid_token())?;
            value.set_sensitive(true);
            headers.insert(AUTHORIZATION, value);
        }
        let mut response = client
            .get(url.clone())
            .headers(headers)
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|failure| {
                if failure.is_timeout() {
                    timeout_error()
                } else {
                    TaskError::retryable("catalog_network", "无法连接集合元数据服务", None)
                }
            })?;
        let status = response.status();
        // HttpClients disables redirects. Catalog metadata never changes origin or endpoint on an HTTP redirect.
        if status.is_redirection() || response.url() != &url {
            return Err(TaskError::permanent(
                "catalog_redirect",
                "集合元数据服务重定向了请求",
                Some(status.as_u16()),
            ));
        }
        if !status.is_success() {
            return Err(http_error(status.as_u16()));
        }
        if !is_identity_encoding(response.headers()) {
            return Err(invalid_response());
        }
        let next = next_link(response.headers())?;
        if response
            .content_length()
            .is_some_and(|n| n > byte_limit as u64)
        {
            return Err(limit_error());
        }
        let media_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|value| value.split(';').next())
            .map(|value| value.trim().to_ascii_lowercase());
        if !media_type.is_some_and(|value| {
            value == "application/json"
                || (value.starts_with("application/") && value.ends_with("+json"))
        }) {
            return Err(invalid_response());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|failure| {
            if failure.is_timeout() {
                timeout_error()
            } else {
                TaskError::retryable("catalog_network", "集合元数据接收中断", None)
            }
        })? {
            if bytes.len() + chunk.len() > byte_limit {
                return Err(limit_error());
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(Page { bytes, next })
    }
}

fn http_error(status: u16) -> TaskError {
    match status {
        401 | 403 => TaskError::permanent(
            "catalog_access",
            "集合不可访问，请检查该集合的访问权限",
            Some(status),
        ),
        404 => TaskError::permanent("catalog_not_found", "找不到集合、版本或目录", Some(status)),
        429 | 500..=599 => {
            TaskError::retryable("catalog_http", "集合元数据服务暂不可用", Some(status))
        }
        _ => TaskError::permanent("catalog_http", "集合元数据请求失败", Some(status)),
    }
}

fn invalid_token() -> TaskError {
    TaskError::permanent("catalog_token", "Hugging Face 令牌格式无效", None)
}

fn next_link(headers: &HeaderMap) -> Result<Option<String>, TaskError> {
    let mut next = None;
    let mut length = 0;
    for field in headers.get_all(LINK) {
        let field = field.to_str().map_err(|_| invalid_response())?;
        length += field.len();
        if length > MAX_INPUT {
            return Err(limit_error());
        }
        let mut remaining = field.trim();
        while !remaining.is_empty() {
            let (url, after_url) = remaining
                .strip_prefix('<')
                .and_then(|s| s.split_once('>'))
                .ok_or_else(invalid_response)?;
            let (parameters, next_field) = after_url.split_once(',').unwrap_or((after_url, ""));
            remaining = next_field.trim();
            let is_next = parameters
                .split(';')
                .filter_map(|parameter| parameter.trim().split_once('='))
                .any(|(name, value)| {
                    name.eq_ignore_ascii_case("rel")
                        && value
                            .trim()
                            .trim_matches('"')
                            .split_ascii_whitespace()
                            .any(|relation| relation == "next")
                });
            if is_next && next.replace(url.to_string()).is_some() {
                return Err(invalid_response());
            }
        }
    }
    Ok(next)
}

#[derive(Default)]
struct Budget {
    pages: usize,
    bytes: usize,
    entries: usize,
}

impl Budget {
    async fn page<T: DeserializeOwned>(
        &mut self,
        transport: &impl Metadata,
        url: Url,
        mirror: bool,
        token: Option<&str>,
    ) -> Result<(T, Option<String>), TaskError> {
        if self.pages >= MAX_PAGES || self.bytes >= MAX_TOTAL_BYTES {
            return Err(limit_error());
        }
        self.pages += 1;
        let byte_limit = MAX_PAGE_BYTES.min(MAX_TOTAL_BYTES - self.bytes);
        let page = transport.get(url, mirror, token, byte_limit).await?;
        if page.bytes.len() > byte_limit {
            return Err(limit_error());
        }
        self.bytes += page.bytes.len();
        let value = serde_json::from_slice(&page.bytes).map_err(|_| invalid_response())?;
        Ok((value, page.next))
    }

    fn count(&mut self, amount: usize) -> Result<(), TaskError> {
        if self.entries + amount > MAX_ENTRIES {
            return Err(limit_error());
        }
        self.entries += amount;
        Ok(())
    }
}

async fn list_target(
    transport: &impl Metadata,
    target: Target,
    cfg: &AppConfig,
    token: Option<&str>,
) -> Result<Vec<CatalogItem>, TaskError> {
    match target {
        Target::Paper(paper) => paper_items(paper),
        Target::GitHub(repo) => github_items(transport, &repo).await,
        Target::HuggingFace(repo) => {
            if token.is_some_and(|token| {
                token.is_empty()
                    || token.len() > 512
                    || !token.bytes().all(|b| b.is_ascii_graphic())
            }) {
                return Err(invalid_token());
            }
            if token.is_none()
                && !cfg.huggingface.has_token
                && cfg.huggingface.enabled
                && let Some(mirror) = mirror_origin(cfg)
                && mirror.origin() != fixed_base(HF).origin()
                && let Ok(Ok(items)) = tokio::time::timeout(
                    MIRROR_TIMEOUT,
                    hf_items(transport, &repo, &mirror, true, None),
                )
                .await
            {
                return Ok(items);
            }
            hf_items(transport, &repo, &fixed_base(HF), false, token).await
        }
    }
}

fn paper_items(paper: ResolvedLink) -> Result<Vec<CatalogItem>, TaskError> {
    let pdf = Url::parse(&paper.url).map_err(|_| invalid_response())?;
    let identifier = pdf
        .path()
        .strip_prefix("/pdf/")
        .ok_or_else(invalid_response)?;
    let filename = paper.filename.as_deref().ok_or_else(invalid_response)?;
    let stem = filename.strip_suffix(".pdf").ok_or_else(invalid_response)?;
    if !safe_component(filename) || !safe_component(&format!("{stem}.tar.gz")) {
        return Err(unsafe_path());
    }
    // The arXiv resolver has already validated the paper identifier and version.
    Ok([
        ("pdf", filename.to_string()),
        ("src", format!("{stem}.tar.gz")),
        ("bibtex", format!("{stem}.bib")),
    ]
    .into_iter()
    .map(|(kind, relative_path)| CatalogItem {
        url: format!("https://arxiv.org/{kind}/{identifier}"),
        relative_path,
        size: None,
        sha256: None,
        padding: false,
        torrent_root: None,
    })
    .collect())
}

#[derive(Deserialize)]
struct HfInfo {
    sha: String,
    #[serde(default)]
    private: bool,
    #[serde(default)]
    gated: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct HfEntry {
    #[serde(rename = "type")]
    kind: String,
    path: String,
    size: Option<u64>,
    lfs: Option<HfLfs>,
}

#[derive(Deserialize)]
struct HfLfs {
    oid: Option<String>,
    sha256: Option<String>,
    size: Option<u64>,
}

async fn hf_items(
    transport: &impl Metadata,
    repo: &HfRepo,
    base: &Url,
    mirror: bool,
    token: Option<&str>,
) -> Result<Vec<CatalogItem>, TaskError> {
    let mut budget = Budget::default();
    let api = endpoint(
        base,
        ["api", repo.kind.api_segment()]
            .into_iter()
            .chain(repo.repo.iter().map(String::as_str)),
    );
    let info_url = repo.revision.as_deref().map_or_else(
        || api.clone(),
        |revision| endpoint(&api, ["revision", revision]),
    );
    let (info, _): (HfInfo, _) = budget.page(transport, info_url, mirror, token).await?;
    let gated = info
        .gated
        .as_ref()
        .is_some_and(|value| !value.is_null() && value.as_bool() != Some(false));
    if (info.private || gated) && token.is_none() {
        return Err(http_error(403));
    }
    let sha = commit(&info.sha)?;
    let official = fixed_base(HF);
    let repo_origin = endpoint(
        &official,
        repo.kind
            .resolve_prefix()
            .trim_end_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .chain(repo.repo.iter().map(String::as_str)),
    );
    let file_endpoint = endpoint(&repo_origin, ["resolve", sha]);
    let tree = endpoint(
        &api,
        ["tree", sha]
            .into_iter()
            .chain(repo.folder.iter().map(String::as_str)),
    );

    let mut cursor: Option<String> = None;
    let mut seen = BTreeSet::new();
    let mut items = Items::default();
    loop {
        let mut url = tree.clone();
        url.query_pairs_mut()
            .append_pair("recursive", "true")
            .append_pair("expand", "false");
        if let Some(cursor) = cursor.as_deref() {
            url.query_pairs_mut().append_pair("cursor", cursor);
        }
        let (entries, next): (Vec<HfEntry>, _) = budget.page(transport, url, mirror, token).await?;
        budget.count(entries.len())?;
        for entry in entries.into_iter().filter(|entry| entry.kind == "file") {
            let path = checked_path(&entry.path)?;
            if path.len() <= repo.folder.len()
                || !path.iter().zip(&repo.folder).all(|(a, b)| *a == b)
            {
                return Err(invalid_response());
            }
            let relative = path[repo.folder.len()..].join("/");
            let lfs_size = entry.lfs.as_ref().and_then(|lfs| lfs.size);
            let hash = entry
                .lfs
                .as_ref()
                .and_then(|lfs| lfs.sha256.as_deref().or(lfs.oid.as_deref()))
                .and_then(sha256);
            items.push(
                endpoint(&file_endpoint, path),
                relative,
                lfs_size.or(entry.size),
                hash,
            )?;
        }
        let Some(next) = next else { break };
        let next = hf_cursor(&tree, &next)?;
        if !seen.insert(next.clone()) {
            return Err(invalid_response());
        }
        cursor = Some(next);
    }
    items.finish()
}

fn hf_cursor(tree: &Url, link: &str) -> Result<String, TaskError> {
    let url = tree.join(link).map_err(|_| invalid_response())?;
    if url.origin() != tree.origin()
        || url.path() != tree.path()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(invalid_response());
    }
    let mut cursors = url.query_pairs().filter(|(key, _)| key == "cursor");
    let (_, cursor) = cursors.next().ok_or_else(invalid_response)?;
    if cursor.is_empty()
        || cursor.len() > 2048
        || cursor.chars().any(char::is_control)
        || cursors.next().is_some()
    {
        return Err(invalid_response());
    }
    Ok(cursor.into_owned())
}

#[derive(Deserialize)]
struct GhRelease {
    id: u64,
    tag_name: String,
    #[serde(default)]
    draft: bool,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    size: Option<u64>,
    digest: Option<String>,
}

#[derive(Deserialize)]
struct GhCommit {
    sha: String,
    commit: GhCommitDetails,
}

#[derive(Deserialize)]
struct GhCommitDetails {
    tree: GhObject,
}

#[derive(Deserialize)]
struct GhObject {
    sha: String,
}

#[derive(Deserialize)]
struct GhTree {
    tree: Vec<GhEntry>,
    truncated: bool,
}

#[derive(Deserialize)]
struct GhEntry {
    #[serde(rename = "type")]
    kind: String,
    path: String,
    mode: String,
    sha: String,
    size: Option<u64>,
}

async fn github_items(
    transport: &impl Metadata,
    repo: &GhRepo,
) -> Result<Vec<CatalogItem>, TaskError> {
    let mut budget = Budget::default();
    let api = endpoint(&fixed_base(GITHUB_API), ["repos", &repo.owner, &repo.repo]);
    let mut items = Items::default();
    match &repo.view {
        GhView::Tree { revision, folder } => {
            github_tree(
                transport,
                &mut budget,
                &api,
                repo,
                revision,
                folder,
                &mut items,
            )
            .await?;
        }
        GhView::Releases => {
            let releases = endpoint(&api, ["releases"]);
            for page in 1..=MAX_PAGES {
                let (batch, next): (Vec<GhRelease>, _) =
                    github_page(transport, &mut budget, &releases, page).await?;
                budget.count(batch.len())?;
                for release in batch.iter().filter(|release| !release.draft) {
                    github_assets(
                        transport,
                        &mut budget,
                        &api,
                        repo,
                        release,
                        true,
                        &mut items,
                    )
                    .await?;
                }
                if next.is_none() {
                    return items.finish();
                }
            }
            return Err(limit_error());
        }
        view => {
            let release_url = match view {
                GhView::Tag(tag) => endpoint(&api, ["releases", "tags", tag]),
                _ => endpoint(&api, ["releases", "latest"]),
            };
            let (release, _): (GhRelease, _) =
                budget.page(transport, release_url, false, None).await?;
            if release.draft || matches!(view, GhView::Tag(tag) if tag != &release.tag_name) {
                return Err(invalid_response());
            }
            github_assets(
                transport,
                &mut budget,
                &api,
                repo,
                &release,
                false,
                &mut items,
            )
            .await?;
        }
    }
    items.finish()
}

async fn github_page<T: DeserializeOwned>(
    transport: &impl Metadata,
    budget: &mut Budget,
    endpoint: &Url,
    page: usize,
) -> Result<(T, Option<String>), TaskError> {
    // GitHub can return a numeric repo alias in Link. Keep our original path and only use the next flag.
    let mut url = endpoint.clone();
    url.query_pairs_mut()
        .append_pair("per_page", "100")
        .append_pair("page", &page.to_string());
    budget.page(transport, url, false, None).await
}

async fn github_assets(
    transport: &impl Metadata,
    budget: &mut Budget,
    api: &Url,
    repo: &GhRepo,
    release: &GhRelease,
    group_by_release: bool,
    items: &mut Items,
) -> Result<(), TaskError> {
    if release.id == 0 || !revision_name(&release.tag_name) {
        return Err(invalid_response());
    }
    let assets = endpoint(api, ["releases", &release.id.to_string(), "assets"]);
    let download = endpoint(
        &fixed_base(GITHUB),
        [
            repo.owner.as_str(),
            &repo.repo,
            "releases",
            "download",
            &release.tag_name,
        ],
    );
    for page in 1..=MAX_PAGES {
        let (batch, next): (Vec<GhAsset>, _) =
            github_page(transport, budget, &assets, page).await?;
        budget.count(batch.len())?;
        for asset in batch {
            if !safe_component(&asset.name) {
                return Err(unsafe_path());
            }
            let url = endpoint(&download, [&asset.name]);
            let relative = if group_by_release {
                format!("{}/{}", release.tag_name, asset.name)
            } else {
                asset.name
            };
            let hash = asset
                .digest
                .as_deref()
                .and_then(|digest| digest.strip_prefix("sha256:"))
                .and_then(sha256);
            items.push(url, relative, asset.size, hash)?;
        }
        if next.is_none() {
            return Ok(());
        }
    }
    Err(limit_error())
}

async fn github_tree(
    transport: &impl Metadata,
    budget: &mut Budget,
    api: &Url,
    repo: &GhRepo,
    revision: &str,
    folder: &[String],
    items: &mut Items,
) -> Result<(), TaskError> {
    let (record, _): (GhCommit, _) = budget
        .page(transport, endpoint(api, ["commits", revision]), false, None)
        .await?;
    let sha = commit(&record.sha)?;
    let mut tree = commit(&record.commit.tree.sha)?.to_owned();
    let trees = endpoint(api, ["git", "trees"]);
    for name in folder {
        let (record, _): (GhTree, _) = budget
            .page(transport, endpoint(&trees, [&tree]), false, None)
            .await?;
        if record.truncated {
            return Err(limit_error());
        }
        budget.count(record.tree.len())?;
        let mut entries = record
            .tree
            .iter()
            .filter(|entry| entry.path == *name && entry.kind == "tree");
        let entry = entries.next().ok_or_else(|| http_error(404))?;
        if entries.next().is_some() {
            return Err(invalid_response());
        }
        tree = commit(&entry.sha)?.to_owned();
    }
    let mut url = endpoint(&trees, [&tree]);
    url.query_pairs_mut().append_pair("recursive", "1");
    let (record, _): (GhTree, _) = budget.page(transport, url, false, None).await?;
    if record.truncated {
        return Err(limit_error());
    }
    budget.count(record.tree.len())?;
    let download = endpoint(
        &fixed_base(GITHUB_RAW),
        [repo.owner.as_str(), &repo.repo, sha]
            .into_iter()
            .chain(folder.iter().map(String::as_str)),
    );
    for entry in record
        .tree
        .into_iter()
        .filter(|entry| entry.kind == "blob" && matches!(entry.mode.as_str(), "100644" | "100755"))
    {
        let url = endpoint(&download, checked_path(&entry.path)?);
        items.push(url, entry.path, entry.size, None)?;
    }
    Ok(())
}
