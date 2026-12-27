// SPDX-License-Identifier: GPL-3.0-only

use super::{PublisherTrust, UpgradeError, disk::PinnedFile, release, trust};
use bytes::Bytes;
use reqwest::header::{
    ACCEPT, ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, HeaderMap, LOCATION,
};
use reqwest::{Client, StatusCode};
use std::future::Future;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use url::Url;

const MAX_HOPS: usize = 3;

pub(super) enum Transport {
    Live(Client),
    #[cfg(test)]
    Mock(MockTransport),
}

impl Transport {
    pub(super) fn live() -> Result<Self, UpgradeError> {
        // The system-proxy feature is enabled in the daemon's reqwest dependency.
        Client::builder()
            .tls_backend_native()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(15))
            .pool_max_idle_per_host(0)
            .user_agent(concat!("GhostDownloaderRS-upgrade/", env!("CARGO_PKG_VERSION")))
            .build()
            .map(Self::Live)
            .map_err(request_error)
    }

    async fn get(&self, url: &Url, accept: &'static str) -> Result<Response, UpgradeError> {
        match self {
            Self::Live(client) => {
                let mut request = client
                    .get(url.clone())
                    .header(ACCEPT, accept)
                    .header(ACCEPT_ENCODING, "identity");
                if url.host_str() == Some("api.github.com") {
                    request = request.header("X-GitHub-Api-Version", "2022-11-28");
                }
                let response = request.send().await.map_err(request_error)?;
                Ok(Response {
                    status: response.status(),
                    headers: response.headers().clone(),
                    body: Body::Live(response),
                })
            }
            #[cfg(test)]
            Self::Mock(mock) => {
                let mut replies = mock.replies.lock().unwrap();
                let reply = replies.pop_front().expect("unexpected request to the mock");
                assert_eq!(url.as_str(), reply.url);
                Ok(Response {
                    status: reply.status,
                    headers: reply.headers,
                    body: Body::Mock(reply.chunks),
                })
            }
        }
    }

    pub(super) fn publisher(&self) -> impl FnOnce(&PinnedFile) -> PublisherTrust + Send + use<> {
        let mocked = match self {
            Self::Live(_) => None,
            #[cfg(test)]
            Self::Mock(mock) => Some(mock.publisher),
        };
        move |file| mocked.unwrap_or_else(|| trust::publisher(file))
    }
}

fn request_error(error: reqwest::Error) -> UpgradeError {
    if error.is_timeout() {
        UpgradeError::Timeout
    } else {
        UpgradeError::Network
    }
}

struct Response {
    status: StatusCode,
    headers: HeaderMap,
    body: Body,
}

pub(super) enum Body {
    Live(reqwest::Response),
    #[cfg(test)]
    Mock(std::collections::VecDeque<MockChunk>),
}

impl Body {
    pub(super) async fn chunk(&mut self) -> Result<Option<Bytes>, UpgradeError> {
        match self {
            Self::Live(response) => response.chunk().await.map_err(request_error),
            #[cfg(test)]
            Self::Mock(chunks) => match chunks.pop_front() {
                Some(MockChunk::Data(bytes)) => Ok(Some(bytes)),
                Some(MockChunk::Stall) => std::future::pending().await,
                Some(MockChunk::Error) => Err(UpgradeError::Network),
                None => Ok(None),
            },
        }
    }
}

pub(super) async fn bounded<T>(
    cancel: &CancellationToken,
    timeout: Duration,
    operation: impl Future<Output = Result<T, UpgradeError>>,
) -> Result<T, UpgradeError> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(UpgradeError::Cancelled),
        result = tokio::time::timeout(timeout, operation) => {
            result.map_err(|_| UpgradeError::Timeout)?
        }
    }
}

pub(super) async fn release_metadata(transport: &Transport) -> Result<Vec<u8>, UpgradeError> {
    let url = Url::parse(release::LATEST).map_err(|_| UpgradeError::InvalidRelease)?;
    let response = transport.get(&url, "application/vnd.github+json").await?;
    if redirect(response.status) {
        return Err(UpgradeError::InvalidRedirect);
    }
    let body = validate_body(response, release::RELEASE_LIMIT, None)?;
    collect(body, release::RELEASE_LIMIT).await
}

pub(super) async fn checksums(
    transport: &Transport,
    checksums: &release::Asset,
) -> Result<Vec<u8>, UpgradeError> {
    let body = asset(transport, checksums).await?;
    collect(body, checksums.size).await
}

pub(super) async fn asset(
    transport: &Transport,
    asset: &release::Asset,
) -> Result<Body, UpgradeError> {
    let mut url = asset.url.clone();
    for hop in 0..=MAX_HOPS {
        let response = transport.get(&url, "application/octet-stream").await?;
        if !redirect(response.status) {
            return validate_body(response, asset.size, Some(asset.size));
        }
        if hop == MAX_HOPS {
            return Err(UpgradeError::InvalidRedirect);
        }
        let raw = single(&response.headers, LOCATION).ok_or(UpgradeError::InvalidRedirect)?;
        url = cdn(raw)?;
    }
    Err(UpgradeError::InvalidRedirect)
}

fn redirect(code: StatusCode) -> bool {
    matches!(code.as_u16(), 301 | 302 | 303 | 307 | 308)
}

fn single(headers: &HeaderMap, name: reqwest::header::HeaderName) -> Option<&str> {
    let mut values = headers.get_all(name).iter();
    let first = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(first)
}

fn cdn(raw: &str) -> Result<Url, UpgradeError> {
    if raw.len() > 8192
        || raw
            .bytes()
            .any(|b| b.is_ascii_control() || b == b' ' || b == b'\\')
    {
        return Err(UpgradeError::InvalidRedirect);
    }
    let url = Url::parse(raw).map_err(|_| UpgradeError::InvalidRedirect)?;
    let official_path = match url.host_str() {
        Some("release-assets.githubusercontent.com") => {
            url.path().starts_with("/github-production-release-asset/")
        }
        Some("objects.githubusercontent.com") => url
            .path()
            .starts_with("/github-production-release-asset-2e65be/"),
        _ => false,
    };
    if url.scheme() != "https"
        || url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || !official_path
    {
        return Err(UpgradeError::InvalidRedirect);
    }
    Ok(url)
}

fn validate_body(
    response: Response,
    limit: u64,
    expected: Option<u64>,
) -> Result<Body, UpgradeError> {
    if response.status != StatusCode::OK || response.headers.contains_key(CONTENT_RANGE) {
        return Err(UpgradeError::Network);
    }
    if response.headers.contains_key(CONTENT_ENCODING)
        && !single(&response.headers, CONTENT_ENCODING)
            .is_some_and(|v| v.eq_ignore_ascii_case("identity"))
    {
        return Err(UpgradeError::Network);
    }
    if response.headers.contains_key(CONTENT_LENGTH) {
        let length: u64 = single(&response.headers, CONTENT_LENGTH)
            .and_then(|v| v.parse().ok())
            .ok_or(UpgradeError::Size)?;
        if length > limit || expected.is_some_and(|size| size != length) {
            return Err(UpgradeError::Size);
        }
    }
    Ok(response.body)
}

async fn collect(mut body: Body, limit: u64) -> Result<Vec<u8>, UpgradeError> {
    let mut out = Vec::new();
    while let Some(bytes) = body.chunk().await? {
        if out.len() as u64 + bytes.len() as u64 > limit {
            return Err(UpgradeError::Size);
        }
        out.extend_from_slice(&bytes);
    }
    Ok(out)
}

#[cfg(test)]
pub(super) struct MockTransport {
    pub(super) replies: std::sync::Mutex<std::collections::VecDeque<MockReply>>,
    pub(super) publisher: PublisherTrust,
}

#[cfg(test)]
pub(super) struct MockReply {
    pub(super) url: String,
    pub(super) status: StatusCode,
    pub(super) headers: HeaderMap,
    pub(super) chunks: std::collections::VecDeque<MockChunk>,
}

#[cfg(test)]
pub(super) enum MockChunk {
    Data(Bytes),
    Stall,
    Error,
}
