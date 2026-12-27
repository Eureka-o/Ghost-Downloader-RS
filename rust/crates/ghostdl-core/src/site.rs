// SPDX-License-Identifier: GPL-3.0-only
//! Desktop IPC for media choices and outputs. Catalogs carry public page links and display metadata.

use crate::task::{MediaOptions, TaskId};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum SiteRequest {
    Inspect {
        url: String,
    },
    ExportSubtitle {
        url: String,
        options: MediaOptions,
        selection: SubtitleSelection,
        folder: PathBuf,
        filename: String,
    },
    FinishLive {
        task_id: TaskId,
        generation: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum SiteReply {
    Catalog { catalog: PageCatalog },
    SubtitleSaved { filename: String },
    LiveFinishAccepted { task_id: TaskId, generation: u64 },
    Failed { code: String, retryable: bool },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageCatalog {
    pub title: Option<String>,
    pub duration_millis: Option<u64>,
    pub episodes: Vec<PageEpisode>,
    pub episodes_truncated: bool,
    pub formats: Vec<PageFormat>,
    pub subtitles: Vec<PageSubtitle>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageEpisode {
    pub url: String,
    pub title: Option<String>,
    pub duration_millis: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageFormat {
    pub id: String,
    pub container: Option<String>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub audio_kbps: Option<u32>,
    pub language: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageSubtitle {
    pub language: String,
    pub automatic: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SubtitleSelection {
    Stream { index: u32 },
    Page { language: String, automatic: bool },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_site_requests_and_replies() {
        let request = SiteRequest::FinishLive {
            task_id: "fixture-task".into(),
            generation: 3,
        };
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            serde_json::json!({"kind":"finish_live","taskId":"fixture-task","generation":3})
        );
        let value = serde_json::json!({"kind":"subtitle_saved","filename":"Silent clip.en.srt"});
        let reply = SiteReply::SubtitleSaved {
            filename: "Silent clip.en.srt".into(),
        };
        assert_eq!(
            serde_json::from_value::<SiteReply>(value.clone()).unwrap(),
            reply
        );
        assert_eq!(serde_json::to_value(&reply).unwrap(), value);
    }
}
