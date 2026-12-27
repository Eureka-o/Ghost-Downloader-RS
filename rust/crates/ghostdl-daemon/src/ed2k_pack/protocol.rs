// SPDX-License-Identifier: GPL-3.0-only

use super::Ed2kConfig;
use ghostdl_core::task::TaskError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub(super) const RUN: u32 = 1;

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(super) enum Command<'a> {
    Hello {
        protocol: u8,
        #[serde(rename = "dataFolder")]
        data_folder: &'a Path,
        #[serde(flatten)]
        settings: WireSettings<'a>,
    },
    Update {
        #[serde(flatten)]
        settings: WireSettings<'a>,
    },
    Run {
        run: u32,
        mode: &'static str,
        link: &'a str,
        file: &'a Path,
    },
    Stop {
        run: u32,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WireSettings<'a> {
    settings: Settings<'a>,
    rate_limits: Limits,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Settings<'a> {
    port: u16,
    enable_kad: bool,
    enable_upnp: bool,
    server_lists: &'a [PathBuf],
    node_lists: &'a [PathBuf],
    trace_file: &'static str,
    proxy: &'static str,
}

#[derive(Serialize)]
struct Limits {
    download: u64,
    upload: u64,
}

impl<'a> WireSettings<'a> {
    pub(super) fn new(config: &'a Ed2kConfig, download: u64) -> Self {
        Self {
            settings: Settings {
                port: config.listen_port,
                enable_kad: config.enable_kad,
                enable_upnp: config.enable_upnp,
                server_lists: &config.server_lists,
                node_lists: &config.node_lists,
                trace_file: "",
                proxy: "",
            },
            rate_limits: Limits {
                download,
                upload: config.upload_limit_bps,
            },
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(super) enum Message {
    Ready {
        version: String,
    },
    Failed {
        error: RemoteError,
    },
    Progress {
        run: u32,
        hash: String,
        size: u64,
        received: u64,
        #[serde(rename = "downloadRate")]
        download_rate: u64,
    },
    Ended {
        run: u32,
        error: Value,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
pub(super) struct RemoteError {
    code: String,
}

impl RemoteError {
    pub(super) fn task_error(&self) -> TaskError {
        let (code, message, retryable) = match self.code.as_str() {
            "INVALID_LINK" => ("ed2k_invalid_link", "Kelpie 拒绝了 eD2k 文件链接", false),
            "OUTPUT_EXISTS" => ("ed2k_output_exists", "eD2k 临时文件已存在或被占用", false),
            "TRANSFER_BUSY" => ("ed2k_transfer_busy", "Kelpie 正在处理该传输", true),
            "DISK_FULL" => ("ed2k_disk_full", "eD2k 下载目标的磁盘空间不足", false),
            "FILE_ERROR" => ("ed2k_file_error", "Kelpie 无法使用下载文件", false),
            "OUTDATED" => ("ed2k_outdated", "Kelpie 版本低于 0.2.0", false),
            "START_FAILED" => ("ed2k_start_failed", "Kelpie 初始化失败", true),
            "ENGINE_EXITED" => ("ed2k_engine_exited", "Kelpie 已意外退出", true),
            _ => ("ed2k_engine_error", "Kelpie 报告了传输错误", true),
        };
        // Backend messages can contain local paths, links and peer addresses.
        if retryable {
            TaskError::retryable(code, message, None)
        } else {
            TaskError::permanent(code, message, None)
        }
    }
}

pub(super) fn ended(error: Value) -> Result<(), TaskError> {
    if error.is_null() {
        return Ok(());
    }
    let error: RemoteError = serde_json::from_value(error).map_err(|_| protocol_error())?;
    Err(error.task_error())
}

pub(super) fn check_version(version: &str) -> Result<(), TaskError> {
    let version = version.strip_prefix('v').unwrap_or(version);
    let numeric = version
        .split(['-', '+'])
        .next()
        .ok_or_else(protocol_error)?;
    let mut parts = numeric.split('.');
    let [Some(a), Some(b), Some(c)] = std::array::from_fn(|_| {
        parts
            .next()
            .filter(|part| !part.is_empty() && part.bytes().all(|digit| digit.is_ascii_digit()))
            .and_then(|part| part.parse::<u32>().ok())
    }) else {
        return Err(protocol_error());
    };
    if parts.next().is_some() {
        return Err(protocol_error());
    }
    if (a, b, c) < (0, 2, 0) {
        return Err(TaskError::permanent(
            "ed2k_outdated",
            "Kelpie 版本低于 0.2.0",
            None,
        ));
    }
    Ok(())
}

pub(super) fn protocol_error() -> TaskError {
    TaskError::permanent("ed2k_protocol", "Kelpie 返回了无效的控制消息", None)
}

pub(super) fn engine_exited() -> TaskError {
    TaskError::retryable("ed2k_engine_exited", "Kelpie 已意外退出", None)
}
