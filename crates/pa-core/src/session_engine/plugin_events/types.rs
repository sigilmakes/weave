use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One published event row. The custom type is the only model-visible row kind
/// this feature adds; subscriptions are hidden bookkeeping rows.
pub const PLUGIN_EVENT_CUSTOM_TYPE: &str = "plugin_event";
pub const PLUGIN_EVENT_SUBSCRIPTION_CUSTOM_TYPE: &str = "plugin_event_subscription";
pub const PLUGIN_EVENT_WAKE_CUSTOM_TYPE: &str = "plugin_event_wake";

pub const MAX_TEXT_BYTES: usize = 8 * 1024;
pub const MAX_DATA_BYTES: usize = 8 * 1024;
pub const MAX_MEDIA_ITEMS: usize = 4;
pub const MAX_SUBSCRIPTIONS: usize = 32;
/// Real per-session storage safeguard for canonical event rows (text, data,
/// and decoded media). It is not a delivery/context cap; 1 GiB covers a
/// feature-length run of 15 s clips with margin.
pub const MAX_SESSION_EVENT_STORAGE_BYTES: usize = 1024 * 1024 * 1024;
pub const MAX_DEDUP_ROWS: usize = 128;
/// Per-source pacing: a 15 s feed is 240 events/hour. The aggregate publish
/// token bucket (10/min, burst 5) remains the session-wide backstop.
pub const MAX_EVENT_WAKES_PER_SOURCE_PER_HOUR: usize = 240;
pub const MIN_EVENT_WAKE_INTERVAL_MS: i64 = 2_000;
pub const MAX_CONTEXT_EVENT_ROWS: usize = 16;
pub const MAX_CONTEXT_EVENT_TEXT_BYTES: usize = 64 * 1024;
pub const MAX_CONTEXT_EVENT_MEDIA_ROWS: usize = 4;
pub const MAX_CONTEXT_EVENT_MEDIA_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_EVENT_MEDIA_BYTES: usize = 16 * 1024 * 1024;
pub const HANDOFF_TTL_MS: i64 = 6 * 60 * 60 * 1000;
pub const MAX_HANDOFFS_PER_SOURCE: usize = 8;
pub const PUBLISH_BURST: f64 = 5.0;
pub const PUBLISH_PER_MINUTE: f64 = 10.0;
pub const PUBLISH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The requested delivery mode. The subscription mode is the ceiling.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginEventMode {
    #[default]
    Observe,
    React,
    Prompt,
}

impl PluginEventMode {
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "observe" => Some(Self::Observe),
            "react" => Some(Self::React),
            "prompt" => Some(Self::Prompt),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Observe => "observe",
            Self::React => "react",
            Self::Prompt => "prompt",
        }
    }
}

/// One declared producer source, carried in the subscription row for replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginEventSubscription {
    pub version: u32,
    pub plugin: String,
    pub source: String,
    pub mode: PluginEventMode,
    pub allow_media: bool,
    pub enabled: bool,
    /// Rotates on unsubscribe or a disabled-plugin reload. Rows from an older
    /// consent never project again.
    pub consent_id: String,
    pub session_id: String,
    /// The branch active when consent was granted.
    pub branch_id: Option<String>,
    pub updated_at: i64,
}

/// Producer-supplied event payload. Identity is never part of this payload.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginEventInput {
    pub event_id: String,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub data: Option<Value>,
    #[serde(default)]
    pub media: Vec<PluginEventMedia>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginEventMedia {
    pub path: String,
    #[serde(default)]
    pub start: Option<f64>,
    #[serde(default)]
    pub end: Option<f64>,
    #[serde(default)]
    pub fps: Option<f64>,
    #[serde(default)]
    pub max_frames: Option<usize>,
    #[serde(default)]
    pub max_dimension: Option<u32>,
    #[serde(default)]
    pub audio: Option<bool>,
}

/// The publish receipt. `accepted` means the event row is durable; a wake is
/// explicitly best-effort.
#[derive(Debug, Clone, Serialize)]
#[serde(
    tag = "status",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum PluginEventReceipt {
    Accepted {
        event_id: String,
        delivery: PluginEventMode,
        generation: String,
        /// `best-effort`, `skipped`, or `none`.
        wake: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        warnings: Vec<String>,
    },
    Duplicate {
        event_id: String,
        delivery: PluginEventMode,
    },
    Rejected {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
}

impl PluginEventReceipt {
    #[must_use]
    pub fn rejected(reason: &str, message: impl Into<String>) -> Self {
        Self::Rejected {
            reason: reason.into(),
            message: Some(message.into()),
        }
    }
}

/// The opaque publisher handoff a plugin's own start path gives its helper.
/// It carries no generation; the host resolves identity server-side.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginEventHandoff {
    pub token: String,
    pub expires_at: i64,
    pub session: String,
    pub source: String,
    pub mode: PluginEventMode,
    pub allow_media: bool,
    pub lifetime_ms: i64,
}
