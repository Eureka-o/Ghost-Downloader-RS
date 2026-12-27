// SPDX-License-Identifier: GPL-3.0-only
//! The desktop update protocol. Paths and release digests never come from requests.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const RELEASES_PAGE: &str = "https://github.com/Eureka-o/Ghost-Downloader-RS/releases";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(
    tag = "action",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum UpgradeRequest {
    Status,
    Check,
    Download {
        offer_id: u64,
    },
    Cancel {
        operation_id: u64,
    },
    Apply {
        staged_id: u64,
        accept_unsigned: bool,
    },
    Discard {
        staged_id: u64,
    },
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UpgradeAccess {
    #[default]
    Unknown,
    Installed,
    ManualOnly,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UpgradePublisher {
    Trusted,
    Unsigned,
    Untrusted,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UpgradePhase {
    Checking,
    Downloading,
    Preparing,
    Discarding,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpgradeOffer {
    pub id: u64,
    pub version: String,
    pub notes: String,
    pub setup_size: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpgradeStaged {
    pub id: u64,
    pub version: String,
    pub publisher: UpgradePublisher,
    pub install_dir: PathBuf,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpgradeOperation {
    pub id: u64,
    pub phase: UpgradePhase,
    pub can_cancel: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpgradeProgress {
    pub operation_id: u64,
    pub downloaded: u64,
    pub total: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(
    tag = "result",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum UpgradeOutcome {
    Available,
    UpToDate,
    ManualOnly,
    Ready,
    Cancelled,
    Discarded,
    WizardOpened,
    Failed { code: String },
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpgradeSnapshot {
    pub revision: u64,
    pub access: UpgradeAccess,
    pub offer: Option<UpgradeOffer>,
    pub staged: Option<UpgradeStaged>,
    pub operation: Option<UpgradeOperation>,
    pub progress: Option<UpgradeProgress>,
    pub outcome: Option<UpgradeOutcome>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum UpgradeReply {
    State(UpgradeSnapshot),
    Progress(UpgradeProgress),
    Rejected { code: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrade_requests_use_offer_and_stage_ids_only() {
        let download = UpgradeRequest::Download { offer_id: 7 };
        let wire = serde_json::to_value(&download).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({"action":"download","offerId":7})
        );
        assert_eq!(
            serde_json::from_value::<UpgradeRequest>(wire).unwrap(),
            download
        );
        assert!(
            serde_json::from_value::<UpgradeRequest>(serde_json::json!({
                "action":"apply", "stagedId":7, "acceptUnsigned":false, "executable":"foreign"
            }))
            .is_err()
        );
    }
}
