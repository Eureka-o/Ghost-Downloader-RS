use crate::task::{TaskAction, TaskId, TaskSummary};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Task protocol v2, shared by Ghost Downloader RS Native Messaging and compatibility tests.
#[derive(Clone, Debug, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum BrowserClientMsg {
    PairRequest {
        #[serde(default)]
        request_id: String,
        #[serde(default)]
        protocol_version: Option<u16>,
        #[serde(default)]
        extension_version: Option<String>,
        #[serde(default)]
        client_kind: Option<String>,
    },
    Hello {
        #[serde(default)]
        request_id: Option<String>,
        #[serde(default)]
        protocol_version: serde_json::Value,
        #[serde(default)]
        token: serde_json::Value,
        #[serde(default)]
        extension_version: Option<String>,
        #[serde(default)]
        client_kind: Option<String>,
        #[serde(default)]
        install_type: Option<String>,
    },
    SubscribeTasks,
    CreateTask {
        #[serde(default)]
        request_id: String,
        #[serde(default)]
        source: Option<String>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        draft: Option<bool>,
        payload: serde_json::Value,
    },
    TaskAction {
        #[serde(default)]
        request_id: String,
        #[serde(default)]
        task_id: Option<String>,
        #[serde(default)]
        action: Option<String>,
    },
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserPayload {
    #[serde(default)]
    pub media:Option<crate::task::MediaOptions>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub size: Option<i64>,
    #[serde(default)]
    pub supports_range: Option<bool>,
    #[serde(default)]
    pub headers: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub pre_block_num: Option<i64>,
    #[serde(default)]
    pub page_title: Option<String>,
    #[serde(default)]
    pub resources: Option<Vec<BrowserResource>>,
    #[serde(default)]
    pub decryption_keys: Option<Vec<String>>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserResource {
    pub url: String,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub size: Option<i64>,
    #[serde(default)]
    pub supports_range: Option<bool>,
    #[serde(default)]
    pub headers: Option<BTreeMap<String, String>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserTaskStatus {
    Waiting,
    Running,
    Paused,
    Completed,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserTaskSummary {
    #[serde(default,skip_serializing_if="std::ops::Not::not")]
    pub open_when_done: bool,
    pub task_id: TaskId,
    pub name: String,
    pub status: BrowserTaskStatus,
    pub progress: f64,
    pub received_bytes: u64,
    pub file_size: u64,
    pub speed: u64,
    pub created_at: i64,
    pub can_pause: bool,
    pub can_open_file: bool,
    pub can_open_folder: bool,
    pub pack_name: String,
}

impl From<&TaskSummary> for BrowserTaskSummary {
    fn from(t: &TaskSummary) -> Self {
        let progress = (t.progress * 100.0).round() / 100.0;
        let file_size = t.file_size.unwrap_or(0);
        Self {
            task_id: t.task_id.clone(),
            name: t.name.clone(),
            open_when_done:t.open_when_done,
            status: t.status.to_browser_status(),
            progress,
            received_bytes: t.received_bytes,
            file_size,
            speed: t.speed_bps,
            created_at: t.created_at,
            can_pause: t.can_pause,
            can_open_file: t.can_open_file,
            can_open_folder: t.can_open_folder,
            pack_name: t.provider.pack_name().to_string(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserCapabilities {
    pub task_snapshots: bool,
    pub task_actions: Vec<String>,
}

impl Default for BrowserCapabilities {
    fn default() -> Self {
        Self {
            task_snapshots: true,
            task_actions: TaskAction::ALL_WIRE_NAMES
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreateTaskResultStatus {
    Created,
    Drafted,
    Rejected,
}

#[derive(Clone, Debug, Serialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum BrowserServerMsg {
    PairResult {
        request_id: String,
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        token: Option<String>,
        message: String,
    },
    HelloAck {
        protocol_version: u16,
        app_version: String,
        capabilities: BrowserCapabilities,
    },
    Error {
        message: String,
        code: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
    },
    UpdateNotice { latest: String },
    TaskSnapshot {
        tasks: Vec<BrowserTaskSummary>,
    },
    CreateTaskResult {
        request_id: String,
        status: CreateTaskResultStatus,
        #[serde(skip_serializing_if = "Option::is_none")]
        task_id: Option<TaskId>,
        #[serde(skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    TaskActionResult {
        request_id: String,
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_hello_ack_wire_shape() {
        let msg = BrowserServerMsg::HelloAck {
            protocol_version: 2,
            app_version: "0.1.0".into(),
            capabilities: BrowserCapabilities::default(),
        };
        let v = serde_json::to_value(&msg).unwrap();
        assert_eq!(v["type"], "hello_ack");
        assert_eq!(v["protocolVersion"], 2);
        assert_eq!(v["capabilities"]["taskSnapshots"], true);
        assert_eq!(v["capabilities"]["taskActions"][0], "toggle_pause");
    }

    #[test]
    fn parses_extension_resource_create() {
        let msg = serde_json::from_value::<BrowserClientMsg>(serde_json::json!({
            "type": "create_task",
            "requestId": "request-1",
            "source": "resource",
            "title": "archive.zip",
            "draft": false,
            "payload": {
                "url": "https://example.test/archive.zip",
                "headers": { "referer": "https://example.test/" },
                "filename": "archive.zip",
                "size": 4_294_967_297_u64,
                "supportsRange": true
            }
        }))
        .unwrap();
        let BrowserClientMsg::CreateTask {
            request_id,
            source,
            title,
            draft,
            payload,
        } = msg
        else {
            panic!("expected create_task");
        };
        assert_eq!(request_id, "request-1");
        assert_eq!(source.as_deref(), Some("resource"));
        assert_eq!(title.as_deref(), Some("archive.zip"));
        assert_eq!(draft, Some(false));
        let payload: BrowserPayload = serde_json::from_value(payload).unwrap();
        assert_eq!(
            payload.url.as_deref(),
            Some("https://example.test/archive.zip")
        );
        assert_eq!(payload.filename.as_deref(), Some("archive.zip"));
        assert_eq!(payload.size, Some(4_294_967_297));
        assert_eq!(payload.supports_range, Some(true));
        assert_eq!(payload.headers.unwrap()["referer"], "https://example.test/");
    }

    #[test]
    fn serializes_task_page_snapshot_and_results() {
        let tasks = vec![BrowserTaskSummary {
            task_id: "task-1".into(),
            open_when_done:false,
            name: "archive.zip".into(),
            status: BrowserTaskStatus::Completed,
            progress: 100.0,
            received_bytes: 4_294_967_297,
            file_size: 4_294_967_297,
            speed: 0,
            created_at: 1_700_000_000,
            can_pause: false,
            can_open_file: true,
            can_open_folder: true,
            pack_name: "http_pack".into(),
        }];
        assert_eq!(
            serde_json::to_value(BrowserServerMsg::TaskSnapshot { tasks }).unwrap(),
            serde_json::json!({
                "type": "task_snapshot",
                "tasks": [{
                    "taskId": "task-1", "name": "archive.zip", "status": "completed",
                    "progress": 100.0, "receivedBytes": 4_294_967_297_u64,
                    "fileSize": 4_294_967_297_u64, "speed": 0, "createdAt": 1_700_000_000,
                    "canPause": false, "canOpenFile": true, "canOpenFolder": true,
                    "packName": "http_pack"
                }]
            })
        );
        assert_eq!(
            serde_json::to_value(BrowserServerMsg::CreateTaskResult {
                request_id: "create-1".into(),
                status: CreateTaskResultStatus::Drafted,
                task_id: Some("task-1".into()),
                message: None,
            })
            .unwrap(),
            serde_json::json!({
                "type": "create_task_result", "requestId": "create-1",
                "status": "drafted", "taskId": "task-1"
            })
        );
        assert_eq!(
            serde_json::to_value(BrowserServerMsg::TaskActionResult {
                request_id: "action-1".into(),
                ok: true,
                message: None,
            })
            .unwrap(),
            serde_json::json!({
                "type": "task_action_result", "requestId": "action-1", "ok": true
            })
        );
    }
}
