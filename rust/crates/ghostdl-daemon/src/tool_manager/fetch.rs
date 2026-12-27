// SPDX-License-Identifier: GPL-3.0-only

use super::{Job, ToolId, ToolPhase, cancelled, catalog, disk, error, worker_error};
use crate::http::{self, CredentialPolicy, HttpClients};
use ghostdl_core::{config::ProxyConfig, task::TaskError};
use reqwest::{Client, Response, StatusCode, header};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, io::Write, sync::Arc, time::Duration};
use url::Url;

const MAX_REDIRECTS: usize = 4;
const META_TIMEOUT: Duration = Duration::from_secs(25);
const ASSET_TIMEOUT: Duration = Duration::from_secs(600);

pub(super) enum Source {
    Official,
    #[cfg(test)]
    Fixture {
        tool: ToolId,
        asset: catalog::Asset,
    },
}

pub(super) fn client(proxy: &ProxyConfig) -> Result<Client, TaskError> {
    let clients =
        HttpClients::build(proxy).map_err(|_| error("tool_http_client", "无法创建组件下载连接"))?;
    Ok(clients.client_for_direct().clone())
}

impl Source {
    pub(super) async fn resolve(
        &self,
        client: &Client,
        tool: ToolId,
        update: bool,
        job: &Job,
    ) -> Result<catalog::Asset, TaskError> {
        job.check()?;
        match self {
            #[cfg(test)]
            Self::Fixture {
                tool: expected,
                asset,
            } if *expected == tool => Ok(asset.clone()),
            #[cfg(test)]
            Self::Fixture { .. } => Err(error("tool_fixture", "组件夹具与请求不一致")),
            Self::Official if !update => Ok(catalog::pinned(tool)),
            Self::Official => {
                let url = catalog::updates(tool);
                let mut response = send(client, &url, META_TIMEOUT, true, job).await?;
                let _ = expect_response(&response, catalog::MAX_METADATA, None)?;
                let mut buffer = Vec::new();
                while let Some(chunk) = next(&mut response, job).await? {
                    if chunk.len() as u64 + buffer.len() as u64 > catalog::MAX_METADATA {
                        return Err(error("tool_release_size", "官方发布元数据超出大小限制"));
                    }
                    buffer.extend_from_slice(&chunk);
                }
                catalog::resolve(tool, &buffer)
            }
        }
    }

    pub(super) async fn download(
        &self,
        client: &Client,
        asset: &catalog::Asset,
        stage: Arc<disk::Stage>,
        job: Arc<Job>,
    ) -> Result<std::fs::File, TaskError> {
        self.validate_url(&asset.url, &asset.url)?;
        let mut response = self.open_asset(client, &asset.url, &job).await?;
        let length = expect_response(&response, catalog::MAX_ASSET, asset.bytes)?;
        job.phase(ToolPhase::Downloading, length);
        let digest = asset.sha256.clone();
        let writer_job = job.clone();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<bytes::Bytes>(4);
        let writer = tokio::task::spawn_blocking(move || -> Result<std::fs::File, TaskError> {
            let mut file = stage.create(disk::ASSET)?;
            let mut sha = Sha256::new();
            let mut written = 0;
            while let Some(chunk) = rx.blocking_recv() {
                writer_job.check()?;
                written += chunk.len() as u64;
                file.write_all(&chunk).map_err(disk::io_error)?;
                sha.update(&chunk);
                writer_job.progress(written);
            }
            writer_job.check()?;
            if written == 0 || length.is_some_and(|length| length != written) {
                return Err(size_error());
            }
            writer_job.phase(ToolPhase::Verifying, Some(written));
            if catalog::hex(&sha.finalize()) != digest {
                return Err(error("tool_sha256", "下载文件的 SHA-256 与可信摘要不一致"));
            }
            file.sync_all().map_err(disk::io_error)?;
            writer_job.progress(written);
            Ok(file)
        });
        let streamed = async {
            let mut received = 0u64;
            loop {
                let chunk = tokio::select! {
                    biased;
                    v = next(&mut response, &job) => v?,
                    _ = tx.closed() => break,
                };
                let Some(chunk) = chunk else { break };
                received = received.saturating_add(chunk.len() as u64);
                if received > catalog::MAX_ASSET || length.is_some_and(|len| received > len) {
                    return Err(size_error());
                }
                tokio::select! {
                    biased;
                    _ = job.cancel.cancelled() => return Err(cancelled()),
                    value = tx.send(chunk) => if value.is_err() { break },
                }
            }
            Ok(())
        }
        .await;
        drop(tx);
        let saved = writer.await.map_err(|_| worker_error())?;
        streamed?;
        saved
    }

    async fn open_asset(
        &self,
        client: &Client,
        initial: &Url,
        job: &Job,
    ) -> Result<Response, TaskError> {
        let mut current = initial.clone();
        for hop in 0..=MAX_REDIRECTS {
            self.validate_url(initial, &current)?;
            let response = send(client, &current, ASSET_TIMEOUT, false, job).await?;
            if !matches!(
                response.status(),
                StatusCode::MOVED_PERMANENTLY
                    | StatusCode::FOUND
                    | StatusCode::SEE_OTHER
                    | StatusCode::TEMPORARY_REDIRECT
                    | StatusCode::PERMANENT_REDIRECT
            ) {
                return Ok(response);
            }
            let location =
                http::header_str(response.headers(), "location").ok_or_else(redirect_error)?;
            if hop == MAX_REDIRECTS {
                return Err(redirect_error());
            }
            current = current.join(location).map_err(|_| redirect_error())?;
        }
        Err(redirect_error())
    }

    pub(super) fn validate_url(&self, initial: &Url, target: &Url) -> Result<(), TaskError> {
        if !target.username().is_empty()
            || target.password().is_some()
            || target.fragment().is_some()
        {
            return Err(redirect_error());
        }
        match self {
            Self::Official if allowed_official(initial, target) => Ok(()),
            #[cfg(test)]
            Self::Fixture { .. }
                if initial.scheme() == "http"
                    && initial.host_str() == Some("127.0.0.1")
                    && initial.port().is_some()
                    && initial.origin() == target.origin() =>
            {
                Ok(())
            }
            _ => Err(redirect_error()),
        }
    }
}

fn allowed_official(initial: &Url, target: &Url) -> bool {
    if target.scheme() != "https" || target.port_or_known_default() != Some(443) {
        return false;
    }
    match target.host_str() {
        Some("github.com") => target == initial && target.query().is_none(),
        Some(
            "release-assets.githubusercontent.com"
            | "objects.githubusercontent.com"
            | "github-releases.githubusercontent.com",
        ) => {
            target
                .path()
                .starts_with("/github-production-release-asset/")
                || target
                    .path()
                    .starts_with("/github-production-release-asset-2e65be/")
        }
        _ => false,
    }
}

async fn send(
    client: &Client,
    url: &Url,
    deadline: Duration,
    metadata: bool,
    job: &Job,
) -> Result<Response, TaskError> {
    let extra: &[(&str, &str)] = if metadata {
        &[
            ("accept-encoding", "identity"),
            ("accept", "application/vnd.github+json"),
            ("x-github-api-version", "2022-11-28"),
        ]
    } else {
        &[("accept-encoding", "identity")]
    };
    let headers = http::build_hop_headers(
        &BTreeMap::new(),
        url,
        url,
        &CredentialPolicy::Anonymous,
        extra,
    );
    let request = client.get(url.clone()).headers(headers).timeout(deadline);
    tokio::select! {
        biased;
        _ = job.cancel.cancelled() => Err(cancelled()),
        response = request.send() => response.map_err(http::classify_reqwest_error),
    }
}

async fn next(response: &mut Response, job: &Job) -> Result<Option<bytes::Bytes>, TaskError> {
    tokio::select! {
        biased;
        _ = job.cancel.cancelled() => Err(cancelled()),
        chunk = response.chunk() => chunk.map_err(http::classify_reqwest_error),
    }
}

fn expect_response(
    response: &Response,
    max: u64,
    expected: Option<u64>,
) -> Result<Option<u64>, TaskError> {
    if response.status() != StatusCode::OK {
        return Err(http::classify_http_status(
            response.status(),
            response.headers(),
        ));
    }
    if !http::is_identity_encoding(response.headers())
        || response.headers().contains_key(header::CONTENT_RANGE)
    {
        return Err(error(
            "tool_http_encoding",
            "组件服务器返回了不支持的编码或范围",
        ));
    }
    let length = http::parse_content_length(response.headers());
    if response.headers().contains_key(header::CONTENT_LENGTH) && length.is_none() {
        return Err(size_error());
    }
    if length.is_some_and(|n| n == 0 || n > max)
        || length
            .zip(expected)
            .is_some_and(|(actual, required)| actual != required)
    {
        return Err(size_error());
    }
    Ok(expected.or(length))
}

fn size_error() -> TaskError {
    error("tool_asset_size", "组件下载大小与发布信息不符或超出限制")
}

fn redirect_error() -> TaskError {
    error("tool_redirect", "拒绝组件发布源以外的重定向")
}
