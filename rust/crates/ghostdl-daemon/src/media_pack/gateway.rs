use super::{local, manifest, policy, process};
use crate::engine::GlobalLimiter;
use ghostdl_core::task::TaskError;
use reqwest::{Client, Method, Response, StatusCode, header};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, lookup_host};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use url::Url;

const MAX_HEADERS: usize = 8192;
const CONNECTIONS: usize = 12;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);

fn network() -> TaskError {
    policy::transient("media_network", "无法读取公开媒体源")
}

fn blocked() -> TaskError {
    policy::permanent("media_address_blocked", "媒体地址或清单引用超出允许范围")
}

async fn resolve(host: &str, port: u16, qa: bool) -> Result<Vec<SocketAddr>, TaskError> {
    if qa {
        return Ok(vec![SocketAddr::from((Ipv4Addr::LOCALHOST, port))]);
    }
    let ips = tokio::time::timeout(CONNECT_TIMEOUT, lookup_host((host, port)))
        .await
        .map_err(|_| network())?
        .map_err(|_| network())?
        .take(32)
        .collect::<Vec<_>>();
    if ips.is_empty() || ips.iter().any(|address| !policy::public_ip(address.ip())) {
        return Err(blocked());
    }
    Ok(ips)
}

pub(super) async fn public_metadata(
    url: Url,
    cancel: CancellationToken,
) -> Result<serde_json::Value, TaskError> {
    let fetch = async {
        let remote = Remote::new(url.clone()).await?;
        let mut response = remote.client.get(url).send().await.map_err(|_| network())?;
        if !response.status().is_success() {
            return Err(http_error(response.status()));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| network())? {
            if bytes.len() + chunk.len() > manifest::MAX_MANIFEST {
                return Err(blocked());
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).map_err(|_| network())
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(process::cancelled()),
        result = tokio::time::timeout(Duration::from_secs(30), fetch) => result.map_err(|_| network())?,
    }
}

fn http_error(status: StatusCode) -> TaskError {
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => policy::permanent(
            "media_source_restricted",
            "媒体来源需要访问权限或拒绝公开访问",
        ),
        StatusCode::NOT_FOUND | StatusCode::GONE => {
            policy::permanent("media_source_missing", "媒体来源不存在或已下线")
        }
        StatusCode::TOO_MANY_REQUESTS => {
            policy::transient("media_source_busy", "媒体来源限制了请求频率，请稍后重试")
        }
        _ => network(),
    }
}

enum Endpoint {
    Remote(Remote),
    Local(Arc<local::Directory>),
}

struct Remote {
    url: Url,
    client: Client,
    hls_queries: Mutex<Vec<String>>,
}

fn with_hls_query(mut target: Url, source_query: &str) -> Option<Url> {
    // Compare decoded keys but preserve the original encoding of signed values.
    let mut query = target.query().unwrap_or_default().to_owned();
    let mut changed = false;
    for part in source_query.split('&').filter(|part| !part.is_empty()) {
        let key = url::form_urlencoded::parse(part.as_bytes())
            .next()
            .map(|(key, _)| key)
            .unwrap_or_default();
        if target.query_pairs().any(|(existing, _)| existing == key) {
            continue;
        }
        if !query.is_empty() {
            query.push('&');
        }
        query.push_str(part);
        changed = true;
    }
    changed.then(|| {
        target.set_query(Some(&query));
        target
    })
}

impl Remote {
    async fn new(url: Url) -> Result<Self, TaskError> {
        let host = url.host_str().ok_or_else(blocked)?;
        let port = url.port_or_known_default().ok_or_else(blocked)?;
        let ips = resolve(host, port, policy::qa_loopback(&url)).await?;
        let client = Client::builder()
            .tls_backend_native()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(Duration::from_secs(20))
            .resolve_to_addrs(host, &ips)
            .build()
            .map_err(|_| network())?;
        Ok(Self {
            url,
            client,
            hls_queries: Mutex::new(Vec::new()),
        })
    }

    async fn request(
        &self,
        target: &str,
        hls_query: Option<&str>,
        method: Method,
        range: Option<&str>,
        retry_missing: bool,
    ) -> Result<Response, TaskError> {
        let url = self.target(target)?;
        let response = self
            .follow(url.clone(), &method, range, retry_missing)
            .await?;
        if matches!(
            response.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ) {
            if let Some(retry) = hls_query.and_then(|query| with_hls_query(url, query)) {
                let retry = self.check_origin(retry)?;
                drop(response);
                return self.follow(retry, &method, range, retry_missing).await;
            }
        }
        Ok(response)
    }

    async fn follow(
        &self,
        mut url: Url,
        method: &Method,
        range: Option<&str>,
        retry_missing: bool,
    ) -> Result<Response, TaskError> {
        for _ in 0..5 {
            let response = self.request_one(&url, method, range, retry_missing).await?;
            if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
                return Ok(response);
            }
            let redirect = response
                .headers()
                .get(header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(blocked)?;
            let next = url.join(redirect).map_err(|_| blocked())?;
            url = self.check_origin(next)?;
        }
        Err(blocked())
    }

    async fn request_one(
        &self,
        url: &Url,
        method: &Method,
        range: Option<&str>,
        retry_missing: bool,
    ) -> Result<Response, TaskError> {
        for attempt in 0..=2 {
            let mut request = self
                .client
                .request(method.clone(), url.clone())
                .header(header::ACCEPT_ENCODING, "identity");
            if let Some(range) = range {
                request = request.header(header::RANGE, range);
            }
            match request.send().await {
                Ok(response)
                    if attempt < 2
                        && (matches!(response.status().as_u16(), 502..=504)
                            || (retry_missing && response.status() == StatusCode::NOT_FOUND)) => {}
                Ok(response) => return Ok(response),
                Err(error) if attempt < 2 && error.is_connect() => {}
                Err(_) => return Err(network()),
            }
            tokio::time::sleep(Duration::from_millis(150 * (attempt + 1))).await;
        }
        Err(network())
    }

    fn target(&self, target: &str) -> Result<Url, TaskError> {
        if !target.starts_with('/') || target.starts_with("//") || target.contains('\\') {
            return Err(blocked());
        }
        self.check_origin(self.url.join(target).map_err(|_| blocked())?)
    }

    fn check_origin(&self, url: Url) -> Result<Url, TaskError> {
        let url = policy::url(url.as_str()).map_err(|_| blocked())?;
        if url.origin() != self.url.origin() {
            return Err(blocked());
        }
        Ok(url)
    }

    fn hls_query_id(&self, source: &Url) -> Result<Option<usize>, TaskError> {
        let Some(query) = source.query().filter(|query| !query.is_empty()) else {
            return Ok(None);
        };
        let mut queries = self.hls_queries.lock().map_err(|_| blocked())?;
        if let Some(id) = queries.iter().position(|known| known == query) {
            return Ok(Some(id));
        }
        // Bound state across live refreshes while keeping issued route IDs valid.
        if queries.len() >= 128 {
            return Ok(None);
        }
        let id = queries.len();
        queries.push(query.to_owned());
        Ok(Some(id))
    }
}

pub(super) struct Gateway {
    pub(super) proxy: String,
    pub(super) inputs: Vec<String>,
    state: Arc<State>,
    server: JoinHandle<()>,
}

impl Gateway {
    pub(super) async fn open(
        urls: Vec<Url>,
        limiter: Option<Arc<GlobalLimiter>>,
        cancel: CancellationToken,
    ) -> Result<Self, TaskError> {
        let mut endpoints = Vec::with_capacity(urls.len());
        for url in urls {
            endpoints.push(Endpoint::Remote(Remote::new(url).await?));
        }
        Self::start(endpoints, limiter, cancel).await
    }

    pub(super) async fn open_local(
        path: PathBuf,
        limiter: Option<Arc<GlobalLimiter>>,
        cancel: CancellationToken,
    ) -> Result<Self, TaskError> {
        let dir = tokio::task::spawn_blocking(move || local::Directory::open(&path))
            .await
            .map_err(|_| local::invalid_path())??;
        Self::start(vec![Endpoint::Local(Arc::new(dir))], limiter, cancel).await
    }

    async fn start(
        endpoints: Vec<Endpoint>,
        limiter: Option<Arc<GlobalLimiter>>,
        cancel: CancellationToken,
    ) -> Result<Self, TaskError> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|_| network())?;
        let proxy = format!("http://{}", listener.local_addr().map_err(|_| network())?);
        let token = process::nonce()?;
        let inputs = endpoints
            .iter()
            .enumerate()
            .map(|(i, endpoint)| match endpoint {
                Endpoint::Remote(endpoint) => {
                    let url = &endpoint.url;
                    let suffix = url
                        .query()
                        .map_or_else(String::new, |query| format!("?{query}"));
                    Ok(format!("{proxy}/{token}/{i}{}{suffix}", url.path()))
                }
                Endpoint::Local(dir) => {
                    let mut url =
                        Url::parse(&format!("{proxy}/{token}/{i}")).map_err(|_| blocked())?;
                    url.path_segments_mut()
                        .map_err(|_| blocked())?
                        .push(dir.root());
                    Ok(url.into())
                }
            })
            .collect::<Result<_, TaskError>>()?;
        let live = (0..endpoints.len())
            .map(|_| AtomicBool::new(false))
            .collect();
        let state = Arc::new(State {
            endpoints,
            token,
            proxy: proxy.clone(),
            error: Mutex::new(None),
            live,
            limiter,
            cancel,
        });
        let serve_state = Arc::clone(&state);
        let server = tokio::spawn(async move {
            let state = serve_state;
            let mut clients = JoinSet::new();
            loop {
                tokio::select! {
                    _ = state.cancel.cancelled() => break,
                    _ = clients.join_next(), if !clients.is_empty() => {},
                    incoming = listener.accept() => {
                        let Ok((socket, _)) = incoming else { break };
                        if clients.len() < CONNECTIONS {
                            let state = Arc::clone(&state);
                            clients.spawn(async move { state.serve(socket).await });
                        }
                    }
                }
            }
        });
        Ok(Self {
            proxy,
            inputs,
            state,
            server,
        })
    }

    pub(super) fn error(&self) -> Option<TaskError> {
        self.state
            .error
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub(super) fn policy_error(&self) -> Option<TaskError> {
        self.error().filter(is_policy_error)
    }

    pub(super) fn clear_probe_errors(&self) {
        let mut error = self
            .state
            .error
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if error.as_ref().is_some_and(|error| !is_policy_error(error)) {
            *error = None;
        }
    }

    pub(super) fn is_live(&self, input: usize) -> bool {
        self.state.live[input].load(Ordering::Relaxed)
    }
}

fn is_policy_error(error: &TaskError) -> bool {
    matches!(
        error.code.as_str(),
        "media_protected"
            | "media_address_blocked"
            | "media_unsafe_manifest"
            | "media_local_invalid"
            | "media_local_read"
            | "media_local_live"
    )
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.server.abort();
    }
}

struct State {
    endpoints: Vec<Endpoint>,
    token: String,
    proxy: String,
    error: Mutex<Option<TaskError>>,
    live: Vec<AtomicBool>,
    limiter: Option<Arc<GlobalLimiter>>,
    cancel: CancellationToken,
}

struct HttpRequest {
    method: Method,
    target: String,
    range: Option<String>,
}

struct Reply<'a> {
    socket: &'a mut TcpStream,
    started: &'a mut bool,
}

impl Reply<'_> {
    async fn start(&mut self, data: &[u8]) -> Result<(), TaskError> {
        *self.started = true;
        write(self.socket, data).await
    }
}

async fn headers(socket: &mut TcpStream) -> Result<String, TaskError> {
    tokio::time::timeout(CONNECT_TIMEOUT, async {
        let mut bytes = Vec::with_capacity(512);
        let mut buffer = [0; 1024];
        loop {
            let count = socket.read(&mut buffer).await.map_err(|_| network())?;
            if count == 0 || bytes.len() + count > MAX_HEADERS {
                return Err(blocked());
            }
            bytes.extend_from_slice(&buffer[..count]);
            if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                if end + 4 != bytes.len() {
                    return Err(blocked());
                }
                return String::from_utf8(bytes).map_err(|_| blocked());
            }
        }
    })
    .await
    .map_err(|_| network())?
}

fn http_request(text: &str) -> Result<HttpRequest, TaskError> {
    let mut lines = text.lines();
    let mut first = lines.next().ok_or_else(blocked)?.split_ascii_whitespace();
    let method = match first.next() {
        Some("GET") => Method::GET,
        Some("HEAD") => Method::HEAD,
        _ => return Err(blocked()),
    };
    let target = first.next().ok_or_else(blocked)?.to_owned();
    if !matches!(first.next(), Some("HTTP/1.0" | "HTTP/1.1")) || first.next().is_some() {
        return Err(blocked());
    }
    let mut range = None;
    for line in lines.take_while(|line| !line.is_empty()) {
        let (name, value) = line.split_once(':').ok_or_else(blocked)?;
        if name.eq_ignore_ascii_case("range") {
            let value = value.trim();
            let (start, end) = value
                .strip_prefix("bytes=")
                .and_then(|spec| spec.split_once('-'))
                .ok_or_else(blocked)?;
            let valid = |part: &str| part.is_empty() || part.parse::<u64>().is_ok();
            if range.is_some()
                || (start.is_empty() && end.is_empty())
                || !valid(start)
                || !valid(end)
            {
                return Err(blocked());
            }
            range = Some(value.to_owned());
        } else if name.eq_ignore_ascii_case("transfer-encoding")
            || (name.eq_ignore_ascii_case("content-length") && value.trim() != "0")
        {
            return Err(blocked());
        }
    }
    Ok(HttpRequest {
        method,
        target,
        range,
    })
}

impl State {
    async fn serve(&self, mut socket: TcpStream) {
        let mut started = false;
        let result = async {
            let request = http_request(&headers(&mut socket).await?)?;
            let path = request
                .target
                .strip_prefix(&self.proxy)
                .unwrap_or(&request.target);
            let (token, rest) = path
                .strip_prefix('/')
                .and_then(|path| path.split_once('/'))
                .ok_or_else(blocked)?;
            let (index, target) = rest.split_once('/').ok_or_else(blocked)?;
            if token != self.token {
                return Err(blocked());
            }
            let (index, query_id) = index
                .split_once('-')
                .map_or((index, None), |(index, id)| (index, Some(id)));
            let index = index
                .parse::<usize>()
                .ok()
                .filter(|&index| index < self.endpoints.len())
                .ok_or_else(blocked)?;
            let mut reply = Reply {
                socket: &mut socket,
                started: &mut started,
            };
            match &self.endpoints[index] {
                Endpoint::Remote(endpoint) => {
                    let hls_query = query_id
                        .map(|id| {
                            let id = id.parse::<usize>().map_err(|_| blocked())?;
                            endpoint
                                .hls_queries
                                .lock()
                                .map_err(|_| blocked())?
                                .get(id)
                                .cloned()
                                .ok_or_else(blocked)
                        })
                        .transpose()?;
                    self.respond(
                        &mut reply,
                        index,
                        endpoint,
                        &format!("/{target}"),
                        hls_query.as_deref(),
                        request.method,
                        request.range.as_deref(),
                    )
                    .await
                }
                Endpoint::Local(dir) if query_id.is_none() => {
                    self.respond_local(
                        &mut reply,
                        Arc::clone(dir),
                        target,
                        request.method,
                        request.range.as_deref(),
                    )
                    .await
                }
                Endpoint::Local(_) => Err(blocked()),
            }
        }
        .await;
        if let Err(error) = result {
            let status = match error.code.as_str() {
                "media_source_missing" => "404 Not Found",
                "media_source_busy" => "429 Too Many Requests",
                "media_network" => "502 Bad Gateway",
                _ => "403 Forbidden",
            };
            if error.code != "media_client_closed" {
                let mut failure = self
                    .error
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                if failure
                    .as_ref()
                    .is_none_or(|current| !is_policy_error(current))
                    || error.code == "media_protected"
                {
                    *failure = Some(error);
                }
            }
            if !started {
                let _ = socket
                    .write_all(
                        format!(
                            "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                        .as_bytes(),
                    )
                    .await;
            }
        }
    }

    async fn respond(
        &self,
        reply: &mut Reply<'_>,
        index: usize,
        endpoint: &Remote,
        target: &str,
        hls_query: Option<&str>,
        method: Method,
        range: Option<&str>,
    ) -> Result<(), TaskError> {
        let is_manifest =
            manifest::kind(target.split('?').next().unwrap_or(target), "", &[]).is_some();
        let retry_missing = !is_manifest && self.live[index].load(Ordering::Relaxed);
        let mut response = endpoint
            .request(
                target,
                hls_query,
                method.clone(),
                if is_manifest { None } else { range },
                retry_missing,
            )
            .await?;
        if response.status() == StatusCode::RANGE_NOT_SATISFIABLE {
            return response_headers(reply, &response).await;
        }
        if !response.status().is_success() {
            return Err(http_error(response.status()));
        }
        if method == Method::HEAD {
            return response_headers(reply, &response).await;
        }
        let first = response
            .chunk()
            .await
            .map_err(|_| network())?
            .unwrap_or_default();
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|header| header.to_str().ok())
            .unwrap_or("");
        if let Some(kind) = manifest::kind(response.url().path(), content_type, &first) {
            let mut data = if response.status() == StatusCode::PARTIAL_CONTENT {
                response = endpoint
                    .request(target, hls_query, Method::GET, None, false)
                    .await?;
                Vec::new()
            } else {
                first.to_vec()
            };
            if response.status() != StatusCode::OK {
                return Err(network());
            }
            if kind == manifest::Manifest::Xml
                && target
                    .split('?')
                    .next()
                    .and_then(|path| path.rsplit_once('/'))
                    .map(|(dir, _)| dir)
                    != response.url().path().rsplit_once('/').map(|(dir, _)| dir)
            {
                return Err(blocked());
            }
            if data.len() > manifest::MAX_MANIFEST {
                return Err(blocked());
            }
            while let Some(chunk) = response.chunk().await.map_err(|_| network())? {
                if data.len() + chunk.len() > manifest::MAX_MANIFEST {
                    return Err(blocked());
                }
                data.extend_from_slice(&chunk);
            }
            let data = if kind == manifest::Manifest::Hls {
                let source = response.url();
                let route = match endpoint.hls_query_id(source)? {
                    Some(id) => format!("{index}-{id}"),
                    None => index.to_string(),
                };
                manifest::rewrite_hls(&data, |reference| {
                    self.hls_reference(endpoint, source, &route, reference)
                })?
            } else {
                manifest::validate(kind, &data)?;
                data
            };
            if manifest::is_live(kind, &data) {
                self.live[index].store(true, Ordering::Relaxed);
            }
            let ty = if kind == manifest::Manifest::Hls {
                "application/vnd.apple.mpegurl"
            } else {
                "application/xml"
            };
            reply.start(format!("HTTP/1.1 200 OK\r\nContent-Type: {ty}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", data.len()).as_bytes()).await?;
            return self.write_payload(reply.socket, &data).await;
        }
        let vtt = content_type.split(';').next() == Some("text/vtt")
            && first
                .strip_prefix(b"\xef\xbb\xbf")
                .unwrap_or(&first)
                .starts_with(b"WEBVTT");
        let srt = response.url().path().to_ascii_lowercase().ends_with(".srt")
            && std::str::from_utf8(&first[..first.len().min(512)]).is_ok_and(|text| {
                text.lines().take(3).any(|line| {
                    line.split_once(" --> ")
                        .is_some_and(|(start, end)| start.contains(':') && end.contains(':'))
                })
            });
        if (content_type.starts_with("text/") && !vtt && !srt)
            || content_type.contains("json")
            || content_type.contains("xml")
        {
            return Err(blocked());
        }
        let iso = content_type.contains("mp4")
            || [".mp4", ".m4a", ".m4s", ".mov", ".ismv", ".isma"]
                .iter()
                .any(|ext| response.url().path().to_ascii_lowercase().ends_with(ext))
            || first
                .get(4..8)
                .is_some_and(|tag| matches!(tag, b"ftyp" | b"styp" | b"moof"));
        if iso && manifest::encrypted_iso_box(&first) {
            return Err(manifest::protected());
        }
        response_headers(reply, &response).await?;
        let mut chunk = first;
        let mut tail = Vec::new();
        loop {
            if iso {
                tail.extend_from_slice(&chunk[..chunk.len().min(7)]);
                if manifest::encrypted_iso_box(&tail) || manifest::encrypted_iso_box(&chunk) {
                    return Err(manifest::protected());
                }
                tail.clear();
                tail.extend_from_slice(&chunk[chunk.len().saturating_sub(7)..]);
            }
            self.write_payload(reply.socket, &chunk).await?;
            match response.chunk().await.map_err(|_| network())? {
                Some(next) => chunk = next,
                None => return Ok(()),
            }
        }
    }

    fn hls_reference(
        &self,
        endpoint: &Remote,
        source: &Url,
        route: &str,
        reference: &str,
    ) -> Option<String> {
        let url = if reference.contains("://") {
            policy::url(reference).ok()?
        } else {
            let path = reference.strip_prefix('/').unwrap_or(reference);
            // Ampersands separate URL parameters in HLS. Keep path and
            // local-manifest validation unchanged.
            let (relative, query) = path.split_once('?').unwrap_or((path, ""));
            if path.len() > 2048 || !manifest::relative(relative)
                || query.contains(['\\', '#', '<', '>', '"', '\''])
                || query.chars().any(|ch| ch.is_control() || ch.is_whitespace())
            {
                return None;
            }
            source.join(reference).ok()?
        };
        let remote = endpoint.check_origin(url).ok()?;
        let mut routed = format!("{}/{}/{}{}", self.proxy, self.token, route, remote.path());
        if let Some(query) = remote.query() {
            routed.push('?');
            routed.push_str(query);
        }
        Some(routed)
    }

    async fn respond_local(
        &self,
        reply: &mut Reply<'_>,
        dir: Arc<local::Directory>,
        target: &str,
        method: Method,
        range: Option<&str>,
    ) -> Result<(), TaskError> {
        let name = local::decode_name(target).ok_or_else(local::invalid_path)?;
        let (mut asset, document) = tokio::task::spawn_blocking(move || {
            let mut asset = dir.asset(&name)?;
            let document = dir.document(&name, &mut asset)?;
            if document.is_none() {
                asset.verify_header()?;
            }
            Ok::<_, TaskError>((asset, document))
        })
        .await
        .map_err(|_| local::invalid_path())??;
        let size = asset.size;
        let ty = asset.content_type;
        if let Some(document) = document {
            reply.start(format!("HTTP/1.1 200 OK\r\nContent-Type: {ty}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", document.len()).as_bytes()).await?;
            if method != Method::HEAD {
                self.write_payload(reply.socket, &document).await?;
            }
            return Ok(());
        }
        let (start, length, status, content_range) = match range {
            None => (0, size, "200 OK", String::new()),
            Some(range) => {
                let Some((first, last)) = local_range(range, size) else {
                    return reply.start(format!("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{size}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await;
                };
                (
                    first,
                    last - first + 1,
                    "206 Partial Content",
                    format!("Content-Range: bytes {first}-{last}/{size}\r\n"),
                )
            }
        };
        reply.start(format!("HTTP/1.1 {status}\r\nContent-Type: {ty}\r\nContent-Length: {length}\r\nAccept-Ranges: bytes\r\n{content_range}Connection: close\r\n\r\n").as_bytes()).await?;
        if method == Method::HEAD || length == 0 {
            return Ok(());
        }
        asset.seek(start)?;
        let mut buffer = vec![0; 64 * 1024];
        let mut remaining = length;
        let mut tail = Vec::new();
        while remaining > 0 {
            let wanted = remaining.min(buffer.len() as u64) as usize;
            let read = tokio::task::spawn_blocking(move || {
                let count = asset.read(&mut buffer[..wanted])?;
                Ok::<_, TaskError>((asset, buffer, count))
            })
            .await
            .map_err(|_| local::invalid_path())??;
            (asset, buffer, _) = read;
            let count = read.2;
            if count == 0 {
                return Err(local::invalid_path());
            }
            let chunk = &buffer[..count];
            if ty == "video/mp4" {
                tail.extend_from_slice(&chunk[..count.min(7)]);
                if manifest::encrypted_iso_box(&tail) || manifest::encrypted_iso_box(chunk) {
                    return Err(manifest::protected());
                }
                tail.clear();
                tail.extend_from_slice(&chunk[count.saturating_sub(7)..]);
            }
            self.write_payload(reply.socket, chunk).await?;
            remaining -= count as u64;
        }
        Ok(())
    }

    async fn write_payload(
        &self,
        socket: &mut TcpStream,
        mut pending: &[u8],
    ) -> Result<(), TaskError> {
        while !pending.is_empty() {
            let wanted = pending.len().min(64 * 1024);
            let count = if let Some(limiter) = &self.limiter {
                limiter
                    .acquire(wanted, &self.cancel)
                    .await
                    .ok_or_else(process::cancelled)?
            } else {
                wanted
            };
            write(socket, &pending[..count]).await?;
            pending = &pending[count..];
        }
        Ok(())
    }
}

fn local_range(value: &str, size: u64) -> Option<(u64, u64)> {
    let (start, end) = value.strip_prefix("bytes=")?.split_once('-')?;
    let last = size.checked_sub(1)?;
    if start.is_empty() {
        let suffix = end.parse::<u64>().ok()?.min(size);
        return (suffix != 0).then_some((size - suffix, last));
    }
    let first = start.parse::<u64>().ok()?;
    let end = if end.is_empty() {
        last
    } else {
        end.parse::<u64>().ok()?.min(last)
    };
    (first <= end).then_some((first, end))
}

async fn response_headers(reply: &mut Reply<'_>, response: &Response) -> Result<(), TaskError> {
    let mut head = format!(
        "HTTP/1.1 {} Response\r\nConnection: close\r\n",
        response.status().as_u16()
    );
    for name in [
        header::CONTENT_TYPE,
        header::CONTENT_LENGTH,
        header::CONTENT_RANGE,
        header::ACCEPT_RANGES,
    ] {
        if let Some(value) = response
            .headers()
            .get(&name)
            .and_then(|value| value.to_str().ok())
        {
            if !value.contains(['\r', '\n']) {
                head.push_str(&format!("{}: {value}\r\n", name.as_str()));
            }
        }
    }
    head.push_str("\r\n");
    reply.start(head.as_bytes()).await
}

async fn write(socket: &mut TcpStream, bytes: &[u8]) -> Result<(), TaskError> {
    tokio::time::timeout(Duration::from_secs(30), socket.write_all(bytes))
        .await
        .map_err(|_| network())?
        .map_err(|_| policy::transient("media_client_closed", "媒体工具断开了当前连接"))
}

pub(super) async fn page_proxy(
    page: policy::Page,
    cancel: CancellationToken,
) -> Result<(String, JoinHandle<()>), TaskError> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|_| network())?;
    let proxy = format!("http://{}", listener.local_addr().map_err(|_| network())?);
    let task = tokio::spawn(async move {
        let mut clients = JoinSet::new();
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = clients.join_next(), if !clients.is_empty() => {},
                incoming = listener.accept() => {
                    let Ok((socket, _)) = incoming else { break };
                    if clients.len() < CONNECTIONS { clients.spawn(tunnel(socket, page)); }
                }
            }
        }
    });
    Ok((proxy, task))
}

async fn tunnel(mut local: TcpStream, page: policy::Page) -> Result<(), TaskError> {
    let head = headers(&mut local).await?;
    let mut first = head
        .lines()
        .next()
        .ok_or_else(blocked)?
        .split_ascii_whitespace();
    if first.next() != Some("CONNECT") {
        return Err(blocked());
    }
    let host = first
        .next()
        .and_then(|server| server.strip_suffix(":443"))
        .ok_or_else(blocked)?;
    let allowed = match page {
        policy::Page::Youtube => [
            "youtube.com",
            "www.youtube.com",
            "m.youtube.com",
            "youtu.be",
            "youtubei.googleapis.com",
        ]
        .contains(&host),
        policy::Page::Bilibili => {
            ["bilibili.com", "www.bilibili.com", "api.bilibili.com"].contains(&host)
        }
    };
    if !allowed {
        return Err(blocked());
    }
    let endpoints = resolve(host, 443, false).await?;
    let mut remote =
        tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(endpoints.as_slice()))
            .await
            .map_err(|_| network())?
            .map_err(|_| network())?;
    write(&mut local, b"HTTP/1.1 200 Connection Established\r\n\r\n").await?;
    tokio::io::copy_bidirectional(&mut local, &mut remote)
        .await
        .map_err(|_| network())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn extensionless_hls_retries_only_denied_children_on_the_same_origin() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let master = policy::url(&format!(
            "http://{}/master?format=hls&quality=low", listener.local_addr().unwrap()
        )).unwrap();
        let server = tokio::spawn(async move {
            for (path, status, body) in [
                ("/master?format=hls&quality=low", "200 OK",
                 "#EXTM3U\n#EXTINF:2,\npart.ts?quality=high&raw=1\n#EXTINF:2,\nopen.ts?raw=1&download=0\n#EXT-X-ENDLIST\n"),
                ("/part.ts?quality=high&raw=1", "403 Forbidden", ""),
                ("/part.ts?quality=high&raw=1&format=hls", "200 OK", "first"),
                ("/open.ts?raw=1&download=0", "200 OK", "second"),
            ] {
                let (mut client, _) = listener.accept().await.unwrap();
                let request = headers(&mut client).await.unwrap();
                assert_eq!(http_request(&request).unwrap().target, path);
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()
                );
                client.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        let gateway = Gateway::open(vec![master], None, CancellationToken::new()).await.unwrap();
        let client = Client::builder().no_proxy().timeout(Duration::from_secs(5)).build().unwrap();
        let response = client.get(&gateway.inputs[0]).send().await.unwrap();
        let playlist = String::from_utf8(response.bytes().await.unwrap().to_vec()).unwrap();
        assert!(!playlist.contains("format=hls"));
        let parts: Vec<_> = playlist.lines().filter(|line| line.starts_with("http://")).collect();
        assert_eq!(parts.len(), 2);
        for (part, expected) in parts.into_iter().zip(["first", "second"]) {
            let response = client.get(part).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.bytes().await.unwrap().as_ref(), expected.as_bytes());
        }
        tokio::time::timeout(Duration::from_secs(2), server).await.unwrap().unwrap();
        assert!(gateway.error().is_none());
    }

    #[test]
    fn hls_query_retry_keeps_child_keys_and_parent_encoding() {
        let target = Url::parse("https://example.com/variant?%74oken=child").unwrap();
        let retry = with_hls_query(target.clone(), "sig=a%2Bb&sig=c+d&flag&token=parent").unwrap();
        assert_eq!(
            retry.as_str(),
            "https://example.com/variant?%74oken=child&sig=a%2Bb&sig=c+d&flag"
        );
        assert!(with_hls_query(target, "token=parent").is_none());
    }

    #[test]
    fn extensionless_hls_routes_keep_parent_queries_separate_and_block_other_origins() {
        let master = policy::url("https://example.com/hls/master?download=1").unwrap();
        let other = policy::url("https://example.com/hls/other?download=0").unwrap();
        let state = State {
            endpoints: vec![Endpoint::Remote(Remote {
                url: master.clone(),
                client: Client::new(),
                hls_queries: Mutex::new(Vec::new()),
            })],
            token: "test".into(),
            proxy: "http://127.0.0.1:1234".into(),
            error: Mutex::new(None),
            live: vec![AtomicBool::new(false)],
            limiter: None,
            cancel: CancellationToken::new(),
        };
        let Endpoint::Remote(remote) = &state.endpoints[0] else {
            unreachable!()
        };
        assert_eq!(remote.hls_query_id(&master).unwrap(), Some(0));
        assert_eq!(remote.hls_query_id(&other).unwrap(), Some(1));
        assert_eq!(remote.hls_query_id(&master).unwrap(), Some(0));
        assert_eq!(
            state.hls_reference(remote, &master, "0-0", "variant?raw=1"),
            Some("http://127.0.0.1:1234/test/0-0/hls/variant?raw=1".into())
        );
        assert!(
            state
                .hls_reference(remote, &master, "0-0", "variant?raw=1&signature=fixture")
                .is_none()
        );
        assert!(
            state
                .hls_reference(remote, &master, "0-0", "https://other.example/variant")
                .is_none()
        );
        assert!(
            state
                .hls_reference(remote, &master, "0-0", "http://example.com/variant")
                .is_none()
        );
    }
}
