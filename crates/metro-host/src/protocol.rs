use crate::slices::{BackendOwner, MigrationSlice};
use metro_core::{
    CorrelationId, ErrorCategory, MetroError, PlaybackResourceKind, VideoId, redact_sensitive_text,
};
use metro_services::{DownloadState, ScrobbleBatchReport};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostRequest {
    pub id: String,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostError {
    pub category: ErrorCategory,
    pub retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_secs: Option<u64>,
    pub message: String,
    pub correlation_id: String,
}

impl HostError {
    pub fn from_metro(corr_id: CorrelationId, err: &MetroError) -> Self {
        let retry_after_secs = match err {
            MetroError::RateLimited {
                retry_after_secs, ..
            } => *retry_after_secs,
            _ => None,
        };
        Self {
            category: err.category(),
            retryable: err.is_retryable(),
            retry_after_secs,
            message: redact_sensitive_text(&err.to_string()),
            correlation_id: corr_id.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostResponse {
    pub id: String,
    pub correlation_id: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<HostError>,
}

impl HostResponse {
    pub fn ok(id: String, corr_id: CorrelationId, result: Value) -> Self {
        Self {
            id,
            correlation_id: corr_id.to_string(),
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: String, corr_id: CorrelationId, err: &MetroError) -> Self {
        Self {
            id,
            correlation_id: corr_id.to_string(),
            ok: false,
            result: None,
            error: Some(HostError::from_metro(corr_id, err)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostEvent {
    BackendReady {
        api_version: u32,
        ownership: BTreeMap<MigrationSlice, BackendOwner>,
    },
    SliceOwnershipChanged {
        slice: MigrationSlice,
        owner: BackendOwner,
        cascaded_rollbacks: Vec<MigrationSlice>,
    },
    AccountSessionChanged {
        authenticated: bool,
        generation: u64,
    },
    StreamResolved {
        video_id: VideoId,
        resource_kind: PlaybackResourceKind,
    },
    PlaybackOutcomeRecorded {
        video_id: VideoId,
        reported_to_youtube: bool,
    },
    DownloadUpdated {
        song_id: VideoId,
        state: DownloadState,
    },
    ScrobbleFlushed {
        report: ScrobbleBatchReport,
    },
    ComparisonChecked {
        method: String,
        matched: bool,
        diff_count: usize,
    },
    ShutdownCompleted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostEventEnvelope {
    pub seq: u64,
    pub event: HostEvent,
}

/// Maps every RPC method to its single-owner vertical migration slice (or `None` for control-plane ops).
pub fn method_slice(method: &str) -> Option<MigrationSlice> {
    let prefix = method.split('.').next().unwrap_or("");
    match prefix {
        "local" => Some(MigrationSlice::LocalReadOnly),
        "browse" => Some(MigrationSlice::SearchAndBrowse),
        "library" => Some(MigrationSlice::LibraryWrites),
        "session" => Some(MigrationSlice::SessionAuth),
        "stream" => Some(MigrationSlice::StreamResolution),
        "integration" => Some(MigrationSlice::Integrations),
        _ => None,
    }
}
