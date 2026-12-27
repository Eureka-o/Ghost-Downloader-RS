// SPDX-License-Identifier: GPL-3.0-only
//! Messages shared by the native tool manager and the settings page.
use crate::task::TaskError;
use serde::{Serialize,Deserialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolId {
    Ffmpeg,
    #[serde(rename = "yt-dlp")]
    YtDlp,
    Aria2c,
    Kelpie,
    Deno,
}

impl ToolId {
    pub const ALL: [Self; 5] = [
        Self::Ffmpeg,
        Self::YtDlp,
        Self::Aria2c,
        Self::Kelpie,
        Self::Deno,
    ];

    pub const fn key(self) -> &'static str {
        match self {
            Self::Ffmpeg => "ffmpeg",
            Self::YtDlp => "yt-dlp",
            Self::Aria2c => "aria2c",
            Self::Kelpie => "kelpie",
            Self::Deno => "deno",
        }
    }

    pub const fn files(self) -> &'static [&'static str] {
        match self {
            Self::Ffmpeg => &["ffmpeg.exe", "ffprobe.exe"],
            Self::YtDlp => &["yt-dlp.exe"],
            Self::Aria2c => &["aria2c.exe"],
            Self::Kelpie => &["kelpie.exe"],
            Self::Deno => &["deno.exe"],
        }
    }

    pub const fn slot(self) -> usize {
        match self {
            Self::Ffmpeg => 0,
            Self::YtDlp => 1,
            Self::Aria2c => 2,
            Self::Kelpie => 3,
            Self::Deno => 4,
        }
    }
}

/// Construct Import only after the user confirms the local directory and the
/// independently obtained hash for each requested file.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum ToolAction {
    Download,
    Update,
    Import {
        directory: PathBuf,
        sha256: BTreeMap<String, String>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ToolOrigin {
    OfficialRelease,
    UserImport,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ToolState {
    Missing,
    Ready,
    Unmanaged,
    Changed,
    RecoveryRequired,
    Busy,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolInfo {
    pub tool: ToolId,
    pub state: ToolState,
    pub origin: Option<ToolOrigin>,
    pub version: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolStatus {
    pub directory: PathBuf,
    pub tools: Vec<ToolInfo>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ToolPhase {
    Queued,
    Resolving,
    Downloading,
    Verifying,
    Extracting,
    Importing,
    Committing,
    Succeeded,
    Cancelled,
    Failed,
}

impl ToolPhase {
    pub fn finished(self) -> bool {
        matches!(self, Self::Succeeded | Self::Cancelled | Self::Failed)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolOperation {
    pub operation_id: u64,
    pub tool: ToolId,
    pub phase: ToolPhase,
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
    pub version: Option<String>,
    pub changed: Option<bool>,
    pub error: Option<TaskError>,
}


impl ToolId{
    pub fn title(self)->&'static str{
        match self{Self::Ffmpeg=>"FFmpeg + ffprobe",Self::YtDlp=>"yt-dlp",Self::Aria2c=>"aria2",Self::Kelpie=>"Kelpie",Self::Deno=>"Deno"}
    }
    pub fn publisher(self)->&'static str{
        match self{Self::Ffmpeg=>"GyanD/codexffmpeg",Self::YtDlp=>"yt-dlp/yt-dlp",Self::Aria2c=>"aria2/aria2",Self::Kelpie=>"XiaoYouChR/Kelpie",Self::Deno=>"denoland/deno"}
    }
}
