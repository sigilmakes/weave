//! The session view: one projection of a session log into record order, the
//! live request view, labels, and per-row provenance.
//!
//! The view is total: a projection of any row list returns a value. A row this
//! build cannot interpret degrades to [`Place::NotSent`], a recorded edit that
//! no longer resolves to [`Place::Stale`] with the walk's own message, and a
//! missing fork hop to [`Unresolved`]. Nothing here opens a file, reads a clock,
//! or consults a registry.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::ai::ServiceTier;
use crate::session::{ContextRole, FileEntry};

/// One input row: a record entry and whose file it came from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputRow {
    pub entry: FileEntry,
    pub origin: Origin,
}

impl InputRow {
    /// A row from this session's own log.
    #[must_use]
    pub fn owned(entry: FileEntry) -> Self {
        Self {
            entry,
            origin: Origin::Owned,
        }
    }
}

/// Where an input row came from. Phase 2 composes a borrowed prefix from a
/// parent session; Phase 1a produces only [`Origin::Owned`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Origin {
    Owned,
    Borrowed { session: String, entry: String },
}

/// A fork hop the composition could not resolve. The view carries it without
/// failing; Phase 2 reports it through the tree and the edit warning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Unresolved {
    pub session: String,
    pub missing: String,
    pub reason: String,
}

/// Session-wide facts derivable from the row list. The header is not a row, so
/// a caller that needs the header's own fields reads them from its store.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionFacts {
    /// Active label per target entry id, last write wins.
    pub labels: BTreeMap<String, Label>,
}

/// One active entry label and the label row that set it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Label {
    pub text: String,
    /// Id of the `label` entry that set it.
    pub by: String,
    pub timestamp: String,
}

/// One root-to-leaf projection of a session record at one active leaf.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionView {
    pub facts: SessionFacts,
    /// Record order: one row per record row, `rows[i].index == i`. The
    /// `session` header is not a record row.
    pub rows: Vec<Row>,
    /// Request order: what the model is sent.
    pub live: LiveView,
    /// This session's fork marker; `None` when it was not forked.
    pub fork: Option<ForkMark>,
    /// Fork hops composition could not resolve, echoed from the constructor.
    pub unresolved: Vec<Unresolved>,
}

impl SessionView {
    /// The recorded row at a record position.
    #[must_use]
    pub fn row(&self, index: usize) -> Option<&Row> {
        self.rows.get(index)
    }

    /// The live view position of a record-backed entry id.
    #[must_use]
    pub fn position_of(&self, id: &str) -> Option<u32> {
        self.live
            .entries
            .iter()
            .position(|entry| entry.id.as_deref() == Some(id))
            .and_then(|position| u32::try_from(position).ok())
    }

    /// The live entry at a view position.
    #[must_use]
    pub fn entry_at(&self, position: u32) -> Option<&ViewEntry> {
        self.live.entries.get(position as usize)
    }
}

/// One recorded row plus what it contributes to the request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Row {
    /// Position in the record row list. The `session` header is not a row, so
    /// this indexes the header-stripped list, not a file's raw entry slice.
    pub index: usize,
    /// The record row, unmodified.
    pub entry: FileEntry,
    pub origin: Origin,
    /// Number of parent links to a root within this row list; 0 for a root or
    /// an orphan. Computed iteratively, never recursively.
    pub depth: u32,
    /// Direct children in this row list.
    pub children: u32,
    /// Active label for this row's id, if any.
    pub label: Option<Label>,
    pub place: Place,
    /// Position on the composed spine: the live view position for a row the
    /// request carries, or the seam where an applied `context_edit` commit
    /// changed the view. `None` for a row the view does not reach, so a reader
    /// can draw the composition as the spine and everything else below it.
    /// Absent in a row a daemon that predates the spine wrote, which reads as
    /// `None`.
    #[serde(default)]
    pub view_position: Option<u32>,
    /// Set when an edit replaced this row's text; the new text is the live
    /// entry at `place`'s position.
    pub replaced_by: Option<String>,
    /// Present on `context_edit` rows, including one that applied no change.
    pub effect: Option<Effect>,
}

/// What one recorded row contributes to the request at this leaf.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Place {
    /// Contributes the live view entry at this position.
    InView { position: u32 },
    /// A `context_edit` row that took effect; contributes no entry itself.
    Applied,
    /// A recorded edit that no longer resolves; carries the walk's message.
    Stale { error: String },
    /// An applied edit removed it from the view.
    Dropped { by: String },
    /// A compaction or archive removed it from the view.
    Covered { by: String },
    /// A tool result whose assistant call left the view; kept in `hidden`,
    /// never sent.
    Unpaired,
    /// On the path, bookkeeping: never in the request.
    NotSent,
    /// Not on this leaf's root-to-leaf path.
    OffPath,
}

/// The live request view, in request order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveView {
    pub entries: Vec<ViewEntry>,
    /// Sent-entry token sum: entries without a provider message (notes, the
    /// native archive's view-only summary) are excluded.
    pub estimate: u64,
    pub drift: UsageDrift,
    /// Mirrors `drift.anchor_lost`.
    pub anchor_lost: bool,
    /// Record-backed entries the walk stopped showing.
    pub hidden: u32,
    pub hidden_estimate: u64,
    /// Tool calls the request leaves out because no result answers them.
    pub unpaired_calls: u32,
    /// Edits on the path that no longer resolved.
    pub skipped_edits: u32,
    /// The leaf the view was built for: the caller's leaf when it names a row,
    /// otherwise the record's last row.
    pub active_leaf: Option<String>,
    /// The active archive's representation, when a compaction contributed one.
    pub archive: Option<ArchiveKind>,
    /// Live view position of the active compaction summary. `None` once an
    /// edit removes the archive row.
    pub archive_row: Option<u32>,
    pub model: Option<ModelRef>,
    pub thinking_level: String,
    pub service_tier: Option<ServiceTier>,
}

impl LiveView {
    /// The view-relative turn number at a live position.
    #[must_use]
    pub fn turn_at(&self, position: usize) -> Option<u32> {
        self.entries.get(position).map(|entry| entry.turn)
    }
}

/// How the active archive is represented to the provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ArchiveKind {
    /// A portable compaction summary entry is sent in the request.
    Portable,
    /// A provider-native archive is expanded at the stream boundary; the view
    /// carries a view-only summary entry that is not a message.
    Native,
}

/// One entry of the live request view.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewEntry {
    /// Source entry id; `None` for an inserted entry.
    pub id: Option<String>,
    /// Record position for a record-backed entry; `None` for an inserted entry.
    pub source: Option<u32>,
    pub role: ContextRole,
    pub tokens: u64,
    pub text: String,
    /// View-relative turn number, starting at 1. It advances exactly on
    /// [`ContextRole::User`] in live order, so a compaction summary remains a
    /// turn boundary.
    pub turn: u32,
    /// Position in the session's recorded order.
    pub seq: usize,
}

/// Serving model of the newest assistant row, as the walk resolved it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRef {
    pub provider: String,
    pub model_id: String,
}

/// How far the newest provider-reported usage has drifted from what the view
/// now costs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageDrift {
    /// Signed token delta from edits applied above the newest usage anchor.
    pub tokens: i64,
    /// Set when the anchor itself stopped being sent.
    pub anchor_lost: bool,
    /// Timestamp of the newest compaction on the path.
    pub boundary: Option<u64>,
}

impl UsageDrift {
    #[must_use]
    pub fn is_clean(self) -> bool {
        self.tokens == 0 && !self.anchor_lost
    }
}

/// What one `context_edit` row did to the view.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Effect {
    /// Touched entries, in view order.
    pub touched: Vec<Touch>,
    /// The live view size before this row applied.
    pub before: Size,
    /// The live view size after this row applied.
    pub after: Size,
    pub drift_delta: i64,
    /// This edit moved the newest usage anchor out of the view.
    pub anchor_lost: bool,
}

/// A live view size. `estimate` counts sent entries only, matching
/// [`LiveView::estimate`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Size {
    pub entries: u32,
    pub estimate: u64,
}

/// One entry a `context_edit` changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Touch {
    pub kind: TouchKind,
    pub reference: EntryRef,
    /// View-relative turn at the touched entry's position.
    pub turn: u32,
    pub tokens_before: u64,
    pub tokens_after: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TouchKind {
    Drop,
    Replace,
    Insert,
}

/// What a touch names: a record entry, or an entry inserted by an edit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EntryRef {
    Record(String),
    Inserted { edit: String, slot: u32 },
}

/// A session's fork marker. Phase 2 fills it; Phase 1a always leaves it `None`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForkMark {
    pub parent_session: String,
    pub parent_entry: Option<String>,
    pub first_kept_entry: Option<String>,
    /// False when the parent hop could not be resolved.
    pub resolved: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{AgentMessage, EntryBase};
    use serde_json::Map;

    fn row(view_position: Option<u32>) -> Row {
        Row {
            index: 0,
            entry: FileEntry::Message {
                message: AgentMessage::User(crate::ai::UserMessage {
                    content: crate::ai::UserContent::Text("hi".to_string()),
                    timestamp: 0,
                    rest: Map::default(),
                }),
                base: EntryBase {
                    id: Some("u1".to_string()),
                    parent_id: None,
                    timestamp: Some("2024-01-01T00:00:00.000Z".to_string()),
                    rest: Map::default(),
                },
            },
            origin: Origin::Owned,
            depth: 0,
            children: 0,
            label: None,
            place: Place::InView { position: 0 },
            view_position,
            replaced_by: None,
            effect: None,
        }
    }

    #[test]
    fn a_row_without_a_view_position_reads_as_the_derivation_tree() {
        let projected = serde_json::to_value(row(Some(7))).expect("encode a projected row");
        let mut older = projected.clone();
        older
            .as_object_mut()
            .expect("a row object")
            .remove("viewPosition")
            .expect("the field the spine added");

        assert_eq!(
            serde_json::from_value::<Row>(older).expect("an older daemon's row"),
            row(None),
            "a reader that predates the spine sees a row with no projection"
        );
        assert_eq!(
            serde_json::from_value::<Row>(projected).expect("round trip"),
            row(Some(7))
        );
    }
}
