//! Session entry parsing, migration, context reconstruction, and tree.
pub mod artifacts;
pub mod collapse;
pub mod discovery;
pub mod fork;
mod history;
pub(crate) mod record;
pub mod region;
pub use history::{request_window, RequestWindow};
pub(crate) use history::{walk_history, HistoryWalk};
pub use pa_types::session_view::UsageDrift;
pub mod manager;
pub mod manager_ext;
pub mod media;
pub mod metadata;
pub mod read;
pub mod storage;
pub mod view;
pub use view::{from_log, rows_without_header};
pub mod window;
mod window_cache;

use std::collections::HashMap;

use pa_types::session::EntryBase;
use pa_types::session::{
    decode_entry, AgentMessage, CompactionEntry, CustomMessage, CustomMessageEntry, DecodedEntry,
    FileEntry, SessionHeader,
};

/// Current on-disk session format version.
pub const CURRENT_SESSION_VERSION: u32 = 4;

/// The newest format every ordinary row fits. A row that only a later format
/// can hold names that version explicitly.
pub const BASE_SESSION_VERSION: u32 = 3;

/// Why this build refuses a session log's declared format.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HeaderGateError {
    /// The log does not begin with a valid session header.
    #[error("session log has no valid header")]
    NoHeader,
    /// A newer build wrote the log: its rows are not this build's to interpret.
    #[error(
        "session log is format v{version}, written by a newer build; this build ({build}) reads up to v{supported}"
    )]
    TooNew {
        version: u32,
        supported: u32,
        build: &'static str,
    },
    /// An older log is readable but not resumable: a flush compares the
    /// manager's rows against the file's own rows, so the two formats must be
    /// the same one.
    #[error(
        "session log is format v{version}; appending needs at least v{supported}, and this build never rewrites an older log"
    )]
    NotWritable { version: u32, supported: u32 },
    /// The row belongs to a newer format than the log it would be written to.
    #[error("this row needs session format v{required}; the session log is v{version}")]
    RowNeedsNewer { required: u32, version: u32 },
}

/// The one read gate: a log at this build's format or older is readable.
///
/// # Errors
/// [`HeaderGateError::TooNew`] when a newer build wrote the log.
pub fn check_header(header: &SessionHeader) -> Result<u32, HeaderGateError> {
    let version = header.version.unwrap_or(1);
    if version > CURRENT_SESSION_VERSION {
        return Err(HeaderGateError::TooNew {
            version,
            supported: CURRENT_SESSION_VERSION,
            build: env!("CARGO_PKG_VERSION"),
        });
    }
    Ok(version)
}

/// The writable gate: a log at the v3 base or newer may be resumed or copied,
/// because every row written into it is checked against its own version first.
/// A v1/v2 log has no stable ids and stays read-only.
///
/// A v3 log never contains a v4-only row: every durable write goes through
/// `SessionManager::persist_entry` or the log-tail funnel, and each checks
/// `required_version` first. A new v4 payload in an ordinary kind must extend
/// `required_version` at its write site.
///
/// # Errors
/// [`HeaderGateError::TooNew`] for a newer log, [`HeaderGateError::NotWritable`]
/// for a v1/v2 one.
pub fn check_writable_header(header: &SessionHeader) -> Result<u32, HeaderGateError> {
    let version = check_header(header)?;
    if version < BASE_SESSION_VERSION {
        return Err(HeaderGateError::NotWritable {
            version,
            supported: BASE_SESSION_VERSION,
        });
    }
    Ok(version)
}

/// The format version a row needs before a log may hold it. The match has no
/// wildcard on purpose: a new row kind has to state its version when it lands,
/// which is what keeps a newer row out of an older log.
///
/// A kind is not the whole obligation. When a newer format adds a payload shape
/// to an existing kind, the write site must check it too: a `context_edit` that
/// carries a span anchor or a note needs v4 even though the kind is v3, so the
/// version-4 landing has to extend this check at the row it writes and prove a
/// v3 log refuses it.
#[must_use]
pub fn required_version(entry: &FileEntry) -> u32 {
    match entry {
        FileEntry::ContextFork { .. } => 4,
        FileEntry::ContextEdit { payload, .. } if edit_requires_v4(payload) => {
            CURRENT_SESSION_VERSION
        }
        FileEntry::Header { .. }
        | FileEntry::Message { .. }
        | FileEntry::ThinkingLevelChange { .. }
        | FileEntry::ServiceTierChange { .. }
        | FileEntry::ModelChange { .. }
        | FileEntry::Compaction { .. }
        | FileEntry::BranchSummary { .. }
        | FileEntry::Custom { .. }
        | FileEntry::ChildUsageAttributed { .. }
        | FileEntry::Label { .. }
        | FileEntry::SessionInfo { .. }
        | FileEntry::SessionState { .. }
        | FileEntry::GitState { .. }
        | FileEntry::CustomMessage { .. }
        | FileEntry::ContextEdit { .. } => BASE_SESSION_VERSION,
        FileEntry::Unknown { .. } => 0,
    }
}

/// The write gate for one row: the log must already be at least the format the
/// row needs. A header that declares no version is format v1, not "no
/// requirement" — the same reading [`check_header`] uses, so a write never
/// slips into a log the roster already calls unresumable.
///
/// # Errors
/// [`HeaderGateError::RowNeedsNewer`] when the row's format is newer than the
/// log's.
pub fn check_row_version(
    entry: &FileEntry,
    log_version: Option<u32>,
) -> Result<(), HeaderGateError> {
    let required = required_version(entry);
    let version = log_version.unwrap_or(1);
    if required > version {
        return Err(HeaderGateError::RowNeedsNewer { required, version });
    }
    Ok(())
}

/// The format a context edit needs, as the writer checks it before it appends.
#[must_use]
pub fn edit_version(payload: &pa_types::session::ContextEditEntry) -> u32 {
    if edit_requires_v4(payload) {
        CURRENT_SESSION_VERSION
    } else {
        BASE_SESSION_VERSION
    }
}

/// Whether a context edit uses a v4-only form: a composition patch, the start
/// anchor, or the effect.
#[must_use]
pub fn edit_requires_v4(payload: &pa_types::session::ContextEditEntry) -> bool {
    payload.patch.is_some()
        || payload.effect.is_some()
        || payload.changes.iter().any(|change| {
            matches!(
                change,
                pa_types::session::ContextChange::Insert {
                    after: pa_types::session::ContextAnchor::Start,
                    ..
                }
            )
        })
}

/// `custom` entry `customType` marking that this session has already drawn
/// the Anthropic subscription ban-risk warning (operator directive
/// 2026-09-29: the warning fires once per session LIFECYCLE, not once per
/// TUI instance — the shown-state persists in the session's own durable
/// store, exactly like `thread_goal_state`, so a reattach or a resume of
/// the same session reads the row and skips the warning; a genuinely new
/// session, or a fresh auth landing, shows it once). The row's `data` is
/// `{ "shown": true }`.
pub const ANTHROPIC_WARNING_SHOWN_CUSTOM_TYPE: &str = "anthropic_subscription_warning_shown";

/// Entry types that can represent user intent (vs. daemon bookkeeping).
pub const CONTENT_ENTRY_TYPES: [&str; 10] = [
    "message",
    "custom_message",
    "custom",
    "model_change",
    "thinking_level_change",
    "service_tier_change",
    "session_info",
    "label",
    "compaction",
    "branch_summary",
];

/// ISO-8601 timestamp -> unix milliseconds (best effort, UTC assumed).
#[must_use]
pub fn timestamp_to_millis(timestamp: &str) -> u64 {
    // Accept common forms: with/without fractional seconds and Z/offset.
    timeparse(timestamp).unwrap_or(0)
}

fn timeparse(timestamp: &str) -> Option<u64> {
    // Minimal ISO-8601 parser for the formats the product writes:
    // YYYY-MM-DDTHH:MM:SS(.fff)?(Z|+HH:MM|+HHMM)?
    let bytes = timestamp.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    let num = |from: usize, to: usize| -> Option<i64> {
        std::str::from_utf8(&bytes[from..to]).ok()?.parse().ok()
    };
    let (year, month, day) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (hour, minute, second) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    // days from civil epoch
    let days = civil_days(year, month, day)?;
    let mut millis = ((days * 86_400) + hour * 3_600 + minute * 60 + second) * 1_000;
    let mut rest = &timestamp[19..];
    if rest.starts_with('.') {
        let fraction_end = rest[1..]
            .find(|c: char| !c.is_ascii_digit())
            .map_or(rest.len(), |idx| idx + 1);
        let fraction = &rest[1..fraction_end];
        let millis_part: u64 = fraction
            .chars()
            .take(3)
            .collect::<String>()
            .parse()
            .unwrap_or(0);
        millis += millis_part as i64;
        rest = &rest[fraction_end..];
    }
    if let Some(offset) = rest.strip_prefix('+') {
        let (h, m) = parse_offset(offset)?;
        millis -= h * 3_600_000 + m * 60_000;
    } else if let Some(offset) = rest.strip_prefix('-') {
        let (h, m) = parse_offset(offset)?;
        millis += h * 3_600_000 + m * 60_000;
    }
    Some(millis.max(0) as u64)
}

fn parse_offset(offset: &str) -> Option<(i64, i64)> {
    let offset = offset.trim_end_matches('Z').trim_end_matches('Z');
    let offset = offset.trim();
    if offset.is_empty() {
        return Some((0, 0));
    }
    let (h, m) = offset.split_once(':').unwrap_or((offset, "0"));
    Some((h.parse().ok()?, m.parse().ok()?))
}

fn civil_days(year: i64, month: i64, day: i64) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

/// Parse a session file body into entries.
///
/// Every JSON-object row is kept: one this build models becomes its typed
/// entry, one it does not, or whose payload will not decode, stays as
/// [`FileEntry::Unknown`] with its `id` and `parentId` intact. Dropping the
/// row instead would break the parent chain at that point, and a walk from the
/// leaf could no longer reach any row before it. A line that is not a JSON
/// object carries no row and is skipped.
#[must_use]
pub fn parse_session_entries(content: &str) -> Vec<FileEntry> {
    let mut entries = Vec::new();
    for line in content.trim().lines() {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        match decode_entry(&value) {
            Ok(DecodedEntry::Known(entry)) => entries.push(entry),
            Ok(DecodedEntry::UnknownTag(rest) | DecodedEntry::BadPayload { rest, .. }) => {
                entries.push(FileEntry::Unknown { rest });
            }
            Err(_) => {}
        }
    }
    apply_child_usage_attributions(&mut entries);
    entries
}

/// Fold `child_usage_attributed` aggregates into their target assistant
/// messages so replayed sessions see the same usage the live turn did.
fn apply_child_usage_attributions(entries: &mut [FileEntry]) {
    // Rows before the newest fork came from the parent and were folded there;
    // attributions about them must not be billed again in the child view.
    let boundary = entries
        .iter()
        .rposition(|entry| matches!(entry, FileEntry::ContextFork { .. }))
        .map_or(0, |index| index + 1);
    let mut assistant_index: HashMap<String, usize> = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        if let FileEntry::Message {
            message: AgentMessage::Assistant(_assistant),
            ..
        } = entry
        {
            if let Some(id) = entry.id().map(str::to_string) {
                assistant_index.insert(id, index);
            }
        }
    }
    let mut updates: Vec<(usize, pa_types::ai::Usage)> = Vec::new();
    for entry in &entries[boundary..] {
        if let FileEntry::ChildUsageAttributed { payload, .. } = entry {
            if let Some(&target_index) =
                Some(payload.target_id.as_str()).and_then(|id| assistant_index.get(id))
            {
                updates.push((target_index, payload.aggregate_usage.clone()));
            }
        }
    }
    for (index, usage) in updates {
        if let FileEntry::Message {
            message: AgentMessage::Assistant(assistant),
            ..
        } = &mut entries[index]
        {
            assistant.usage = usage;
        }
    }
}

fn generate_id(existing: &std::collections::HashSet<String>) -> String {
    for _ in 0..100 {
        let id = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
        if !existing.contains(&id) {
            return id;
        }
    }
    uuid::Uuid::new_v4().to_string()
}

/// v1 had no ids; threads are the whole file.
fn migrate_v1_to_v2(entries: &mut [FileEntry]) {
    let mut ids = std::collections::HashSet::new();
    let mut prev_id: Option<String> = None;
    let mut compaction_fixes: Vec<(usize, usize)> = Vec::new();
    let mut position = 0usize;
    for entry in entries.iter_mut() {
        if let FileEntry::Header { header } = entry {
            header.version = Some(2);
            position += 1;
            continue;
        }
        let id = generate_id(&ids);
        ids.insert(id.clone());
        if let Some(base) = entry_base_mut(entry) {
            base.id = Some(id.clone());
            base.parent_id.clone_from(&prev_id);
        }
        prev_id = Some(id);
        // Compaction firstKeptEntryIndex references an earlier entry whose id
        // this pass just assigned; resolve after the loop.
        if let FileEntry::Compaction { payload, .. } = entry {
            if let Some(index) = payload
                .details
                .as_ref()
                .and_then(|details| details.get("firstKeptEntryIndex"))
                .and_then(serde_json::Value::as_u64)
            {
                compaction_fixes.push((position, index as usize));
            }
        }
        position += 1;
    }
    for (compaction_position, target_index) in compaction_fixes {
        let Some(target_id) = entries
            .get(target_index)
            .and_then(|entry| entry.id())
            .map(str::to_string)
        else {
            continue;
        };
        if let FileEntry::Compaction { payload, .. } = &mut entries[compaction_position] {
            payload.first_kept_entry_id = Some(target_id);
        }
    }
}

fn entry_base_mut(entry: &mut FileEntry) -> Option<&mut EntryBase> {
    match entry {
        FileEntry::Header { .. } | FileEntry::Unknown { .. } => None,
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
    }
}

/// v3 renamed the `hookMessage` role to `custom`.
fn migrate_v2_to_v3(entries: &mut [FileEntry]) {
    for entry in entries.iter_mut() {
        if let FileEntry::Header { header } = entry {
            header.version = Some(3);
        }
        // hookMessage -> custom happens through raw JSON (AgentMessage
        // deserializes unknown roles into Unknown); the payload-level
        // rewrite happens in migrate hooks upstream (v2->v3 in the TS port).
    }
}

/// Migrate entries to the current version; true when a rewrite happened.
pub fn migrate_to_current_version(entries: &mut [FileEntry]) -> bool {
    let version = entries
        .iter()
        .find_map(|entry| match entry {
            FileEntry::Header { header } => Some(header.version.unwrap_or(1)),
            _ => None,
        })
        .unwrap_or(1);
    if version >= CURRENT_SESSION_VERSION {
        return false;
    }
    if version < 2 {
        migrate_v1_to_v2(entries);
    }
    if version < 3 {
        migrate_v2_to_v3(entries);
    }
    true
}

pub fn migrate_session_entries(entries: &mut [FileEntry]) {
    migrate_to_current_version(entries);
}

/// The latest compaction on a leaf's ancestor path, or the last one anywhere.
#[must_use]
pub fn get_latest_compaction_entry(entries: &[FileEntry]) -> Option<&CompactionEntry> {
    entries.iter().rev().find_map(|entry| match entry {
        FileEntry::Compaction { payload, .. } => Some(payload),
        _ => None,
    })
}

pub(super) fn is_bootstrap_entry(entry: &FileEntry) -> bool {
    matches!(
        entry,
        FileEntry::Header { .. }
            | FileEntry::ModelChange { .. }
            | FileEntry::ThinkingLevelChange { .. }
            | FileEntry::ServiceTierChange { .. }
    ) || matches!(entry,FileEntry::Custom{payload,..} if payload.custom_type==pa_types::session::CONTEXT_SELECTION_CUSTOM_TYPE)
}

/// Reconstructed conversation state at a leaf.
pub struct SessionContext {
    /// Accepted archive to validate and expand before a model call.
    pub archive: Option<pa_types::session::ContextArchive>,
    pub messages: Vec<AgentMessage>,
    pub thinking_level: String,
    pub service_tier: Option<pa_types::ai::ServiceTier>,
    pub model: Option<(String, String)>,
    /// Correction the newest usage anchor needs because context edits changed
    /// the view; [`UsageDrift::default`] for an unedited session.
    pub usage_drift: UsageDrift,
}

#[must_use]
pub fn build_session_context(entries: &[FileEntry], leaf_id: Option<&str>) -> SessionContext {
    let mut walk = walk_history(entries, leaf_id);
    let messages = walk.messages();
    SessionContext {
        archive: walk.archive.take(),
        messages,
        thinking_level: walk.thinking_level,
        service_tier: walk.service_tier,
        model: walk.model,
        usage_drift: walk.usage_drift,
    }
}

pub(crate) fn create_custom_message(
    payload: &CustomMessageEntry,
    entry: &FileEntry,
) -> CustomMessage {
    CustomMessage {
        custom_type: payload.custom_type.clone(),
        content: payload.content.clone(),
        display: payload.display,
        details: payload.details.clone(),
        timestamp: timestamp_to_millis(entry.timestamp()),
        rest: payload.rest.clone(),
    }
}

#[cfg(test)]
mod context_tests {
    use super::build_session_context;
    use super::parse_session_entries;
    use pa_types::session::AgentMessage;

    fn assistant_json(id: &str, parent: &str, model: &str, usage_in: u64) -> String {
        serde_json::json!({
            "type": "message",
            "id": id,
            "parentId": if parent == "null" { serde_json::Value::Null } else { serde_json::json!(parent) },
            "timestamp": "2024-01-01T00:00:00.000Z",
            "message": {
                "role": "assistant",
                "content": [],
                "api": "anthropic-messages",
                "provider": "anthropic",
                "model": model,
                "usage": {
                    "input": usage_in,
                    "output": 1,
                    "cacheRead": 0,
                    "cacheWrite": 0,
                    "totalTokens": usage_in,
                    "cost": { "input": usage_in, "output": 1, "cacheRead": 0, "cacheWrite": 0, "total": usage_in }
                },
                "stopReason": "stop",
                "timestamp": 0
            }
        })
        .to_string()
    }

    fn header_with(version: Option<u32>) -> super::SessionHeader {
        super::SessionHeader {
            version,
            id: "s".to_string(),
            timestamp: "2026-01-01T00:00:00.000Z".to_string(),
            cwd: "/w".to_string(),
            parent_session: None,
            rlm_depth: None,
            git: None,
            rest: pa_types::JsonMap::new(),
        }
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn the_read_gate_accepts_older_formats_and_refuses_a_newer_one() {
        let current = super::CURRENT_SESSION_VERSION;
        assert_eq!(
            super::check_header(&header_with(Some(current))).unwrap(),
            current
        );
        assert_eq!(super::check_header(&header_with(Some(1))).unwrap(), 1);
        assert_eq!(super::check_header(&header_with(Some(2))).unwrap(), 2);
        assert_eq!(
            super::check_header(&header_with(None)).unwrap(),
            1,
            "a v1 log declares no version"
        );
        let error = super::check_header(&header_with(Some(current + 1))).unwrap_err();
        let text = error.to_string();
        assert!(text.contains(&format!("format v{}", current + 1)), "{text}");
        assert!(text.contains(&format!("reads up to v{current}")), "{text}");

        assert!(super::check_writable_header(&header_with(Some(current))).is_ok());
        assert!(super::check_writable_header(&header_with(Some(3))).is_ok());
        assert!(super::check_writable_header(&header_with(Some(2))).is_err());
        assert!(super::check_writable_header(&header_with(None)).is_err());
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn every_row_kind_states_the_format_it_needs() {
        let rows = parse_session_entries(
            r#"{"type":"session","id":"s","version":3,"cwd":"/w","timestamp":"2024-01-01T00:00:00.000Z"}
{"type":"session_info","id":"i","parentId":null,"timestamp":"t","name":"n"}
{"type":"request_started","id":"r","request_id":"x"}
"#,
        );
        assert_eq!(rows.len(), 3);
        assert_eq!(
            super::required_version(&rows[0]),
            super::BASE_SESSION_VERSION
        );
        assert_eq!(
            super::required_version(&rows[1]),
            super::BASE_SESSION_VERSION
        );
        assert_eq!(
            super::required_version(&rows[2]),
            0,
            "an unmodelled row states no requirement this build can know"
        );
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn context_walks_parent_chain() {
        let content = format!(
            r#"
{{"type":"session","id":"s","timestamp":"2024-01-01T00:00:00.000Z","cwd":"/w","version":3}}
{{"type":"message","id":"u1","parentId":null,"timestamp":"2024-01-01T00:00:01.000Z","message":{{"role":"user","content":[{{"type":"text","text":"hi"}}],"timestamp":0}}}}
{assistant_json}
{{"type":"thinking_level_change","id":"t1","parentId":"a1","timestamp":"2024-01-01T00:00:03.000Z","thinkingLevel":"high"}}
{{"type":"model_change","id":"m1","parentId":"t1","timestamp":"2024-01-01T00:00:04.000Z","provider":"openai","modelId":"gpt-x"}}
"#,
            assistant_json = assistant_json("a1", "u1", "claude-x", 10),
        );
        let entries = parse_session_entries(&content);
        let session_context = build_session_context(&entries, None);
        assert_eq!(session_context.thinking_level, "high");
        assert_eq!(
            session_context.model,
            Some(("openai".to_string(), "gpt-x".to_string()))
        );
        assert_eq!(session_context.messages.len(), 2);
        assert!(matches!(session_context.messages[0], AgentMessage::User(_)));
        assert!(matches!(
            session_context.messages[1],
            AgentMessage::Assistant(_)
        ));
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn compaction_rebuilds_summary_first() {
        let content = String::from(
            r#"
{"type":"session","id":"s","timestamp":"2024-01-01T00:00:00.000Z","cwd":"/w","version":3}
{"type":"message","id":"u1","parentId":null,"timestamp":"2024-01-01T00:00:01.000Z","message":{"role":"user","content":"old","timestamp":0}}
{"type":"message","id":"u2","parentId":"u1","timestamp":"2024-01-01T00:00:02.000Z","message":{"role":"user","content":"kept","timestamp":0}}
{"type":"compaction","id":"c1","parentId":"u2","timestamp":"2024-01-01T00:00:03.000Z","summary":"the story so far","firstKeptEntryId":"u2","tokensBefore":1234}
{"type":"message","id":"u3","parentId":"c1","timestamp":"2024-01-01T00:00:04.000Z","message":{"role":"user","content":"after","timestamp":0}}
"#,
        );
        let entries = parse_session_entries(&content);
        let session_context = build_session_context(&entries, None);
        // Summary message, then kept message, then post-compaction message.
        assert_eq!(session_context.messages.len(), 3);
        match &session_context.messages[0] {
            AgentMessage::CompactionSummary(summary) => {
                assert_eq!(summary.summary, "the story so far");
                assert_eq!(summary.tokens_before, 1234);
                assert_eq!(summary.retained_message_count, Some(1));
            }
            _ => panic!("expected compaction summary first"),
        }
        match &session_context.messages[2] {
            AgentMessage::User(user) => {
                assert_eq!(user.content.text(), "after");
            }
            _ => panic!("expected final user message"),
        }
        // The retained pre-compaction message follows the summary.
        match &session_context.messages[1] {
            AgentMessage::User(user) => assert_eq!(user.content.text(), "kept"),
            _ => panic!("expected retained user message"),
        }
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn child_usage_before_the_fork_does_not_bill_again() {
        let content = format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n",
            r#"{"type":"session","id":"p","version":3,"cwd":"/w","timestamp":"2026-01-01T00:00:00Z"}"#,
            assistant_json("a1", "null", "m", 100),
            r#"{"type":"child_usage_attributed","id":"c1","parentId":"a1","timestamp":"2026-01-01T00:00:02Z","targetId":"a1","childUsage":{"input":50,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":50,"cost":{"input":50,"output":0,"cacheRead":0,"cacheWrite":0,"total":50}},"aggregateUsage":{"input":150,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":150,"cost":{"input":150,"output":0,"cacheRead":0,"cacheWrite":0,"total":150}}}"#,
            r#"{"type":"context_fork","id":"f1","parentId":"c1","timestamp":"2026-01-01T00:00:03Z","parentSessionId":"p","parentEntryId":"a1","retention":"shared","by":"agent"}"#,
            assistant_json("a2", "f1", "m", 20),
            r#"{"type":"child_usage_attributed","id":"c2","parentId":"a2","timestamp":"2026-01-01T00:00:05Z","targetId":"a2","childUsage":{"input":10,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":10,"cost":{"input":10,"output":0,"cacheRead":0,"cacheWrite":0,"total":10}},"aggregateUsage":{"input":30,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":30,"cost":{"input":30,"output":0,"cacheRead":0,"cacheWrite":0,"total":30}}}"#,
        );
        let entries = parse_session_entries(&content);
        let usage = |id: &str| {
            entries
                .iter()
                .find(|entry| entry.id() == Some(id))
                .and_then(|entry| match entry {
                    pa_types::session::FileEntry::Message {
                        message: AgentMessage::Assistant(assistant),
                        ..
                    } => Some(assistant.usage.clone()),
                    _ => None,
                })
                .expect("assistant usage")
        };
        assert_eq!(usage("a1").input, 100);
        assert_eq!(usage("a2").input, 30);
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn child_usage_attribution_folds_into_assistant() {
        let content = format!(
            r#"
{{"type":"session","id":"s","timestamp":"2024-01-01T00:00:00.000Z","cwd":"/w","version":3}}
{assistant}
{{"type":"child_usage_attributed","id":"c1","parentId":"a1","timestamp":"2024-01-01T00:00:02.000Z","targetId":"a1","origin":"spawn_task","childUsage":{{"input":50,"output":5,"cacheRead":0,"cacheWrite":0,"totalTokens":55,"cost":{{"input":50,"output":5,"cacheRead":0,"cacheWrite":0,"total":55}}}},"aggregateUsage":{{"input":100,"output":10,"cacheRead":0,"cacheWrite":0,"totalTokens":110,"cost":{{"input":100,"output":10,"cacheRead":0,"cacheWrite":0,"total":110}}}}}}
"#,
            assistant = assistant_json("a1", "null", "m", 10),
        );
        let entries = parse_session_entries(&content);
        // The folded usage replaces the stored one on replay.
        if let Some(pa_types::session::FileEntry::Message {
            message: AgentMessage::Assistant(assistant),
            ..
        }) = entries.iter().find(|entry| entry.id() == Some("a1"))
        {
            assert_eq!(assistant.usage.input, 100);
        } else {
            panic!("assistant entry missing");
        }
    }

    #[test]
    fn required_version_marks_v4_only_shapes() {
        let parse = |value: serde_json::Value| -> pa_types::session::FileEntry {
            serde_json::from_value(value).expect("entry")
        };
        assert_eq!(
            super::required_version(&parse(serde_json::json!({
                "type": "context_fork", "id": "f1", "parentSessionId": "p", "parentEntryId": "a1"
            }))),
            4
        );
        assert_eq!(
            super::required_version(&parse(serde_json::json!({
                "type": "context_edit", "id": "e1", "by": "agent",
                "changes": [{"op": "insert", "text": "x", "after": "start"}]
            }))),
            4
        );
        assert_eq!(
            super::required_version(&parse(serde_json::json!({
                "type": "context_edit", "id": "e1", "by": "agent", "changes": [],
                "note": "why"
            }))),
            3,
            "a text note an older writer wrote does not raise the format"
        );
        assert_eq!(
            super::required_version(&parse(serde_json::json!({
                "type": "context_edit", "id": "e1", "by": "agent", "changes": [],
                "effect": {"kind": "drop", "turns": [1, 2], "tokensBefore": 10,
                           "tokensAfter": 0, "anchorKind": "ids"}
            }))),
            4
        );
        for ordinary in [
            serde_json::json!({"op": "insert", "text": "x"}),
            serde_json::json!({"op": "insert", "text": "x", "after": -1}),
            serde_json::json!({"op": "drop", "at": [12, 41]}),
            serde_json::json!({"op": "replace", "at": 41, "text": "x"}),
        ] {
            assert_eq!(
                super::required_version(&parse(serde_json::json!({
                    "type": "context_edit", "id": "e1", "by": "agent",
                    "changes": [ordinary]
                }))),
                3
            );
        }
    }
}
