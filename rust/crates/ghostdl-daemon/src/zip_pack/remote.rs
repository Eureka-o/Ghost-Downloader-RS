use super::format::{self, END_BYTES, Entry, LOCAL_BYTES, LOCATOR_BYTES, Local, ZIP64_END_BYTES};
use super::{cancelled, changed, invalid};
use crate::engine::GlobalLimiter;
use crate::http::{
    ContentRange, CredentialPolicy, HttpClients, build_hop_headers, header_str,
    is_identity_encoding, parse_content_length, parse_content_range, parse_http_url,
    parse_strong_etag,
};
use ghostdl_core::task::{EntityValidator, TaskError};
use reqwest::{Client, StatusCode};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use url::Url;

const MAX_TAIL: usize = 65_535 + END_BYTES + LOCATOR_BYTES;
const HEADER_TIMEOUT: Duration = Duration::from_secs(12);
const CHUNK_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) struct Archive {
    source: Source,
    version: Version,
}

struct Source {
    client: Client,
    url: Url,
    headers: BTreeMap<String, String>,
    cancel: CancellationToken,
    limiter: Option<Arc<GlobalLimiter>>,
}

struct Version {
    size: u64,
    validators: EntityValidator,
}

impl Archive {
    pub async fn open(
        clients: &HttpClients,
        raw: &str,
        headers: &BTreeMap<String, String>,
        cancel: CancellationToken,
        limiter: Option<Arc<GlobalLimiter>>,
    ) -> Result<Self, TaskError> {
        let url = parse_http_url(raw)
            .map_err(|_| TaskError::permanent("zip_url", "ZIP 下载地址无效", None))?;
        if url.host_str().is_none() || url.as_str().len() > 8192 {
            return Err(TaskError::permanent("zip_url", "ZIP 下载地址无效", None));
        }
        let mut url = url;
        url.set_fragment(None);
        let source = Source {
            client: clients.client_for_direct().clone(),
            url,
            headers: headers.clone(),
            cancel,
            limiter,
        };
        let (_, version) = source.read(0, 1, None).await?;
        if version.size < END_BYTES as u64 {
            return Err(invalid());
        }
        Ok(Self { source, version })
    }

    pub fn url(&self) -> &str {
        self.source.url.as_str()
    }

    pub fn validators(&self) -> &EntityValidator {
        &self.version.validators
    }

    pub async fn directory(&self) -> Result<Vec<Entry>, TaskError> {
        // The common case has no archive comment. Start with just the end record
        // and possible ZIP64 locator, then expand the search only if necessary.
        let length = self.version.size.min((END_BYTES + LOCATOR_BYTES) as u64) as usize;
        let mut tail_start = self.version.size - length as u64;
        let mut tail = self.read(tail_start, length).await?;
        let end = match format::end_record(&tail, tail_start)? {
            Some(end) => end,
            _ => {
                let expanded_start = self.version.size.saturating_sub(MAX_TAIL as u64);
                if expanded_start == tail_start {
                    return Err(invalid());
                }
                let mut prefix = self
                    .read(expanded_start, (tail_start - expanded_start) as usize)
                    .await?;
                prefix.extend_from_slice(&tail);
                tail = prefix;
                tail_start = expanded_start;
                format::end_record(&tail, tail_start)?.ok_or_else(invalid)?
            }
        };
        let zip64 = if let Some(position) = end.zip64_offset {
            Some(
                self.read_or_tail(position, ZIP64_END_BYTES, tail_start, &tail)
                    .await?,
            )
        } else {
            None
        };
        let central = end.central(zip64.as_deref())?;
        let data = self
            .read_or_tail(central.start, central.bytes, tail_start, &tail)
            .await?;
        format::entries(&data, central)
    }

    async fn read_or_tail(
        &self,
        offset: u64,
        bytes: usize,
        tail_start: u64,
        tail: &[u8],
    ) -> Result<Vec<u8>, TaskError> {
        let Some(end) = offset.checked_add(bytes as u64) else {
            return Err(invalid());
        };
        if offset >= tail_start && end <= self.version.size {
            return Ok(tail[(offset - tail_start) as usize..(end - tail_start) as usize].to_vec());
        }
        // Reuse metadata already covered by the tail request instead of fetching it twice.
        if offset < tail_start && end > tail_start && end <= self.version.size {
            let mut prefix = self.read(offset, (tail_start - offset) as usize).await?;
            prefix.extend_from_slice(&tail[..(end - tail_start) as usize]);
            return Ok(prefix);
        }
        self.read(offset, bytes).await
    }

    pub async fn local(&self, entry: &Entry) -> Result<Local, TaskError> {
        let head = self.read(entry.offset, LOCAL_BYTES).await?;
        let length = entry.local_tail_length(&head)?;
        let offset = entry
            .offset
            .checked_add(LOCAL_BYTES as u64)
            .ok_or_else(invalid)?;
        if offset
            .checked_add(length as u64)
            .is_none_or(|end| end > entry.bound)
        {
            return Err(invalid());
        }
        let tail = self.read(offset, length).await?;
        let local = entry.local(&head, &tail)?;
        if local.descriptor {
            let maximum = if local.zip64 { 24 } else { 16 };
            let descriptor = self
                .read(local.end, (entry.bound - local.end).min(maximum) as usize)
                .await?;
            entry.verify_descriptor(&descriptor, local.zip64)?;
        }
        Ok(local)
    }

    pub async fn read(&self, start: u64, bytes: usize) -> Result<Vec<u8>, TaskError> {
        if bytes == 0 {
            return Ok(Vec::new());
        }
        self.source
            .read(start, bytes, Some(&self.version))
            .await
            .map(|(bytes, _)| bytes)
    }
}

impl Source {
    async fn read(
        &self,
        start: u64,
        bytes: usize,
        expected: Option<&Version>,
    ) -> Result<(Vec<u8>, Version), TaskError> {
        let end = start.checked_add(bytes as u64).ok_or_else(invalid)?;
        if bytes == 0 || expected.is_some_and(|expected| end > expected.size) {
            return Err(invalid());
        }
        let range = format!("bytes={start}-{}", end - 1);
        let mut extra = vec![("range", range.as_str()), ("accept-encoding", "identity")];
        let condition = expected.and_then(|version| {
            version
                .validators
                .strong_etag
                .as_deref()
                .or(version.validators.last_modified.as_deref())
        });
        if let Some(value) = condition {
            extra.push(("if-range", value));
        }
        // Source::url is the initial authorized URL and remains fixed for all ranges.
        let policy = CredentialPolicy::OriginalOriginOnly(self.url.origin());
        let headers = build_hop_headers(&self.headers, &self.url, &self.url, &policy, &extra);
        let request = self.client.get(self.url.clone()).headers(headers).send();
        let mut response = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Err(cancelled()),
            result = tokio::time::timeout(HEADER_TIMEOUT, request) => {
                result.map_err(|_| network())?.map_err(|_| network())?
            }
        };
        let status = response.status();
        // HttpClients disables automatic redirects. A ZIP range request never moves to another address.
        if response.url() != &self.url || status.is_redirection() {
            return Err(TaskError::permanent(
                "zip_redirect",
                "ZIP 分段入口发生了重定向，请使用原文件的直接地址",
                Some(status.as_u16()),
            ));
        }
        if status != StatusCode::PARTIAL_CONTENT {
            if status == StatusCode::OK && condition.is_some() {
                return Err(changed());
            }
            if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
                return Err(TaskError::retryable(
                    "zip_http",
                    "ZIP 分段请求暂不可用",
                    Some(status.as_u16()),
                ));
            }
            return Err(TaskError::permanent(
                "zip_range",
                "服务器未提供可验证的 ZIP 字节区间",
                Some(status.as_u16()),
            ));
        }
        let fields = response.headers();
        if fields.get_all("content-range").iter().count() != 1
            || fields.get_all("content-encoding").iter().count() > 1
            || fields.contains_key("content-encoding")
                && header_str(fields, "content-encoding").is_none()
            || fields.contains_key("content-length")
                && parse_content_length(fields) != Some(bytes as u64)
        {
            return Err(invalid());
        }
        let Some(ContentRange::Satisfied {
            first,
            last,
            total: Some(size),
        }) = header_str(fields, "content-range").and_then(parse_content_range)
        else {
            return Err(invalid());
        };
        if first != start || last != end - 1 || !is_identity_encoding(fields) {
            return Err(invalid());
        }
        let validators = EntityValidator {
            strong_etag: parse_strong_etag(fields).filter(|value| {
                value.len() <= 512 && value.starts_with('"') && value.ends_with('"')
            }),
            last_modified: header_str(fields, "last-modified")
                .filter(|value| value.len() <= 128)
                .map(str::to_owned),
        };
        if let Some(expected) = expected {
            if size != expected.size || conflicting(&expected.validators, &validators) {
                return Err(changed());
            }
        }
        let mut data = Vec::new();
        loop {
            let chunk = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return Err(cancelled()),
                result = tokio::time::timeout(CHUNK_TIMEOUT, response.chunk()) => {
                    result.map_err(|_| network())?.map_err(|_| network())?
                }
            };
            let Some(chunk) = chunk else { break };
            if chunk.len() > bytes - data.len() {
                return Err(invalid());
            }
            if let Some(limiter) = &self.limiter {
                let mut left = chunk.len();
                while left > 0 {
                    left -= limiter
                        .acquire(left.min(64 * 1024), &self.cancel)
                        .await
                        .ok_or_else(cancelled)?;
                }
            }
            data.extend_from_slice(&chunk);
        }
        if data.len() != bytes {
            return Err(network());
        }
        Ok((data, Version { size, validators }))
    }
}

fn conflicting(expected: &EntityValidator, actual: &EntityValidator) -> bool {
    expected
        .strong_etag
        .as_ref()
        .zip(actual.strong_etag.as_ref())
        .is_some_and(|(a, b)| a != b)
        || expected
            .last_modified
            .as_ref()
            .zip(actual.last_modified.as_ref())
            .is_some_and(|(a, b)| a != b)
}

fn network() -> TaskError {
    TaskError::retryable("zip_network", "ZIP 分段读取中断或超时", None)
}
