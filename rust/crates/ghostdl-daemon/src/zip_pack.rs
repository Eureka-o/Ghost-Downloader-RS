// SPDX-License-Identifier: GPL-3.0-only

//! Range-only listings and extraction of individual remote ZIP entries.

mod extract;
mod format;
mod remote;

use crate::engine::TaskRunContext;
use crate::http::HttpClients;
use ghostdl_core::task::{CatalogItem, TaskError};
use std::collections::BTreeMap;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub async fn list(
    clients: &HttpClients,
    raw: &str,
    headers: &BTreeMap<String, String>,
) -> Result<Vec<CatalogItem>, TaskError> {
    let result = tokio::time::timeout(Duration::from_secs(45), async {
        let source =
            remote::Archive::open(clients, raw, headers, CancellationToken::new(), None).await?;
        let entries = source.directory().await?;
        Ok(entries
            .into_iter()
            .map(|entry| CatalogItem {
                url: raw.trim().to_owned(),
                relative_path: entry.name,
                size: Some(entry.size),
                sha256: None,
                padding: false,
                torrent_root: None,
            })
            .collect())
    })
    .await;
    result.map_err(|_| TaskError::retryable("zip_timeout", "读取 ZIP 文件列表超时", None))?
}

pub async fn run(ctx: TaskRunContext) {
    extract::run(ctx).await;
}

fn invalid() -> TaskError {
    TaskError::permanent("zip_format", "ZIP 目录、文件头或数据区间无效", None)
}

fn limit() -> TaskError {
    TaskError::permanent("zip_limit", "ZIP 目录、文件大小或压缩比超过安全上限", None)
}

fn unsafe_path() -> TaskError {
    TaskError::permanent(
        "zip_path",
        "ZIP 包含不安全的文件路径、冲突条目或特殊文件",
        None,
    )
}

fn changed() -> TaskError {
    TaskError::permanent(
        "zip_changed",
        "ZIP 已改变或已保存的条目数据不一致，请重新下载",
        None,
    )
}

fn cancelled() -> TaskError {
    TaskError::retryable("zip_cancelled", "ZIP 下载已暂停", None)
}
