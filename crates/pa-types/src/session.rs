//! Session JSONL entry format (TS `session-manager.ts` entries, `messages.ts` message roles):
//! append-only JSONL - the first line is a [`FileEntry::Header`], every following line is one
//! [`FileEntry`] entry. Entry timestamps are ISO-8601 strings; message timestamps are Unix
//! milliseconds.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ai::{
    AssistantMessage, ServiceTier, ToolResultMessage, Usage, UserContent, UserMessage,
};
use crate::JsonMap;

/// Git repository identity captured alongside session headers and `git_state` entries.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Unrecognized repository metadata retained through session repair and rewrite.
    #[serde(default, flatten)]
    pub rest: JsonMap,
}

/// First line of a session file (`type: "session"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionHeader {
    /// Session format version; v1 sessions have no `version` field. Field order must byte-match the
    /// TS session file's first line (`preserve_order`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    /// A single file name: the session's artifact dir joins it under
    /// `session-artifacts/`, so a header id that names another path is a
    /// malformed header.
    #[serde(deserialize_with = "deserialize_session_id")]
    pub id: String,
    /// ISO-8601 creation timestamp.
    pub timestamp: String,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rlm_depth: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<GitContext>,
    #[serde(flatten)]
    pub rest: JsonMap,
}

fn deserialize_session_id<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<String, D::Error> {
    let id = String::deserialize(deserializer)?;
    if matches!(id.as_str(), "" | "." | "..") || id.contains(['/', '\\', ':']) {
        return Err(serde::de::Error::invalid_value(
            serde::de::Unexpected::Str(&id),
            &"a session id that is a single file name",
        ));
    }
    Ok(id)
}

// ---------------------------------------------------------------------------
// Coding-agent message roles (JSONL `message` entries)
// ---------------------------------------------------------------------------

/// `role: "bashExecution"`: a `!`-command execution, rendered as a user turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BashExecutionMessage {
    pub command: String,
    pub output: String,
    /// Exit status; absent while the command is still running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    pub cancelled: bool,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_output_path: Option<String>,
    /// Unix timestamp in milliseconds.
    pub timestamp: u64,
    /// True excludes this message from LLM context (`!!` prefix).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_from_context: Option<bool>,
    /// Unrecognized wire metadata preserved through session rewrites.
    #[serde(default, flatten)]
    pub rest: JsonMap,
}

/// `role: "custom"`: bookkeeping message with a `customType` tag.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomMessage {
    pub custom_type: String,
    pub content: UserContent,
    pub display: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    /// Unix timestamp in milliseconds.
    pub timestamp: u64,
    #[serde(flatten)]
    pub rest: JsonMap,
}

/// `role: "branchSummary"`: summary of a branch the conversation returned from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchSummaryMessage {
    pub summary: String,
    pub from_id: String,
    /// Unix timestamp in milliseconds.
    pub timestamp: u64,
    /// Unrecognized wire metadata preserved through session rewrites.
    #[serde(default, flatten)]
    pub rest: JsonMap,
}

/// `role: "compactionSummary"`: compaction result presented as a user turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionSummaryMessage {
    pub summary: String,
    pub tokens_before: u64,
    /// Retained messages that precede this summary in transcript presentation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retained_message_count: Option<u64>,
    /// User instructions that guided the summary (`/compact <instructions>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_instructions: Option<String>,
    /// Unix timestamp in milliseconds.
    pub timestamp: u64,
    /// Unrecognized wire metadata preserved through session rewrites.
    #[serde(default, flatten)]
    pub rest: JsonMap,
}

/// Conversation message stored in `message` entries: the provider-facing
/// messages from [`crate::ai`] plus the coding-agent-only roles.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "camelCase")]
// Keep the public variants unboxed: lossless usage maps grow the assistant
// payload, but boxing would change existing constructor and match APIs.
#[allow(clippy::large_enum_variant)]
pub enum AgentMessage {
    User(UserMessage),
    Assistant(AssistantMessage),
    ToolResult(ToolResultMessage),
    BashExecution(BashExecutionMessage),
    Custom(CustomMessage),
    BranchSummary(BranchSummaryMessage),
    CompactionSummary(CompactionSummaryMessage),
}

/// `type: "message"`: one conversation message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionMessageEntry {
    pub message: AgentMessage,
}

/// `type: "thinking_level_change"`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThinkingLevelChangeEntry {
    pub thinking_level: String,
}

/// `type: "service_tier_change"`; `serviceTier` may be an explicit null.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceTierChangeEntry {
    #[serde(default, deserialize_with = "deserialize_nullable_service_tier")]
    pub service_tier: Option<ServiceTier>,
}

fn deserialize_nullable_service_tier<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ServiceTier>, D::Error> {
    let value: Option<ServiceTier> = Option::deserialize(deserializer)?;
    Ok(value)
}

/// `type: "model_change"`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelChangeEntry {
    pub provider: String,
    pub model_id: String,
}

/// Durable context representation, separate from the canonical conversation.
/// Archive strings keep provider-native item bytes outside generic JSON values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContextRepresentation {
    Standard {
        #[serde(default, flatten)]
        rest: JsonMap,
    },
    Responses {
        provider: String,
        endpoint: String,
        model: String,
        archive: String,
        #[serde(default, flatten)]
        rest: JsonMap,
    },
}

/// Session-wide strategy choice, recorded independently of any compaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContextSelection {
    pub version: u32,
    pub strategy: String,
}

pub const CONTEXT_SELECTION_CUSTOM_TYPE: &str = "context_strategy_selection";

/// One accepted context transaction. Creator generation is provenance only:
/// restoration validates the schema with the currently selected strategy.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContextArchive {
    pub version: u32,
    pub strategy: String,
    pub compactor: String,
    pub creator_generation: String,
    pub prepared_leaf: String,
    pub covered_entry_ids: Vec<String>,
    pub representation: ContextRepresentation,
}

/// `type: "compaction"`: compaction performed at this point in the tree.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_archive: Option<ContextArchive>,
    pub summary: String,
    /// The first retained prior row; `None` covers the entire prepared prefix.
    pub first_kept_entry_id: Option<String>,
    pub tokens_before: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_hook: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

/// Role an entry plays in the model-facing history view: the four roles a
/// `context_edit` change can name and an index row can report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextRole {
    User,
    Assistant,
    Tool,
    /// Harness-visible bookkeeping; never sent to the provider.
    Notes,
}

impl ContextRole {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
            Self::Notes => "notes",
        }
    }
}

/// One address inside a context edit: a view position or an entry id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextSelector {
    Position(i64),
    EntryId(String),
}

/// One end of a half-open range. `PathBound` is the wire `null`: the start or
/// the end of the path, whichever side of the range it appears on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextRangeEnd {
    PathBound,
    Position(i64),
    EntryId(String),
}

/// A half-open range, serialised as a two-element array.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextRange {
    pub start: ContextRangeEnd,
    pub end: ContextRangeEnd,
}

/// Where a `drop` applies: one entry or a half-open region.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextTarget {
    Point(ContextSelector),
    Range(ContextRange),
}

/// Where an inserted entry lands: after a view position, after an entry id,
/// or at the start of the view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextAnchor {
    Start,
    Position(i64),
    EntryId(String),
}

impl Default for ContextAnchor {
    fn default() -> Self {
        Self::Position(-1)
    }
}

/// One change inside a `context_edit` entry. Unknown `op`s, keys an `op` does
/// not use, and missing required keys are parse errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextChange {
    Drop {
        at: ContextTarget,
    },
    Replace {
        at: ContextSelector,
        text: String,
    },
    Insert {
        text: String,
        role: ContextRole,
        after: ContextAnchor,
    },
}

impl ContextChange {
    const DROP_KEYS: &'static [&'static str] = &["op", "at"];
    const REPLACE_KEYS: &'static [&'static str] = &["op", "at", "text"];
    const INSERT_KEYS: &'static [&'static str] = &["op", "text", "role", "after"];

    /// Parse one change, naming the rule and the offending key or value.
    ///
    /// # Errors
    ///
    /// Returns a message for a non-object change, a missing or unknown `op`, a
    /// key the `op` does not use, and a missing or mistyped field.
    pub fn parse(value: &serde_json::Value) -> Result<Self, String> {
        let object = value
            .as_object()
            .ok_or_else(|| "context_edit change must be a JSON object".to_string())?;
        let op = object
            .get("op")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| "context_edit change needs an 'op' string".to_string())?;
        let allowed = match op {
            "drop" => Self::DROP_KEYS,
            "replace" => Self::REPLACE_KEYS,
            "insert" => Self::INSERT_KEYS,
            other => return Err(format!("context_edit unknown op '{other}'")),
        };
        if let Some(key) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
            return Err(format!("context_edit op '{op}' does not use key '{key}'"));
        }
        let required = |name: &str| {
            object
                .get(name)
                .ok_or_else(|| format!("context_edit op '{op}' needs '{name}'"))
        };
        let text = || -> Result<String, String> {
            required("text")?
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("context_edit op '{op}' needs a string 'text'"))
        };
        match op {
            "drop" => Ok(Self::Drop {
                at: parse_target(required("at")?)?,
            }),
            "replace" => Ok(Self::Replace {
                at: parse_selector(required("at")?)?,
                text: text()?,
            }),
            "insert" => Ok(Self::Insert {
                text: text()?,
                role: match object.get("role") {
                    None => ContextRole::Notes,
                    Some(role) => serde_json::from_value(role.clone()).map_err(|_| {
                        "context_edit insert needs a role of user, assistant, tool, or notes"
                            .to_string()
                    })?,
                },
                after: match object.get("after") {
                    None => ContextAnchor::default(),
                    Some(anchor) => parse_anchor(anchor)?,
                },
            }),
            other => unreachable!("op {other} was validated above"),
        }
    }

    /// The wire object for this change.
    #[must_use]
    pub fn to_value(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        match self {
            Self::Drop { at } => {
                map.insert("op".into(), "drop".into());
                map.insert("at".into(), target_value(at));
            }
            Self::Replace { at, text } => {
                map.insert("op".into(), "replace".into());
                map.insert("at".into(), selector_value(at));
                map.insert("text".into(), text.as_str().into());
            }
            Self::Insert { text, role, after } => {
                map.insert("op".into(), "insert".into());
                map.insert("text".into(), text.as_str().into());
                map.insert("role".into(), role.as_str().into());
                if *after != ContextAnchor::default() {
                    map.insert("after".into(), anchor_value(after));
                }
            }
        }
        serde_json::Value::Object(map)
    }
}

fn selector_value(selector: &ContextSelector) -> serde_json::Value {
    match selector {
        ContextSelector::Position(position) => (*position).into(),
        ContextSelector::EntryId(id) => id.as_str().into(),
    }
}

fn range_end_value(end: &ContextRangeEnd) -> serde_json::Value {
    match end {
        ContextRangeEnd::PathBound => serde_json::Value::Null,
        ContextRangeEnd::Position(position) => (*position).into(),
        ContextRangeEnd::EntryId(id) => id.as_str().into(),
    }
}

fn target_value(target: &ContextTarget) -> serde_json::Value {
    match target {
        ContextTarget::Point(selector) => selector_value(selector),
        ContextTarget::Range(range) => serde_json::Value::Array(vec![
            range_end_value(&range.start),
            range_end_value(&range.end),
        ]),
    }
}

fn anchor_value(anchor: &ContextAnchor) -> serde_json::Value {
    match anchor {
        ContextAnchor::Start => "start".into(),
        ContextAnchor::Position(position) => (*position).into(),
        ContextAnchor::EntryId(id) => id.as_str().into(),
    }
}

fn selector_field(value: &serde_json::Value, what: &str) -> Result<ContextSelector, String> {
    if let Some(position) = value.as_i64() {
        return Ok(ContextSelector::Position(position));
    }
    if let Some(id) = value.as_str() {
        return Ok(ContextSelector::EntryId(id.to_string()));
    }
    Err(format!(
        "context_edit {what} must be a position or an entry id"
    ))
}

fn parse_selector(value: &serde_json::Value) -> Result<ContextSelector, String> {
    selector_field(value, "selector")
}

fn parse_anchor(value: &serde_json::Value) -> Result<ContextAnchor, String> {
    if value.as_str() == Some("start") {
        return Ok(ContextAnchor::Start);
    }
    if let Some(position) = value.as_i64() {
        return Ok(ContextAnchor::Position(position));
    }
    if let Some(id) = value.as_str() {
        return Ok(ContextAnchor::EntryId(id.to_string()));
    }
    Err("context_edit insert 'after' must be a position, an entry id, or \"start\"".to_string())
}

fn parse_target(value: &serde_json::Value) -> Result<ContextTarget, String> {
    let Some(elements) = value.as_array() else {
        return Ok(ContextTarget::Point(parse_selector(value)?));
    };
    let [start, end] = elements.as_slice() else {
        return Err("context_edit range must be a two-element array".to_string());
    };
    let end_of = |value: &serde_json::Value| -> Result<ContextRangeEnd, String> {
        if value.is_null() {
            return Ok(ContextRangeEnd::PathBound);
        }
        if let Some(position) = value.as_i64() {
            return Ok(ContextRangeEnd::Position(position));
        }
        value
            .as_str()
            .map(|id| ContextRangeEnd::EntryId(id.to_string()))
            .ok_or_else(|| {
                "context_edit range ends must be positions, entry ids, or null".to_string()
            })
    };
    Ok(ContextTarget::Range(ContextRange {
        start: end_of(start)?,
        end: end_of(end)?,
    }))
}

impl Serialize for ContextChange {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_value().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ContextChange {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        Self::parse(&value).map_err(serde::de::Error::custom)
    }
}

/// One recorded row a `context_edit` imports into the view, and where it lands.
/// `after` names the view entry it follows; absent means the start of the view.
///
/// A placement names a row that already exists in the log, never text: the
/// commit that records the composition points at the content, so every reader
/// of the log finds the content itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextPlacement {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
}

/// The composition one `context_edit` commit records: the recorded rows it
/// takes out of the view, the recorded rows it imports and where, and the
/// harness notes it appends.
///
/// `parent_id` stays the derivation edge; this payload is the composition edge.
/// A row an older build writes carries [`ContextEditEntry::changes`] instead,
/// and both replay: a patch is resolved against the view as it stands, and the
/// whole patch applies or none of it does.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextEditPatch {
    /// Record ids this commit takes out of the view.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hide: Vec<String>,
    /// Record rows this commit imports into the view, in placement order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub place: Vec<ContextPlacement>,
    /// Harness bookkeeping appended at the end of the view. Never sent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// `type: "context_edit"`: the commit that composes one revision of the view.
/// Child of the leaf it was planned against; the row is the new leaf, so the
/// next append derives from this revision. Branch-local and a fork point.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextEditEntry {
    pub by: String,
    /// The v3/v4 change list. A patch commit carries none: its content is a row
    /// of its own, named by `patch`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<ContextChange>,
    /// The composition this commit records. A reader that does not model it
    /// still applies the changes, and a writer only emits it where the log's
    /// format can hold it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<ContextEditPatch>,
    /// A free-form note an older writer attached. A reader that does not model
    /// it still applies the changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// What the edit did, as the writer measured it. Additive: a reader without
    /// this field applies the changes and drops only the effect record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<ContextEditNote>,
}

/// The verb an edit performed: a span replaced by text, a span dropped, or a
/// note appended to the view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextEditKind {
    Collapse,
    Drop,
    Note,
}

/// What an edit's selectors pinned to: record ids, or a view position where an
/// inserted row has no record identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextAnchorKind {
    Ids,
    Position,
}

/// The effect one recorded context edit had, measured against the pre-edit
/// view. It names turns, not ids: an edit's selectors are already in `changes`,
/// and the note is the durable record of what the caller meant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextEditNote {
    pub kind: ContextEditKind,
    /// Pre-edit turn bounds, after widening. Empty for an appended note.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub turns: Vec<u32>,
    /// The named region was widened to whole turns so a tool pair moved whole.
    #[serde(default)]
    pub widened: bool,
    pub tokens_before: u64,
    pub tokens_after: u64,
    pub anchor_kind: ContextAnchorKind,
}

/// Who authored a context fork.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForkAuthor {
    #[default]
    Agent,
    User,
}

/// How a child retains its borrowed prefix.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForkRetention {
    /// The child's rows borrow the parent path by id; nothing is copied.
    #[default]
    Shared,
}

/// `type: "context_fork"`: the child's borrowed-prefix link. The row carries the
/// resolved window, not the request's span vocabulary: `parentEntryId` pins the
/// parent path's end, and `firstKeptEntryId` names the first kept row on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextForkEntry {
    pub parent_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_path: Option<String>,
    pub parent_entry_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_kept_entry_id: Option<String>,
    #[serde(default)]
    pub retention: ForkRetention,
    #[serde(default)]
    pub by: ForkAuthor,
}

/// The create-config form of a fork: the row payload and the borrowed ids the
/// child must never mint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextForkConfig {
    #[serde(flatten)]
    pub payload: ContextForkEntry,
    #[serde(default)]
    pub reserved_ids: Vec<String>,
    /// Set when the borrowed window was adjusted: clamped to what the parent
    /// had, or widened to keep a tool exchange together.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clamp: Option<String>,
    /// Request-visible messages the borrowed window carries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messages: Option<u32>,
}

/// `type: "branch_summary"`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchSummaryEntry {
    pub from_id: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_hook: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

/// `type: "custom"`: opaque custom data with a `customType` tag.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomEntry {
    pub custom_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(flatten)]
    pub rest: JsonMap,
}

/// Origin of a child-usage attribution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildUsageOrigin {
    SpawnTask,
    AgentMessage,
    DirectUser,
}

/// `type: "child_usage_attributed"`: RLM child usage folded into a parent
/// assistant message, kept separately for audit/UI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChildUsageAttributionEntry {
    pub target_id: String,
    pub child_usage: Usage,
    pub aggregate_usage: Usage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<ChildUsageOrigin>,
}

/// `type: "label"`: a tree-node label set from the UI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LabelEntry {
    pub target_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// `type: "session_info"`: session display name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfoEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// `type: "session_state"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionState {
    pub status: SessionStateStatus,
    /// Unrecognized wire metadata preserved through session rewrites.
    #[serde(default, flatten)]
    pub rest: JsonMap,
}

/// Lifecycle status of a session file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionStateStatus {
    Active,
    Archived,
    Crash,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStateEntry {
    pub state: SessionState,
}

/// `type: "git_state"`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitStateEntry {
    pub git: GitContext,
}

/// `type: "custom_message"`: a custom message preserved verbatim for replay
/// (content/details/display round-trip through session restore).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomMessageEntry {
    pub custom_type: String,
    pub content: UserContent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    pub display: bool,
    #[serde(flatten)]
    pub rest: JsonMap,
}

/// One line of a session JSONL file: the header on line one, then tree entries sharing `id`,
/// `parentId` (null at the root), and an ISO-8601 `timestamp`; the `type` tag selects the payload.
///
/// Deserialization is catch-all like the TS loader: an unknown `type`, or a known kind whose
/// payload fails validation, degrades verbatim to [`FileEntry::Unknown`] instead of failing the
/// whole session load. [`decode_entry`] tells those two apart and carries the reason a modelled
/// row did not decode, so a loader can report it without refusing the session.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum FileEntry {
    #[serde(rename = "session")]
    Header {
        #[serde(flatten)]
        header: SessionHeader,
    },
    Message {
        message: AgentMessage,
        #[serde(flatten)]
        base: EntryBase,
    },
    ThinkingLevelChange {
        #[serde(flatten)]
        payload: ThinkingLevelChangeEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    ServiceTierChange {
        #[serde(flatten)]
        payload: ServiceTierChangeEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    ModelChange {
        #[serde(flatten)]
        payload: ModelChangeEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    Compaction {
        #[serde(flatten)]
        payload: CompactionEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    ContextEdit {
        #[serde(flatten)]
        payload: ContextEditEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    ContextFork {
        #[serde(flatten)]
        payload: ContextForkEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    BranchSummary {
        #[serde(flatten)]
        payload: BranchSummaryEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    Custom {
        #[serde(flatten)]
        payload: CustomEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    ChildUsageAttributed {
        #[serde(flatten)]
        payload: ChildUsageAttributionEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    Label {
        #[serde(flatten)]
        payload: LabelEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    SessionInfo {
        #[serde(flatten)]
        payload: SessionInfoEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    SessionState {
        #[serde(flatten)]
        payload: SessionStateEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    GitState {
        #[serde(flatten)]
        payload: GitStateEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    CustomMessage {
        #[serde(flatten)]
        payload: CustomMessageEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    /// An entry this version does not model (an unknown `type` tag, or a
    /// modelled type whose payload failed validation); preserved verbatim.
    Unknown {
        #[serde(flatten)]
        rest: JsonMap,
    },
}

/// Internally-tagged deserialization form of [`FileEntry`] over the known
/// types; [`decode_entry`] falls back to [`FileEntry::Unknown`] for the rest.
///
/// The trailing [`Self::Other`] variant must stay last and unit: `serde(other)`
/// is the only way a `type` tag this build does not model comes back as a value
/// rather than an error, which is what keeps it apart from a modelled type
/// whose payload failed to validate.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum KnownFileEntry {
    #[serde(rename = "session")]
    Header {
        #[serde(flatten)]
        header: SessionHeader,
    },
    Message {
        message: AgentMessage,
        #[serde(flatten)]
        base: EntryBase,
    },
    ThinkingLevelChange {
        #[serde(flatten)]
        payload: ThinkingLevelChangeEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    ServiceTierChange {
        #[serde(flatten)]
        payload: ServiceTierChangeEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    ModelChange {
        #[serde(flatten)]
        payload: ModelChangeEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    Compaction {
        #[serde(flatten)]
        payload: CompactionEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    ContextEdit {
        #[serde(flatten)]
        payload: ContextEditEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    ContextFork {
        #[serde(flatten)]
        payload: ContextForkEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    BranchSummary {
        #[serde(flatten)]
        payload: BranchSummaryEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    Custom {
        #[serde(flatten)]
        payload: CustomEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    ChildUsageAttributed {
        #[serde(flatten)]
        payload: ChildUsageAttributionEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    Label {
        #[serde(flatten)]
        payload: LabelEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    SessionInfo {
        #[serde(flatten)]
        payload: SessionInfoEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    SessionState {
        #[serde(flatten)]
        payload: SessionStateEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    GitState {
        #[serde(flatten)]
        payload: GitStateEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    CustomMessage {
        #[serde(
            flatten,
            deserialize_with = "deserialize_journal_custom_message_payload"
        )]
        payload: CustomMessageEntry,
        #[serde(flatten)]
        base: EntryBase,
    },
    #[serde(other)]
    Other,
}

// The two flattened journal fields share serde's buffered map. The payload's
// catch-all rest map sees copies of the canonical envelope before EntryBase
// reads it. Consume those recognized envelope names only in this journal
// payload copy; do not mutate the shared map or CustomMessageEntry's general
// deserializer. EntryBase still validates and retains the actual tree identity.
fn deserialize_journal_custom_message_payload<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<CustomMessageEntry, D::Error> {
    let mut payload = CustomMessageEntry::deserialize(deserializer)?;
    for key in ["id", "parentId", "timestamp"] {
        payload.rest.remove(key);
    }
    Ok(payload)
}

impl KnownFileEntry {
    /// The modelled entry, or `None` for [`Self::Other`] (a `type` this build
    /// does not model, which the caller keeps verbatim).
    fn into_modelled_entry(self) -> Option<FileEntry> {
        Some(match self {
            Self::Other => return None,
            Self::Header { header } => FileEntry::Header { header },
            Self::Message { message, base } => FileEntry::Message { message, base },
            Self::ThinkingLevelChange { payload, base } => {
                FileEntry::ThinkingLevelChange { payload, base }
            }
            Self::ServiceTierChange { payload, base } => {
                FileEntry::ServiceTierChange { payload, base }
            }
            Self::ModelChange { payload, base } => FileEntry::ModelChange { payload, base },
            Self::Compaction { payload, base } => FileEntry::Compaction { payload, base },
            Self::ContextEdit { payload, base } => FileEntry::ContextEdit { payload, base },
            Self::ContextFork { payload, base } => FileEntry::ContextFork { payload, base },
            Self::BranchSummary { payload, base } => FileEntry::BranchSummary { payload, base },
            Self::Custom { payload, base } => FileEntry::Custom { payload, base },
            Self::ChildUsageAttributed { payload, base } => {
                FileEntry::ChildUsageAttributed { payload, base }
            }
            Self::Label { payload, base } => FileEntry::Label { payload, base },
            Self::SessionInfo { payload, base } => FileEntry::SessionInfo { payload, base },
            Self::SessionState { payload, base } => FileEntry::SessionState { payload, base },
            Self::GitState { payload, base } => FileEntry::GitState { payload, base },
            Self::CustomMessage { payload, base } => FileEntry::CustomMessage { payload, base },
        })
    }
}

/// What one session row decoded as. One row is decoded at a time and the
/// result is consumed at once, so `Known` carrying the whole row costs less
/// than an allocation per row.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum DecodedEntry {
    /// A `type` this build models, with a payload that validated.
    Known(FileEntry),
    /// A `type` tag this build does not model; kept verbatim.
    UnknownTag(JsonMap),
    /// A modelled `type` whose payload failed validation; kept verbatim with
    /// the reason, so a loader can report the row it could not honour without
    /// refusing the session.
    BadPayload {
        rest: JsonMap,
        type_tag: String,
        id: Option<String>,
        error: String,
    },
}

/// Classify one session row: a modelled entry, a `type` tag this build does not
/// model, or a modelled `type` whose payload this build cannot decode.
///
/// This is the honest form of [`FileEntry`]'s catch-all deserializer: a row
/// that lands in [`FileEntry::Unknown`] is one of the last two classes, and
/// only this call tells them apart.
///
/// # Errors
/// Rejects a value that is not a JSON object; every object classifies.
pub fn decode_entry(value: &Value) -> Result<DecodedEntry, serde_json::Error> {
    let Value::Object(rest) = value else {
        return Err(<serde_json::Error as serde::de::Error>::custom(format!(
            "session entry must be a JSON object, got {value}"
        )));
    };
    // A row whose `type` is absent or not a string names no modelled kind, so it
    // is unmodelled rather than a modelled type with a bad payload.
    let Some(type_tag) = rest.get("type").and_then(Value::as_str) else {
        return Ok(DecodedEntry::UnknownTag(rest.clone()));
    };
    match KnownFileEntry::deserialize(value) {
        Ok(known) => match known.into_modelled_entry() {
            Some(entry) => Ok(DecodedEntry::Known(entry)),
            None => Ok(DecodedEntry::UnknownTag(rest.clone())),
        },
        Err(error) => Ok(DecodedEntry::BadPayload {
            rest: rest.clone(),
            type_tag: type_tag.to_string(),
            id: rest.get("id").and_then(Value::as_str).map(str::to_string),
            error: error.to_string(),
        }),
    }
}

impl<'de> Deserialize<'de> for FileEntry {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        match decode_entry(&value).map_err(<D::Error as serde::de::Error>::custom)? {
            DecodedEntry::Known(entry) => Ok(entry),
            DecodedEntry::UnknownTag(rest) | DecodedEntry::BadPayload { rest, .. } => {
                Ok(FileEntry::Unknown { rest })
            }
        }
    }
}

impl FileEntry {
    #[must_use]
    pub fn id(&self) -> Option<&str> {
        let base = match self {
            FileEntry::Header { header } => return Some(&header.id),
            FileEntry::Unknown { rest } => {
                return rest.get("id").and_then(|v| v.as_str());
            }
            FileEntry::Message { base, .. }
            | FileEntry::ThinkingLevelChange { base, .. }
            | FileEntry::ServiceTierChange { base, .. }
            | FileEntry::ModelChange { base, .. }
            | FileEntry::Compaction { base, .. }
            | FileEntry::ContextEdit { base, .. }
            | FileEntry::ContextFork { base, .. }
            | FileEntry::BranchSummary { base, .. }
            | FileEntry::Custom { base, .. }
            | FileEntry::ChildUsageAttributed { base, .. }
            | FileEntry::Label { base, .. }
            | FileEntry::SessionInfo { base, .. }
            | FileEntry::SessionState { base, .. }
            | FileEntry::GitState { base, .. }
            | FileEntry::CustomMessage { base, .. } => base,
        };
        base.id.as_deref()
    }

    /// Parent entry id (None for the header / roots with no parent).
    #[must_use]
    pub fn parent_id(&self) -> Option<&str> {
        let base = match self {
            FileEntry::Header { .. } => return None,
            FileEntry::Unknown { rest } => {
                return rest.get("parentId").and_then(|v| v.as_str());
            }
            FileEntry::Message { base, .. }
            | FileEntry::ThinkingLevelChange { base, .. }
            | FileEntry::ServiceTierChange { base, .. }
            | FileEntry::ModelChange { base, .. }
            | FileEntry::Compaction { base, .. }
            | FileEntry::ContextEdit { base, .. }
            | FileEntry::ContextFork { base, .. }
            | FileEntry::BranchSummary { base, .. }
            | FileEntry::Custom { base, .. }
            | FileEntry::ChildUsageAttributed { base, .. }
            | FileEntry::Label { base, .. }
            | FileEntry::SessionInfo { base, .. }
            | FileEntry::SessionState { base, .. }
            | FileEntry::GitState { base, .. }
            | FileEntry::CustomMessage { base, .. } => Some(base),
        };
        base?.parent_id.as_deref()
    }

    /// ISO-8601 entry timestamp; empty string when absent (older v1 lines).
    #[must_use]
    pub fn timestamp(&self) -> &str {
        let base = match self {
            FileEntry::Header { header } => return header.timestamp.as_str(),
            FileEntry::Unknown { rest } => {
                return rest
                    .get("timestamp")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default();
            }
            FileEntry::Message { base, .. }
            | FileEntry::ThinkingLevelChange { base, .. }
            | FileEntry::ServiceTierChange { base, .. }
            | FileEntry::ModelChange { base, .. }
            | FileEntry::Compaction { base, .. }
            | FileEntry::ContextEdit { base, .. }
            | FileEntry::ContextFork { base, .. }
            | FileEntry::BranchSummary { base, .. }
            | FileEntry::Custom { base, .. }
            | FileEntry::ChildUsageAttributed { base, .. }
            | FileEntry::Label { base, .. }
            | FileEntry::SessionInfo { base, .. }
            | FileEntry::SessionState { base, .. }
            | FileEntry::GitState { base, .. }
            | FileEntry::CustomMessage { base, .. } => base,
        };
        base.timestamp.as_deref().unwrap_or_default()
    }
}

/// Fields shared by every non-header entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntryBase {
    pub id: Option<String>,
    /// Parent entry id; null at the root of the session tree.
    #[serde(default)]
    pub parent_id: Option<String>,
    /// ISO-8601 timestamp.
    #[serde(default)]
    pub timestamp: Option<String>,
    #[serde(flatten)]
    pub rest: JsonMap,
}

#[cfg(test)]
mod tests {
    #[test]
    fn compaction_no_retained_boundary_is_null_without_normalizing_claimed_ids() {
        for boundary in [None, Some(""), Some("retained")] {
            let entry = CompactionEntry {
                summary: "archive".into(),
                first_kept_entry_id: boundary.map(str::to_owned),
                tokens_before: 1,
                ..Default::default()
            };
            let wire = serde_json::to_value(&entry).unwrap();
            assert_eq!(wire["firstKeptEntryId"], serde_json::json!(boundary));
            assert_eq!(
                serde_json::from_value::<CompactionEntry>(wire).unwrap(),
                entry
            );
        }
    }

    use super::*;

    fn entry(json: &str) -> FileEntry {
        serde_json::from_str(json).expect("deserialize entry")
    }

    fn assert_roundtrips(json: &str) {
        let original: Value = serde_json::from_str(json).unwrap();
        let out = serde_json::to_string(&entry(json)).expect("serialize entry");
        let reparsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(original, reparsed, "round trip changed the value: {out}");
    }

    #[test]
    fn unknown_entry_type_is_preserved_verbatim() {
        // Live shape from a daemon semantic-edge stream: must not fail the load.
        let json = r#"{"type":"request_started","request_id":"r","session_id":"s"}"#;
        let FileEntry::Unknown { rest } = entry(json) else {
            panic!("expected an Unknown entry");
        };
        assert_eq!(rest.get("request_id").and_then(Value::as_str), Some("r"));
        assert_roundtrips(json);
    }

    #[test]
    fn unknown_entry_keeps_tree_fields() {
        let json = r#"{"type":"future_kind","id":"f1","parentId":"p1","timestamp":"2026-01-01T00:00:00.000Z"}"#;
        let parsed = entry(json);
        assert_eq!(parsed.id(), Some("f1"));
        assert_eq!(parsed.parent_id(), Some("p1"));
        assert_eq!(parsed.timestamp(), "2026-01-01T00:00:00.000Z");
        assert_roundtrips(json);
    }

    #[test]
    fn malformed_known_entry_degrades_to_unknown_verbatim() {
        // A known tag with an invalid payload must not fail the whole load.
        let json = r#"{"type":"model_change","id":"m1","provider":123,"modelId":null}"#;
        let FileEntry::Unknown { rest } = entry(json) else {
            panic!("expected an Unknown entry");
        };
        assert_eq!(
            rest.get("type").and_then(Value::as_str),
            Some("model_change")
        );
        assert_roundtrips(json);
    }

    #[test]
    fn non_object_entry_is_rejected() {
        assert!(serde_json::from_str::<FileEntry>(r#""not an entry""#).is_err());
    }

    #[test]
    fn session_header_rejects_ids_that_are_not_a_file_name() {
        let ids = [
            "019a0000-0000-7000-8000-000000000000",
            "../../outside",
            "/abs/outside",
            "a\\b",
            "C:outside",
            "..",
            ".",
            "",
        ];
        let parsed: Vec<bool> = ids
            .iter()
            .map(|id| {
                let line = serde_json::json!({
                    "type": "session", "version": 3, "id": id,
                    "timestamp": "2026-01-01T00:00:00.000Z", "cwd": "/w"
                })
                .to_string();
                matches!(entry(&line), FileEntry::Header { .. })
            })
            .collect();
        assert_eq!(
            parsed,
            [true, false, false, false, false, false, false, false]
        );
    }
    #[test]
    fn custom_journal_payload_excludes_only_entry_envelope_and_keeps_exact_base() {
        let raw = r#"{ "type":"custom_message", "id":"owner-row", "parentId":"prior-row", "timestamp":"2026-10-24T15:00:00.123Z", "customType":"goal_context", "content":"exact accepted intent", "display":true, "details":{"id":"payload-id","timestamp":777}, "future":{"parentId":"payload-parent","native":"AAE="}, "futureNull":null }"#;
        let expected: CustomMessageEntry = serde_json::from_value(serde_json::json!({
            "customType":"goal_context", "content":"exact accepted intent", "display":true,
            "details":{"id":"payload-id","timestamp":777},
            "future":{"parentId":"payload-parent","native":"AAE="}, "futureNull":null
        }))
        .unwrap();
        let decoded = entry(raw);
        let FileEntry::CustomMessage { payload, base } = &decoded else {
            panic!("valid custom journal row expected")
        };
        assert_eq!(
            payload, &expected,
            "the real journal consumer gets exact semantic intent"
        );
        assert_eq!(base.id.as_deref(), Some("owner-row"));
        assert_eq!(base.parent_id.as_deref(), Some("prior-row"));
        assert_eq!(base.timestamp.as_deref(), Some("2026-10-24T15:00:00.123Z"));
        for key in ["id", "parentId", "timestamp"] {
            assert!(!payload.rest.contains_key(key));
        }
        assert_roundtrips(raw);
        assert_eq!(
            serde_json::to_value(&decoded).unwrap(),
            serde_json::from_str::<Value>(raw).unwrap()
        );
        // The journal-only boundary does not filter ordinary payload decoding.
        let standalone: CustomMessageEntry = serde_json::from_value(serde_json::json!({"customType":"opaque", "content":"body", "display":false, "id":"standalone-unknown"})).unwrap();
        assert_eq!(
            standalone.rest.get("id"),
            Some(&serde_json::json!("standalone-unknown"))
        );
    }

    #[test]
    fn context_edit_round_trips_ranges_points_and_notes() {
        let json = r#"{"type":"context_edit","id":"a1b2c3d4","parentId":"ee71d363","timestamp":"2026-11-21T01:31:02.771Z","by":"agent","changes":[{"op":"drop","at":[12,41]},{"op":"replace","at":41,"text":"review: 28 frames admitted, 44 affordable"},{"op":"insert","text":"STATE: reading native.rs:417","role":"notes"},{"op":"insert","text":"first twenty","role":"user","after":-20},{"op":"drop","at":[null,40]}]}"#;
        assert_roundtrips(json);
        let FileEntry::ContextEdit { payload, base } = entry(json) else {
            panic!("expected a context edit entry");
        };
        assert_eq!(base.id.as_deref(), Some("a1b2c3d4"));
        assert_eq!(base.parent_id.as_deref(), Some("ee71d363"));
        assert_eq!(payload.by, "agent");
        assert_eq!(
            payload.changes,
            vec![
                ContextChange::Drop {
                    at: ContextTarget::Range(ContextRange {
                        start: ContextRangeEnd::Position(12),
                        end: ContextRangeEnd::Position(41),
                    }),
                },
                ContextChange::Replace {
                    at: ContextSelector::Position(41),
                    text: "review: 28 frames admitted, 44 affordable".to_string(),
                },
                ContextChange::Insert {
                    text: "STATE: reading native.rs:417".to_string(),
                    role: ContextRole::Notes,
                    after: ContextAnchor::Position(-1),
                },
                ContextChange::Insert {
                    text: "first twenty".to_string(),
                    role: ContextRole::User,
                    after: ContextAnchor::Position(-20),
                },
                ContextChange::Drop {
                    at: ContextTarget::Range(ContextRange {
                        start: ContextRangeEnd::PathBound,
                        end: ContextRangeEnd::Position(40),
                    }),
                },
            ]
        );
    }

    #[test]
    fn insert_at_start_round_trips_as_a_string_anchor() {
        let json = r#"{"type":"context_edit","id":"e1","parentId":null,"timestamp":"2026-11-29T00:00:00Z","by":"agent","changes":[{"op":"insert","text":"before everything","role":"user","after":"start"}]}"#;
        assert_roundtrips(json);
        let FileEntry::ContextEdit { payload, .. } = entry(json) else {
            panic!("expected a context edit entry");
        };
        assert_eq!(
            payload.changes,
            vec![ContextChange::Insert {
                text: "before everything".to_string(),
                role: ContextRole::User,
                after: ContextAnchor::Start,
            }]
        );
    }

    #[test]
    fn a_patch_commit_round_trips_and_omits_an_empty_change_list() {
        let json = r#"{"type":"context_edit","id":"c3","parentId":"c2","timestamp":"2026-11-30T10:00:09.220Z","by":"agent","patch":{"hide":["c4","c5","c6","c7"],"place":[{"id":"c8","after":"c2"},{"id":"c9"}],"notes":["STATE: reading native.rs:417"]},"effect":{"kind":"collapse","turns":[3,6],"widened":false,"tokensBefore":4182,"tokensAfter":310,"anchorKind":"ids"}}"#;
        assert_roundtrips(json);
        let FileEntry::ContextEdit { payload, base } = entry(json) else {
            panic!("expected a context edit entry");
        };
        assert_eq!(base.id.as_deref(), Some("c3"));
        assert_eq!(base.parent_id.as_deref(), Some("c2"));
        assert!(payload.changes.is_empty(), "a patch carries no change list");
        let patch = payload.patch.expect("the composition it recorded");
        assert_eq!(patch.hide, vec!["c4", "c5", "c6", "c7"]);
        assert_eq!(
            patch.place,
            vec![
                ContextPlacement {
                    id: "c8".to_string(),
                    after: Some("c2".to_string()),
                },
                ContextPlacement {
                    id: "c9".to_string(),
                    after: None,
                },
            ]
        );
        assert_eq!(patch.notes, vec!["STATE: reading native.rs:417"]);
        let out = serde_json::to_string(&entry(json)).unwrap();
        assert!(!out.contains("changes"), "{out}");
    }

    #[test]
    fn an_older_edit_row_has_no_patch_and_an_empty_patch_writes_nothing() {
        let old = r#"{"type":"context_edit","id":"e1","parentId":null,"timestamp":"2026-11-29T00:00:00Z","by":"agent","changes":[{"op":"drop","at":[1,3]}]}"#;
        let FileEntry::ContextEdit { payload, .. } = entry(old) else {
            panic!("expected a context edit entry");
        };
        assert_eq!(payload.patch, None);

        let empty = ContextEditEntry {
            by: "agent".to_string(),
            changes: Vec::new(),
            patch: Some(ContextEditPatch::default()),
            note: None,
            effect: None,
        };
        let wire = serde_json::to_value(FileEntry::ContextEdit {
            payload: empty.clone(),
            base: EntryBase {
                id: Some("e2".to_string()),
                parent_id: None,
                timestamp: Some("2026-11-29T00:00:00Z".to_string()),
                rest: JsonMap::new(),
            },
        })
        .unwrap();
        assert!(wire.get("changes").is_none(), "{wire}");
        assert_eq!(wire["patch"], serde_json::json!({}));
        assert_eq!(
            serde_json::from_value::<FileEntry>(wire).unwrap(),
            FileEntry::ContextEdit {
                payload: empty,
                base: EntryBase {
                    id: Some("e2".to_string()),
                    parent_id: None,
                    timestamp: Some("2026-11-29T00:00:00Z".to_string()),
                    rest: JsonMap::new(),
                },
            }
        );
    }

    #[test]
    fn edit_effect_is_additive_and_omitted_when_absent() {
        let without = r#"{"type":"context_edit","id":"e1","parentId":null,"timestamp":"2026-11-29T00:00:00Z","by":"agent","changes":[]}"#;
        let FileEntry::ContextEdit { payload, .. } = entry(without) else {
            panic!("expected a context edit entry");
        };
        assert_eq!(payload.note, None);
        assert_eq!(payload.effect, None);
        let out = serde_json::to_string(&entry(without)).unwrap();
        assert!(!out.contains("note"), "{out}");
        assert!(!out.contains("effect"), "{out}");
        assert!(
            !out.contains("changes"),
            "an empty change list is not written back: {out}"
        );
        let with = r#"{"type":"context_edit","id":"e1","parentId":null,"timestamp":"2026-11-29T00:00:00Z","by":"agent","effect":{"kind":"collapse","turns":[12,19],"widened":true,"tokensBefore":4182,"tokensAfter":310,"anchorKind":"ids"}}"#;
        let FileEntry::ContextEdit { payload, .. } = entry(with) else {
            panic!("expected a context edit entry");
        };
        assert_eq!(
            payload.effect,
            Some(ContextEditNote {
                kind: ContextEditKind::Collapse,
                turns: vec![12, 19],
                widened: true,
                tokens_before: 4_182,
                tokens_after: 310,
                anchor_kind: ContextAnchorKind::Ids,
            })
        );
        assert_roundtrips(with);
    }

    #[test]
    fn an_old_text_note_still_parses_and_keeps_its_changes() {
        let row = r#"{"type":"context_edit","id":"e1","parentId":null,"timestamp":"2026-11-29T00:00:00Z","by":"agent","changes":[{"op":"drop","at":[1,3]}],"note":"why"}"#;
        let FileEntry::ContextEdit { payload, .. } = entry(row) else {
            panic!("an old note row stays a context edit");
        };
        assert_eq!(payload.note.as_deref(), Some("why"));
        assert_eq!(payload.effect, None);
        assert_eq!(payload.changes.len(), 1);
        assert_roundtrips(row);
    }

    #[derive(serde::Deserialize)]
    struct ReaderWithoutEffect {
        #[allow(dead_code)]
        by: String,
        changes: Vec<ContextChange>,
    }

    #[test]
    fn a_reader_that_does_not_model_the_effect_still_applies_the_changes() {
        let row = r#"{"type":"context_edit","id":"e1","parentId":null,"timestamp":"2026-11-29T00:00:00Z","by":"agent","changes":[{"op":"drop","at":[1,3]}],"effect":{"kind":"drop","turns":[1,2],"tokensBefore":400,"tokensAfter":0,"anchorKind":"position"},"future":true}"#;
        let FileEntry::ContextEdit { payload, .. } = entry(row) else {
            panic!("expected a context edit entry");
        };
        let effect = payload.effect.expect("the effect it models");
        assert_eq!(effect.kind, ContextEditKind::Drop);
        assert_eq!(effect.anchor_kind, ContextAnchorKind::Position);
        assert_eq!(effect.turns, vec![1, 2]);
        assert_eq!(payload.changes.len(), 1);

        let reader: ReaderWithoutEffect =
            serde_json::from_value(serde_json::to_value(entry(row)).unwrap())
                .expect("a reader without the field still parses the row");
        assert_eq!(reader.changes.len(), 1);
    }

    #[test]
    fn context_fork_row_round_trips_its_resolved_window() {
        let json = r#"{"type":"context_fork","id":"f1","parentId":null,"timestamp":"2026-11-29T00:00:00Z","parentSessionId":"p1","parentSessionPath":"/sessions/p1.jsonl","parentEntryId":"a2","firstKeptEntryId":"u1","retention":"shared","by":"agent"}"#;
        assert_roundtrips(json);
        let FileEntry::ContextFork { payload, base } = entry(json) else {
            panic!("expected a context fork entry");
        };
        assert_eq!(base.id.as_deref(), Some("f1"));
        assert_eq!(payload.parent_session_id, "p1");
        assert_eq!(payload.parent_entry_id, "a2");
        assert_eq!(payload.first_kept_entry_id.as_deref(), Some("u1"));
        assert_eq!(payload.retention, ForkRetention::Shared);
        assert_eq!(payload.by, ForkAuthor::Agent);
    }

    #[test]
    fn malformed_context_fork_payload_stays_an_unknown_row() {
        let json = r#"{"type":"context_fork","id":"f1","parentSessionId":"p1"}"#;
        let FileEntry::Unknown { rest } = entry(json) else {
            panic!("expected the permissive unknown row");
        };
        assert_eq!(
            rest.get("type").and_then(Value::as_str),
            Some("context_fork")
        );
        assert_eq!(rest.get("id").and_then(Value::as_str), Some("f1"));
    }

    #[test]
    fn insert_without_a_role_is_a_note_and_rejects_other_ops_keys() {
        let change =
            ContextChange::parse(&serde_json::json!({"op": "insert", "text": "STATE"})).unwrap();
        assert_eq!(
            change,
            ContextChange::Insert {
                text: "STATE".to_string(),
                role: ContextRole::Notes,
                after: ContextAnchor::Position(-1),
            }
        );
        let error =
            ContextChange::parse(&serde_json::json!({"op": "insert", "text": "x", "at": 1}))
                .unwrap_err();
        assert!(error.contains("does not use key 'at'"), "{error}");
        let error = ContextChange::parse(
            &serde_json::json!({"op": "insert", "text": "x", "role": "system"}),
        )
        .unwrap_err();
        assert!(error.contains("role of user"), "{error}");
    }

    #[test]
    fn malformed_custom_journal_base_remains_unknown_losslessly() {
        let raw = r#"{"type":"custom_message","id":37,"parentId":"prior","timestamp":"t","customType":"opaque","content":"body","display":false,"future":{"native":"AAE="}}"#;
        assert!(matches!(entry(raw), FileEntry::Unknown { .. }));
        assert_roundtrips(raw);
    }

    #[test]
    fn decode_entry_separates_an_unmodelled_type_from_a_failed_payload() {
        let unmodelled =
            serde_json::json!({"type":"request_started","request_id":"r","session_id":"s"});
        let DecodedEntry::UnknownTag(rest) = decode_entry(&unmodelled).unwrap() else {
            panic!("an unmodelled type is not a payload failure");
        };
        assert_eq!(rest.get("request_id").and_then(Value::as_str), Some("r"));

        let bad =
            serde_json::json!({"type":"model_change","id":"m1","provider":123,"modelId":null});
        let DecodedEntry::BadPayload {
            rest,
            type_tag,
            id,
            error,
        } = decode_entry(&bad).unwrap()
        else {
            panic!("a modelled type with a bad payload is not an unmodelled type");
        };
        assert_eq!(type_tag, "model_change");
        assert_eq!(id.as_deref(), Some("m1"));
        assert!(!error.is_empty());
        assert_eq!(rest.get("provider"), Some(&serde_json::json!(123)));

        let known = serde_json::json!({
            "type":"session_info", "id":"s1", "parentId":null,
            "timestamp":"2026-01-01T00:00:00.000Z", "name":"n"
        });
        assert!(matches!(
            decode_entry(&known).unwrap(),
            DecodedEntry::Known(FileEntry::SessionInfo { .. })
        ));
    }

    #[test]
    fn decode_entry_calls_an_unparsable_edit_anchor_a_bad_payload() {
        let row = serde_json::json!({
            "type":"context_edit", "id":"e1", "parentId":"p1",
            "timestamp":"2026-11-21T01:31:02.771Z", "by":"agent",
            "changes":[{"op":"insert","text":"STATE","after":{"entry":"p1"}}]
        });
        let DecodedEntry::BadPayload {
            type_tag,
            id,
            error,
            ..
        } = decode_entry(&row).unwrap()
        else {
            panic!("an anchor this build cannot parse is a bad payload");
        };
        assert_eq!(type_tag, "context_edit");
        assert_eq!(id.as_deref(), Some("e1"));
        assert!(error.contains("after"), "{error}");
        assert!(matches!(entry(&row.to_string()), FileEntry::Unknown { .. }));
    }

    #[test]
    fn decode_entry_calls_a_row_without_a_type_string_unmodelled() {
        for row in [
            serde_json::json!({"id":"a","parentId":null,"timestamp":"t"}),
            serde_json::json!({"type":3,"id":"a"}),
            serde_json::json!({"type":null}),
        ] {
            let DecodedEntry::UnknownTag(rest) = decode_entry(&row).unwrap() else {
                panic!("a row with no type string names no modelled kind: {row}");
            };
            assert_eq!(
                rest.get("id").and_then(Value::as_str),
                row.get("id").and_then(Value::as_str)
            );
        }
    }

    #[test]
    fn decode_entry_rejects_only_a_row_that_is_not_an_object() {
        assert!(decode_entry(&serde_json::json!("not an entry")).is_err());
        assert!(decode_entry(&serde_json::json!([1, 2])).is_err());
    }
}
