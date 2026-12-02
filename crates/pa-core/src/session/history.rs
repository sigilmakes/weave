//! The history view: one ordered walk from the root to the leaf that applies
//! every substitution on the way — compaction summaries and model-authored
//! context edits — and yields the entries the request is built from.

use std::collections::{HashMap, HashSet};

use pa_types::ai::{
    AssistantContentBlock, AssistantMessage, TextContent, ToolResultMessage, UserContent,
    UserMessage,
};
use pa_types::session::{
    AgentMessage, BranchSummaryMessage, CompactionEntry, CompactionSummaryMessage, ContextAnchor,
    ContextArchive, ContextChange, ContextEditEntry, ContextRange, ContextRangeEnd, ContextRole,
    ContextSelector, ContextTarget, FileEntry,
};
use pa_types::session_view::{EntryRef, Size, Touch, TouchKind, UsageDrift};

use super::{create_custom_message, timestamp_to_millis};
use crate::session_engine::compaction::estimate_tokens;

/// One entry of the model-facing history view.
#[derive(Debug, Clone)]
pub struct HistoryEntry {
    /// Source entry id; `None` for an inserted entry, which lives inside the
    /// edit row that added it and has no identity of its own.
    pub id: Option<String>,
    /// Index into the session entries for a record-backed entry.
    pub source: Option<usize>,
    pub role: ContextRole,
    pub tokens: u64,
    pub text: String,
    /// The message this entry contributes to the request; `None` for notes,
    /// which never reach the provider.
    pub message: Option<AgentMessage>,
    /// 1-based user turn the entry belongs to.
    pub turn: usize,
    /// Position in the session's recorded order; stable across later edits, so
    /// a view sort can fall back to it.
    pub seq: usize,
    /// The edit and slot that created this entry, for inserted entries.
    pub(crate) inserted: Option<InsertedRef>,
}

/// Identity of one entry an edit inserted, stable across later edits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InsertedRef {
    pub edit: String,
    pub slot: u32,
}

/// What one applied edit removed, replaced, and inserted.
///
/// Counts what the edit named. A row the pairing repair removes afterwards, a
/// result stranded by a dropped call, is not counted; `Applied.after.entries`
/// counts what the view holds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EditCounts {
    pub dropped: usize,
    pub replaced: usize,
    pub inserted: usize,
}

/// What one applied edit did to the live view.
#[derive(Debug, Clone)]
pub struct Applied {
    pub counts: EditCounts,
    /// The view position the commit occupies: the entry count after the last
    /// change it made. A reader draws the commit at that seam, so the rows it
    /// imported sit above it and the surviving rows behind it below.
    pub seam: u32,
    /// The live view size before this row applied.
    pub before: Size,
    /// The live view size after this row applied.
    pub after: Size,
    /// Change in the usage correction contributed by this edit.
    pub drift_delta: i64,
    /// This edit moved the newest usage anchor out of the view.
    pub anchor_lost: bool,
    /// Entries this edit dropped, replaced, or inserted, in view order.
    pub touched: Vec<Touch>,
}

/// What one edit resolved against the view it was planned against, before the
/// view is rebuilt: the rows that leave, the rows that take another row's
/// place, the rows imported at a position, and the notes appended at the end.
struct EditCommit {
    dropped: HashSet<usize>,
    replaced: HashMap<usize, HistoryEntry>,
    inserted: Vec<(usize, u32, HistoryEntry)>,
    notes: Vec<String>,
}

/// Which row removed an entry from the live view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HiddenBy {
    Edit(usize),
    Compaction(usize),
    /// The row's tool call is not in the view, so the provider would refuse it.
    Unpaired,
}

/// Why a change list that counts view positions cannot be replayed once a
/// composition commit has moved the view: the positions it recorded address a
/// view the record no longer expresses, so it would drop or replace other rows.
const COMPOSED_POSITIONS: &str = "context_edit addresses the view by position, and an earlier commit composed this record's view; the row was planned against a view this record no longer expresses";

/// Whether a change list was planned against view positions rather than ids.
fn positional(edit: &ContextEditEntry) -> bool {
    edit.patch.is_none()
        && edit.effect.as_ref().is_some_and(|effect| {
            effect.anchor_kind == pa_types::session::ContextAnchorKind::Position
        })
}

/// The outcome of one recorded edit row, as the walk applied it.
#[derive(Debug, Clone)]
pub(crate) enum WalkEditResult {
    Applied(Applied),
    Stale(String),
}

/// Provenance the walk records for the projection, all captured on its single
/// pass over the path.
#[derive(Debug, Clone, Default)]
pub(crate) struct WalkTrace {
    /// Record row -> the edit or compaction row that removed it.
    pub hidden_by: HashMap<usize, HiddenBy>,
    /// Record row -> the edit row that replaced its text.
    pub replaced_by: HashMap<usize, usize>,
    /// Context edit row -> its outcome.
    pub edit_results: HashMap<usize, WalkEditResult>,
    /// The compaction row whose archive the walk accepted.
    pub archive_source: Option<usize>,
}

impl WalkTrace {
    /// The row that removed a record row from the view, when the walk recorded one.
    #[must_use]
    pub(crate) fn removed_by(&self, source: usize) -> Option<HiddenBy> {
        self.hidden_by.get(&source).copied()
    }
}

/// The state one root-to-leaf walk carries: the live view plus the settings
/// resolved on the same pass.
#[derive(Debug, Clone)]
pub struct HistoryWalk {
    /// The live view, in request order.
    pub entries: Vec<HistoryEntry>,
    /// Record-backed entries the walk stopped showing (dropped by an edit or
    /// covered by a compaction).
    pub hidden: Vec<HistoryEntry>,
    pub thinking_level: String,
    pub service_tier: Option<pa_types::ai::ServiceTier>,
    pub model: Option<(String, String)>,
    pub archive: Option<ContextArchive>,
    path: Vec<usize>,
    path_position: HashMap<usize, usize>,
    path_ids: HashSet<String>,
    session_ids: HashSet<String>,
    turn: usize,
    next_seq: usize,
    /// The compaction entry whose archive this walk accepted.
    archive_source: Option<usize>,
    /// Edits on the path that no longer resolved and were left out of the view.
    pub skipped_edits: usize,
    /// Correction the newest usage anchor needs because edits changed the view.
    pub usage_drift: UsageDrift,
    /// Provenance captured on this pass, for the session view projection.
    trace: WalkTrace,
    /// The edit row currently being applied, as `(record index, id)`.
    current_edit: Option<(usize, Option<String>)>,
    /// A composition commit on this path applied, so the view is no longer the
    /// record's derivation order.
    composed: bool,
}

/// One request window resolved back to record or edit-row ids.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestWindow {
    /// The row that starts the borrowed prefix: a record row, or the edit row
    /// that produced an inserted first message.
    pub first_kept_entry_id: String,
    /// The row at the pin: a record row, or the edit row for the last inserted
    /// message.
    pub last_entry_id: String,
    /// Request-visible messages the window carries after the sent-message
    /// repair.
    pub messages: usize,
}

/// Resolve the last `count` request-visible messages of one leaf to the rows a
/// fork can borrow.
#[must_use]
pub fn request_window(
    entries: &[FileEntry],
    leaf: Option<&str>,
    count: usize,
) -> Option<RequestWindow> {
    walk_history(entries, leaf).request_window(count)
}

impl HistoryWalk {
    /// Provenance captured on this pass.
    #[must_use]
    pub(crate) fn trace(&self) -> &WalkTrace {
        &self.trace
    }

    /// Record positions on the root-to-leaf path, in root-to-leaf order.
    #[must_use]
    pub(crate) fn path_rows(&self) -> &[usize] {
        &self.path
    }
}

/// Walk the root-to-leaf path and apply every substitution on it.
#[must_use]
pub fn walk_history(entries: &[FileEntry], leaf_id: Option<&str>) -> HistoryWalk {
    let by_id: HashMap<&str, usize> = entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| entry.id().map(|id| (id, index)))
        .collect();
    let leaf_index = match leaf_id {
        Some("") | None => entries.len().checked_sub(1),
        Some(id) => by_id.get(id).copied(),
    };
    let mut walk = HistoryWalk {
        entries: Vec::new(),
        hidden: Vec::new(),
        thinking_level: "off".to_string(),
        service_tier: None,
        model: None,
        archive: None,
        path: Vec::new(),
        path_position: HashMap::new(),
        path_ids: HashSet::new(),
        session_ids: entries
            .iter()
            .filter_map(|entry| entry.id().map(str::to_owned))
            .collect(),
        turn: 0,
        next_seq: 0,
        archive_source: None,
        skipped_edits: 0,
        usage_drift: UsageDrift::default(),
        trace: WalkTrace::default(),
        current_edit: None,
        composed: false,
    };
    let Some(leaf_index) = leaf_index else {
        return walk;
    };
    let mut visited = HashSet::new();
    let mut current = Some(leaf_index);
    while let Some(index) = current {
        if !visited.insert(index) {
            break;
        }
        walk.path.push(index);
        current = entries[index]
            .parent_id()
            .and_then(|parent_id| by_id.get(parent_id).copied());
    }
    walk.path.reverse();
    walk.path_position = walk
        .path
        .iter()
        .enumerate()
        .map(|(position, index)| (*index, position))
        .collect();
    walk.path_ids = walk
        .path
        .iter()
        .filter_map(|index| entries[*index].id().map(str::to_owned))
        .collect();
    let path = walk.path.clone();
    for index in path {
        walk.visit(entries, index);
    }
    walk.drop_unpaired_results();
    walk
}

impl HistoryWalk {
    /// The tokens the request carries after the repair `messages` makes: by
    /// construction the figure a sent-entry sum gets wrong, because a row can
    /// stay in the view while some or all of it is not sent.
    #[must_use]
    pub fn sent_estimate(&self) -> u64 {
        sent_estimate_of(&self.entries)
    }

    /// A tool result whose call is not in the view is an orphan: a provider
    /// rejects the whole request for one unknown `tool_call_id`, and a row
    /// imported from another build can lose its call and keep its result. The
    /// result stays in the record and leaves the view.
    fn drop_unpaired_results(&mut self) {
        let unpaired = take_unpaired_results(&mut self.entries);
        for entry in &unpaired {
            if let Some(source) = entry.source {
                self.trace.hidden_by.insert(source, HiddenBy::Unpaired);
            }
        }
        self.hidden.extend(unpaired);
    }

    /// Assistant tool calls the view carries with no result beside them: a tool
    /// still running, a turn that ended, or a row whose result was lost. One
    /// such call is enough for a provider to refuse every later request.
    #[must_use]
    pub fn unpaired_calls(&self) -> usize {
        unpaired_calls_of(&self.entries)
    }

    /// The messages the request is built from: notes never cross to the
    /// provider, and an unpaired tool call is left out of its row rather than
    /// sent alone, which is the one repair a provider cannot refuse.
    #[must_use]
    pub fn messages(&self) -> Vec<AgentMessage> {
        sent_messages(&self.entries)
    }

    /// How many messages the request carries, counted without building them.
    #[must_use]
    pub fn message_count(&self) -> usize {
        sent_count(&self.entries)
    }

    /// Resolve the last `count` sent messages to the rows a fork can borrow.
    /// The first kept message maps to its source row, or to the edit row that
    /// produced it when it was inserted. `None` when the view sends nothing.
    #[must_use]
    pub fn request_window(&self, count: usize) -> Option<RequestWindow> {
        let results = result_ids(&self.entries);
        let sent: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let message = entry.message.as_ref()?;
                if let AgentMessage::Assistant(assistant) = message {
                    if strands_row(assistant, &results) {
                        return None;
                    }
                }
                Some(index)
            })
            .collect();
        let mut start = sent.len().saturating_sub(count);
        if let Some(AgentMessage::ToolResult(result)) = sent
            .get(start)
            .and_then(|index| self.entries[*index].message.as_ref())
        {
            let kept = &sent[start..];
            let call_kept = kept
                .iter()
                .any(|index| has_tool_call(&self.entries[*index], result.tool_call_id.as_str()));
            if !call_kept {
                if let Some(pair) = sent[..start].iter().rposition(|index| {
                    has_tool_call(&self.entries[*index], result.tool_call_id.as_str())
                }) {
                    start = pair;
                }
            }
        }
        let kept = &sent[start..];
        let first = window_entry_id(&self.entries[*kept.first()?])?;
        let last = window_entry_id(&self.entries[*kept.last()?])?;
        Some(RequestWindow {
            first_kept_entry_id: first,
            last_entry_id: last,
            messages: kept.len(),
        })
    }

    /// A record-backed entry by id, live or dropped from the live view.
    #[must_use]
    pub fn entry_by_id(&self, id: &str) -> Option<&HistoryEntry> {
        self.entries
            .iter()
            .chain(self.hidden.iter())
            .find(|entry| entry.id.as_deref() == Some(id))
    }

    /// Resolve one target against the live view, returning its positions.
    ///
    /// # Errors
    ///
    /// Returns the rule and the target that rejected the selector.
    pub fn resolve(&self, target: &ContextTarget) -> Result<Vec<usize>, String> {
        self.resolve_target(&self.entries, target)
    }

    fn visit(&mut self, entries: &[FileEntry], index: usize) {
        match &entries[index] {
            FileEntry::ThinkingLevelChange { payload, .. } => {
                self.thinking_level.clone_from(&payload.thinking_level);
            }
            FileEntry::ServiceTierChange { payload, .. } => {
                self.service_tier = payload.service_tier;
            }
            FileEntry::ModelChange { payload, .. } => {
                self.model = Some((payload.provider.clone(), payload.model_id.clone()));
            }
            FileEntry::Message {
                message: AgentMessage::Assistant(assistant),
                ..
            } => {
                self.model = Some((assistant.provider.clone(), assistant.model.clone()));
                self.push(entries, index);
            }
            FileEntry::Compaction { payload, .. } => {
                let payload = payload.clone();
                self.apply_compaction(entries, index, &payload);
            }
            FileEntry::ContextEdit { payload, .. } => {
                let payload = payload.clone();
                let timestamp = timestamp_to_millis(entries[index].timestamp());
                self.current_edit = Some((index, entries[index].id().map(str::to_owned)));
                let outcome = self.apply_edit(&payload, entries, timestamp);
                self.current_edit = None;
                match outcome {
                    Ok(applied) => {
                        if payload.patch.is_some() {
                            self.composed = true;
                        }
                        self.trace
                            .edit_results
                            .insert(index, WalkEditResult::Applied(applied));
                    }
                    Err(error) => {
                        self.skipped_edits += 1;
                        self.trace
                            .edit_results
                            .insert(index, WalkEditResult::Stale(error));
                    }
                }
            }
            _ => self.push(entries, index),
        }
    }

    fn push(&mut self, entries: &[FileEntry], index: usize) {
        let Some(message) = message_from_entry(&entries[index]) else {
            return;
        };
        let id = entries[index].id().map(str::to_owned);
        self.push_message(id, Some(index), message);
    }

    fn push_message(&mut self, id: Option<String>, source: Option<usize>, message: AgentMessage) {
        if crate::session_engine::compaction::has_usage(&message) {
            // A fresh observation describes the view as it stands now, edits and
            // all, so the correction the previous anchor needed no longer applies.
            // The compaction boundary stays: usage reported before it is still
            // not about this request.
            self.usage_drift = UsageDrift {
                boundary: self.usage_drift.boundary,
                ..UsageDrift::default()
            };
        }
        let role = role_of(&message);
        let turn = self.advance_turn(role);
        let seq = self.next_seq;
        self.next_seq += 1;
        self.entries.push(HistoryEntry {
            id,
            source,
            role,
            tokens: estimate_tokens(&message),
            text: message_text(&message),
            message: Some(message),
            turn,
            seq,
            inserted: None,
        });
    }

    fn advance_turn(&mut self, role: ContextRole) -> usize {
        if role == ContextRole::User {
            self.turn += 1;
        }
        self.turn.max(1)
    }

    fn apply_compaction(&mut self, entries: &[FileEntry], index: usize, payload: &CompactionEntry) {
        self.archive.clone_from(&payload.context_archive);
        self.archive_source = Some(index);
        self.trace.archive_source = Some(index);
        let portable = self.archive.as_ref().is_none_or(|archive| {
            matches!(
                archive.representation,
                pa_types::session::ContextRepresentation::Standard { .. }
            )
        });
        let covered: Option<HashSet<&str>> = self.archive.as_ref().map(|archive| {
            archive
                .covered_entry_ids
                .iter()
                .map(String::as_str)
                .collect()
        });
        let first_kept = payload.first_kept_entry_id.as_deref().and_then(|id| {
            self.path
                .iter()
                .position(|other| entries[*other].id() == Some(id))
        });
        let mut retained = Vec::new();
        for entry in std::mem::take(&mut self.entries) {
            let source = entry.source;
            let keep = match source {
                // An inserted note is not a covered record; it survives.
                None => true,
                Some(source) => match (&covered, first_kept) {
                    (Some(covered), _) => {
                        entry.id.as_deref().is_some_and(|id| !covered.contains(id))
                    }
                    (None, Some(first_kept)) => self
                        .path_position
                        .get(&source)
                        .is_some_and(|position| *position >= first_kept),
                    (None, None) => false,
                },
            };
            if keep {
                retained.push(entry);
            } else {
                if let Some(source) = source {
                    self.trace
                        .hidden_by
                        .insert(source, HiddenBy::Compaction(index));
                }
                self.hidden.push(entry);
            }
        }
        let retained_messages = retained
            .iter()
            .filter(|entry| entry.message.is_some())
            .count();
        self.turn = 0;
        self.entries = Vec::new();
        if !portable && self.archive.is_some() {
            // A native archive is expanded at the stream boundary, so its
            // summary is part of what the model reads without being one message
            // in the view: expose it as a view-only entry. It stands in the
            // turn position a portable summary takes, so the first kept message
            // opens the next turn.
            let turn = self.advance_turn(ContextRole::User);
            let summary = payload.summary.clone();
            self.entries.push(HistoryEntry {
                id: entries[index].id().map(str::to_owned),
                source: Some(index),
                role: ContextRole::User,
                tokens: text_tokens(&summary),
                text: summary,
                message: None,
                turn,
                seq: self.next_seq,
                inserted: None,
            });
            self.next_seq += 1;
            self.turn = turn;
        }
        if portable {
            let message = AgentMessage::CompactionSummary(CompactionSummaryMessage {
                rest: pa_types::JsonMap::new(),
                summary: payload.summary.clone(),
                tokens_before: payload.tokens_before,
                retained_message_count: Some(retained_messages as u64),
                custom_instructions: payload.custom_instructions.clone(),
                timestamp: timestamp_to_millis(entries[index].timestamp()),
            });
            let id = entries[index].id().map(str::to_owned);
            self.push_message(id, Some(index), message);
        }
        for entry in retained {
            let turn = self.advance_turn(entry.role);
            self.entries.push(HistoryEntry { turn, ..entry });
        }
        // Every usage observation and every edit correction so far is about the
        // prefix this compaction just replaced.
        self.usage_drift = UsageDrift {
            boundary: Some(timestamp_to_millis(entries[index].timestamp())),
            ..UsageDrift::default()
        };
    }

    /// Apply one edit to the live view. Every selector resolves against the
    /// view as it stood before this call, so no change can invalidate another.
    /// A tool result whose call already left the view is removed first, which
    /// is what makes a recorded position resolve to the row the plan counted;
    /// an edit that is rejected leaves the rest of the view as it was.
    ///
    /// # Errors
    ///
    /// Returns the rule and the target that rejected the edit: a tool result
    /// dropped without its call, a changed assistant tool call, a selector off
    /// the current path, a range spanning branches, an unknown op, or a key the
    /// op does not use.
    pub fn apply(&mut self, edit: &ContextEditEntry, timestamp: u64) -> Result<Applied, String> {
        // A position the planner recorded counts rows of the view it planned
        // against, so a row the repair hides must be gone before one resolves:
        // during a replay the walk is still building and the hide would
        // otherwise happen after the edit already moved past it.
        self.drop_unpaired_results();
        let snapshot = self.entries.clone();
        let before = view_size(&snapshot);
        let before_turns = turn_numbers(&snapshot);
        let before_drift = self.usage_drift;
        let anchor = last_usage_anchor(&snapshot);
        let edit_id = self
            .current_edit
            .as_ref()
            .and_then(|(_, id)| id.clone())
            .unwrap_or_default();
        let mut drift = self.usage_drift;
        let mut anchor_lost = drift.anchor_lost;
        let mut dropped: HashSet<usize> = HashSet::new();
        let mut replaced: HashMap<usize, HistoryEntry> = HashMap::new();
        let mut inserted: Vec<(usize, u32, HistoryEntry)> = Vec::new();
        let mut insert_slot = 0u32;
        for change in &edit.changes {
            match change {
                ContextChange::Drop { at } => {
                    for position in self.resolve_target(&snapshot, at)? {
                        if replaced.contains_key(&position) {
                            return Err(format!(
                                "context_edit drop and replace name the same entry: {}",
                                describe(&snapshot[position], position)
                            ));
                        }
                        if snapshot[position].message.is_some() {
                            if anchor.is_some_and(|anchor| position == anchor) {
                                anchor_lost = true;
                            } else if anchor.is_some_and(|anchor| position < anchor) {
                                drift.tokens -= token_delta(&snapshot[position]);
                            }
                        }
                        dropped.insert(position);
                    }
                }
                ContextChange::Replace { at, text } => {
                    let position = self.resolve_point(&snapshot, at)?;
                    if dropped.contains(&position) {
                        return Err(format!(
                            "context_edit drop and replace name the same entry: {}",
                            describe(&snapshot[position], position)
                        ));
                    }
                    let entry = &snapshot[position];
                    if entry.role == ContextRole::Assistant
                        && assistant_has_tool_calls(entry.message.as_ref())
                    {
                        return Err(format!(
                            "context_edit replaces the tool calls of assistant entry {}",
                            entry.id.as_deref().unwrap_or("<inserted>")
                        ));
                    }
                    let mut replacement = entry.clone();
                    replacement.text.clone_from(text);
                    replacement.message =
                        replaced_message(replacement.role, text, entry.message.as_ref());
                    replacement.tokens = replacement
                        .message
                        .as_ref()
                        .map_or_else(|| text_tokens(&replacement.text), estimate_tokens);
                    if replacement.message.is_some() {
                        if anchor.is_some_and(|anchor| position == anchor) {
                            anchor_lost = true;
                        } else if anchor.is_some_and(|anchor| position < anchor) {
                            drift.tokens += token_delta(&replacement) - token_delta(entry);
                        }
                    }
                    replaced.insert(position, replacement);
                }
                ContextChange::Insert { text, role, after } => {
                    if !matches!(role, ContextRole::User | ContextRole::Notes) {
                        return Err(format!(
                            "context_edit insert cannot create a '{}' entry; insert user or notes",
                            role.as_str()
                        ));
                    }
                    let after_position = self.resolve_anchor(&snapshot, after)?;
                    // A row prepended at Start takes its turn and sequence from
                    // the row it precedes, so it is never the newest.
                    let neighbour = match after_position {
                        Some(position) => snapshot.get(position),
                        None => snapshot.first(),
                    };
                    let entry = inserted_entry(
                        *role,
                        text,
                        neighbour,
                        self.turn.max(1),
                        timestamp,
                        InsertedRef {
                            edit: edit_id.clone(),
                            slot: insert_slot,
                        },
                    );
                    insert_slot += 1;
                    if anchor.is_some_and(|anchor| after_position.map_or(0, |at| at + 1) <= anchor)
                        && entry.message.is_some()
                    {
                        drift.tokens += i64::from(u32::try_from(entry.tokens).unwrap_or(u32::MAX));
                    }
                    let insert_turn = after_position
                        .and_then(|position| before_turns.get(position))
                        .copied()
                        .unwrap_or(1);
                    inserted.push((
                        after_position.map_or(0, |position| position + 1),
                        insert_turn,
                        entry,
                    ));
                }
            }
        }
        self.commit_view(
            &snapshot,
            EditCommit {
                dropped,
                replaced,
                inserted,
                notes: Vec::new(),
            },
            &before_turns,
            before,
            before_drift,
            drift,
            anchor_lost,
        )
    }

    /// Apply one recorded edit row in whichever vocabulary it carries: a patch
    /// commit composes rows that already exist, a change list brings its own
    /// content. One row never holds both.
    ///
    /// A change list that counts view positions cannot be replayed once a
    /// commit has composed this record's view, and the refusal belongs here
    /// rather than at the replay call site: the write path proves a planned
    /// row through this same entry point, so a rule only replay enforced let
    /// the editor accept a row the next walk would drop.
    ///
    /// # Errors
    ///
    /// Returns the rule and the identifier that rejected the edit.
    pub fn apply_edit(
        &mut self,
        edit: &ContextEditEntry,
        entries: &[FileEntry],
        timestamp: u64,
    ) -> Result<Applied, String> {
        if self.composed && positional(edit) {
            return Err(COMPOSED_POSITIONS.to_string());
        }
        match &edit.patch {
            Some(patch) => self.apply_patch(patch, entries),
            None => self.apply(edit, timestamp),
        }
    }

    /// Apply one composition commit: hide the recorded rows it names, import the
    /// recorded rows it places, and append its notes. Identifiers are the whole
    /// vocabulary, so nothing here reads a position of the previous view except
    /// the anchor a placement names.
    ///
    /// The patch is all-or-nothing. If a hide names a row the view no longer
    /// holds, or a placement names a row that is absent, unreadable, already in
    /// the view, or carried by a row that is not a message, the commit does not
    /// apply at all and the view shows more than the model asked for, never
    /// less.
    ///
    /// # Errors
    ///
    /// Returns the rule and the identifier that rejected the commit.
    fn apply_patch(
        &mut self,
        patch: &pa_types::session::ContextEditPatch,
        entries: &[FileEntry],
    ) -> Result<Applied, String> {
        self.drop_unpaired_results();
        let snapshot = self.entries.clone();
        let before = view_size(&snapshot);
        let before_turns = turn_numbers(&snapshot);
        let before_drift = self.usage_drift;
        let anchor = last_usage_anchor(&snapshot);
        let mut drift = self.usage_drift;
        let mut anchor_lost = drift.anchor_lost;
        let mut dropped: HashSet<usize> = HashSet::new();
        for id in &patch.hide {
            let position = position_of(&snapshot, id).ok_or_else(|| {
                format!("context_edit patch hides {id}, which is not in the current view")
            })?;
            if !dropped.insert(position) {
                continue;
            }
            let entry = &snapshot[position];
            if entry.message.is_some() {
                if anchor.is_some_and(|anchor| position == anchor) {
                    anchor_lost = true;
                } else if anchor.is_some_and(|anchor| position < anchor) {
                    drift.tokens -= token_delta(entry);
                }
            }
        }
        let by_id: HashMap<&str, usize> = entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| entry.id().map(|id| (id, index)))
            .collect();
        let mut placed: HashSet<&str> = HashSet::new();
        let mut inserted: Vec<(usize, u32, HistoryEntry)> = Vec::new();
        for placement in &patch.place {
            if !placed.insert(placement.id.as_str()) {
                return Err(format!("context_edit patch places {} twice", placement.id));
            }
            let record = *by_id.get(placement.id.as_str()).ok_or_else(|| {
                format!(
                    "context_edit patch places {}, which is not a row in this session",
                    placement.id
                )
            })?;
            if position_of(&snapshot, &placement.id).is_some() {
                return Err(format!(
                    "context_edit patch places {}, which is already in the view",
                    placement.id
                ));
            }
            if dropped.contains(&record) {
                return Err(format!(
                    "context_edit patch both hides and places {}",
                    placement.id
                ));
            }
            let message = message_from_entry(&entries[record]).ok_or_else(|| {
                format!(
                    "context_edit patch places {}, which carries no message",
                    placement.id
                )
            })?;
            let after = match &placement.after {
                None => None,
                Some(after) => Some(position_of(&snapshot, after).ok_or_else(|| {
                    format!(
                        "context_edit patch places {} after {after}, which is not in the current view",
                        placement.id
                    )
                })?),
            };
            let neighbour = match after {
                Some(position) => snapshot.get(position),
                None => snapshot.first(),
            };
            let entry = HistoryEntry {
                id: Some(placement.id.clone()),
                source: Some(record),
                role: role_of(&message),
                tokens: estimate_tokens(&message),
                text: message_text(&message),
                message: Some(message),
                turn: neighbour.map_or(1, |entry| entry.turn),
                seq: record,
                inserted: None,
            };
            if anchor.is_some_and(|anchor| after.map_or(0, |at| at + 1) <= anchor) {
                drift.tokens += token_delta(&entry);
            }
            let turn = after
                .and_then(|position| before_turns.get(position))
                .copied()
                .unwrap_or(1);
            inserted.push((after.map_or(0, |position| position + 1), turn, entry));
        }
        self.commit_view(
            &snapshot,
            EditCommit {
                dropped,
                replaced: HashMap::new(),
                inserted,
                notes: patch.notes.clone(),
            },
            &before_turns,
            before,
            before_drift,
            drift,
            anchor_lost,
        )
    }

    /// Assemble one edit's result over the view it was planned against: the
    /// hidden rows leave, the replacements take their place, the imported rows
    /// take their slots, and the notes land at the end. Recording the outcome
    /// and the drift correction is this call's whole remaining job.
    #[allow(clippy::too_many_arguments)]
    fn commit_view(
        &mut self,
        snapshot: &[HistoryEntry],
        commit: EditCommit,
        before_turns: &[u32],
        before: Size,
        before_drift: UsageDrift,
        drift: UsageDrift,
        mut anchor_lost: bool,
    ) -> Result<Applied, String> {
        let EditCommit {
            dropped,
            replaced,
            mut inserted,
            notes,
        } = commit;
        inserted.sort_by_key(|(position, _, _)| *position);
        let edit_source = self.current_edit.as_ref().map(|(index, _)| *index);
        let edit_id = self
            .current_edit
            .as_ref()
            .and_then(|(_, id)| id.clone())
            .unwrap_or_default();
        let mut view = Vec::with_capacity(snapshot.len() + inserted.len());
        let mut hidden = Vec::new();
        let mut seam: Option<usize> = None;
        let mut counts = EditCounts::default();
        let mut touched: Vec<(usize, u8, Touch)> =
            Vec::with_capacity(dropped.len() + replaced.len() + inserted.len());
        let mut cursor = 0usize;
        for (position, entry) in snapshot.iter().enumerate() {
            while cursor < inserted.len() && inserted[cursor].0 == position {
                let insert_turn = inserted[cursor].1;
                let inserted_entry = &inserted[cursor].2;
                view.push(inserted_entry.clone());
                seam = Some(view.len());
                counts.inserted += 1;
                touched.push((
                    inserted[cursor].0,
                    2,
                    Touch {
                        kind: TouchKind::Insert,
                        reference: entry_reference(inserted_entry, &edit_id),
                        turn: insert_turn,
                        tokens_before: 0,
                        tokens_after: inserted_entry.tokens,
                    },
                ));
                cursor += 1;
            }
            if dropped.contains(&position) {
                hidden.push(entry.clone());
                seam.get_or_insert(view.len());
                counts.dropped += 1;
                touched.push((
                    position,
                    0,
                    Touch {
                        kind: TouchKind::Drop,
                        reference: entry_reference(entry, &edit_id),
                        turn: before_turns.get(position).copied().unwrap_or(1),
                        tokens_before: entry.tokens,
                        tokens_after: 0,
                    },
                ));
                continue;
            }
            if let Some(entry) = replaced.get(&position) {
                seam.get_or_insert(view.len());
                counts.replaced += 1;
                touched.push((
                    position,
                    1,
                    Touch {
                        kind: TouchKind::Replace,
                        reference: entry_reference(&snapshot[position], &edit_id),
                        turn: before_turns.get(position).copied().unwrap_or(1),
                        tokens_before: snapshot[position].tokens,
                        tokens_after: entry.tokens,
                    },
                ));
                view.push(entry.clone());
                continue;
            }
            view.push(entry.clone());
        }
        while cursor < inserted.len() {
            let insert_turn = inserted[cursor].1;
            let inserted_entry = &inserted[cursor].2;
            view.push(inserted_entry.clone());
            seam = Some(view.len());
            counts.inserted += 1;
            touched.push((
                inserted[cursor].0,
                2,
                Touch {
                    kind: TouchKind::Insert,
                    reference: entry_reference(inserted_entry, &edit_id),
                    turn: insert_turn,
                    tokens_before: 0,
                    tokens_after: inserted_entry.tokens,
                },
            ));
            cursor += 1;
        }
        let seam = seam.unwrap_or(view.len());
        for text in notes {
            let turn = view.last().map_or(1, |entry| entry.turn);
            let note = HistoryEntry {
                id: None,
                source: None,
                role: ContextRole::Notes,
                tokens: text_tokens(&text),
                text,
                message: None,
                turn,
                seq: self.next_seq,
                inserted: self.current_edit.as_ref().and_then(|(_, id)| {
                    id.as_ref().map(|edit| InsertedRef {
                        edit: edit.clone(),
                        slot: 0,
                    })
                }),
            };
            self.next_seq += 1;
            counts.inserted += 1;
            touched.push((
                view.len(),
                3,
                Touch {
                    kind: TouchKind::Insert,
                    reference: entry_reference(&note, &edit_id),
                    turn: u32::try_from(turn).unwrap_or(u32::MAX),
                    tokens_before: 0,
                    tokens_after: note.tokens,
                },
            ));
            view.push(note);
        }
        check_tool_calls(snapshot, &view, &dropped)?;
        let touched_sources: HashSet<usize> = dropped
            .iter()
            .chain(replaced.keys())
            .filter_map(|position| snapshot[*position].source)
            .collect();
        let archive_touched = self
            .archive_source
            .is_some_and(|source| touched_sources.contains(&source));
        if archive_touched {
            // The archive's own row left the view, so the prefix it expanded is
            // gone with it and no provider observation describes what remains.
            anchor_lost = true;
        }
        // The edit can strand a result by removing the only call that answered
        // it. That row cannot be sent, so it leaves the view here rather than at
        // the end of the walk, and this edit's own size says so.
        let stranded = take_unpaired_results(&mut view);
        for entry in &stranded {
            if let Some(source) = entry.source {
                self.trace.hidden_by.insert(source, HiddenBy::Unpaired);
            }
        }
        hidden.extend(stranded);
        let after = view_size(&view);
        touched.sort_by_key(|(position, tie, _)| (*position, *tie));
        for position in &dropped {
            if let Some(source) = snapshot[*position].source {
                self.trace
                    .hidden_by
                    .insert(source, HiddenBy::Edit(edit_source.unwrap_or(usize::MAX)));
            }
        }
        for position in replaced.keys() {
            if let Some(source) = snapshot[*position].source {
                self.trace
                    .replaced_by
                    .insert(source, edit_source.unwrap_or(usize::MAX));
            }
        }
        self.hidden.extend(hidden);
        self.entries = view;
        self.usage_drift = UsageDrift {
            tokens: if anchor_lost { 0 } else { drift.tokens },
            anchor_lost,
            boundary: self.usage_drift.boundary,
        };
        if archive_touched {
            self.archive = None;
            self.archive_source = None;
        }
        Ok(Applied {
            counts,
            seam: u32::try_from(seam).unwrap_or(u32::MAX),
            before,
            after,
            drift_delta: self.usage_drift.tokens - before_drift.tokens,
            anchor_lost: self.usage_drift.anchor_lost && !before_drift.anchor_lost,
            touched: touched.into_iter().map(|(_, _, touch)| touch).collect(),
        })
    }

    fn resolve_point(
        &self,
        snapshot: &[HistoryEntry],
        selector: &ContextSelector,
    ) -> Result<usize, String> {
        match selector {
            ContextSelector::EntryId(id) => {
                position_of(snapshot, id).ok_or_else(|| self.off_path(id))
            }
            ContextSelector::Position(position) => {
                normalize(*position, snapshot.len()).ok_or_else(|| {
                    format!(
                        "context_edit selector off the current path: position {position} is outside the live view of {} entries",
                        snapshot.len()
                    )
                })
            }
        }
    }

    fn resolve_target(
        &self,
        snapshot: &[HistoryEntry],
        target: &ContextTarget,
    ) -> Result<Vec<usize>, String> {
        match target {
            ContextTarget::Point(selector) => Ok(vec![self.resolve_point(snapshot, selector)?]),
            ContextTarget::Range(range) => self.resolve_range(snapshot, range),
        }
    }

    fn resolve_range(
        &self,
        snapshot: &[HistoryEntry],
        range: &ContextRange,
    ) -> Result<Vec<usize>, String> {
        let start = self.resolve_range_end(snapshot, &range.start, 0)?;
        let end = self.resolve_range_end(snapshot, &range.end, snapshot.len())?;
        if start > end {
            return Err(format!(
                "context_edit range end precedes its start: {start}..{end}"
            ));
        }
        Ok((start..end).collect())
    }

    fn resolve_range_end(
        &self,
        snapshot: &[HistoryEntry],
        end: &ContextRangeEnd,
        path_bound: usize,
    ) -> Result<usize, String> {
        match end {
            ContextRangeEnd::PathBound => Ok(path_bound),
            ContextRangeEnd::EntryId(id) => {
                position_of(snapshot, id).ok_or_else(|| self.off_path(id))
            }
            ContextRangeEnd::Position(position) => {
                normalize_bound(*position, snapshot.len()).ok_or_else(|| {
                    format!(
                        "context_edit selector off the current path: position {position} is outside the live view of {} entries",
                        snapshot.len()
                    )
                })
            }
        }
    }

    fn resolve_anchor(
        &self,
        snapshot: &[HistoryEntry],
        anchor: &ContextAnchor,
    ) -> Result<Option<usize>, String> {
        match anchor {
            ContextAnchor::Start => Ok(None),
            ContextAnchor::Position(position) => {
                if snapshot.is_empty() {
                    return Ok(None);
                }
                let index = normalize(*position, snapshot.len()).ok_or_else(|| {
                    format!(
                        "context_edit insert 'after' off the current path: position {position} is outside the live view of {} entries",
                        snapshot.len()
                    )
                })?;
                Ok(Some(index))
            }
            ContextAnchor::EntryId(id) => position_of(snapshot, id)
                .map(Some)
                .ok_or_else(|| self.off_path(id)),
        }
    }

    fn off_path(&self, id: &str) -> String {
        if self.path_ids.contains(id) {
            return format!("context_edit selector off the current path: {id} is no longer live");
        }
        if self.session_ids.contains(id) {
            return format!(
                "context_edit selector off the current path: {id} is on another branch"
            );
        }
        format!("context_edit selector off the current path: {id} is not in this session")
    }
}

/// The live view size: entry count and the tokens the request would carry.
fn view_size(entries: &[HistoryEntry]) -> Size {
    Size {
        entries: u32::try_from(entries.len()).unwrap_or(u32::MAX),
        estimate: sent_estimate_of(entries),
    }
}

/// The tokens a view of these entries would send, after the tool-pair repair.
fn sent_estimate_of(entries: &[HistoryEntry]) -> u64 {
    sent_messages(entries).iter().map(estimate_tokens).sum()
}

/// View-relative turn numbers: start at 1 and advance on each user-role entry.
pub(crate) fn turn_numbers(entries: &[HistoryEntry]) -> Vec<u32> {
    let mut turn = 0u32;
    entries
        .iter()
        .map(|entry| {
            if entry.role == ContextRole::User {
                turn = turn.saturating_add(1);
            }
            turn.max(1)
        })
        .collect()
}

/// What a touch names: a record id, or the edit and slot that inserted it.
fn entry_reference(entry: &HistoryEntry, edit_id: &str) -> EntryRef {
    if let Some(id) = &entry.id {
        return EntryRef::Record(id.clone());
    }
    match &entry.inserted {
        Some(inserted) => EntryRef::Inserted {
            edit: inserted.edit.clone(),
            slot: inserted.slot,
        },
        None => EntryRef::Inserted {
            edit: edit_id.to_string(),
            slot: 0,
        },
    }
}

/// The newest view position whose message carries provider-reported usage.
fn last_usage_anchor(snapshot: &[HistoryEntry]) -> Option<usize> {
    snapshot.iter().rposition(|entry| {
        entry
            .message
            .as_ref()
            .is_some_and(crate::session_engine::compaction::has_usage)
    })
}

fn token_delta(entry: &HistoryEntry) -> i64 {
    i64::from(u32::try_from(entry.tokens).unwrap_or(u32::MAX))
}

/// Name an entry in a rejection: its id, or its view position for an inserted row.
fn describe(entry: &HistoryEntry, position: usize) -> String {
    entry
        .id
        .clone()
        .unwrap_or_else(|| format!("position {position}"))
}

fn position_of(snapshot: &[HistoryEntry], id: &str) -> Option<usize> {
    snapshot
        .iter()
        .position(|entry| entry.id.as_deref() == Some(id))
}

fn assistant_has_tool_calls(message: Option<&AgentMessage>) -> bool {
    let Some(AgentMessage::Assistant(assistant)) = message else {
        return false;
    };
    assistant
        .content
        .iter()
        .any(|block| matches!(block, AssistantContentBlock::ToolCall(_)))
}

fn check_tool_calls(
    snapshot: &[HistoryEntry],
    view: &[HistoryEntry],
    dropped: &HashSet<usize>,
) -> Result<(), String> {
    let surviving_calls: HashSet<&str> = view
        .iter()
        .filter_map(|entry| entry.message.as_ref())
        .filter_map(|message| match message {
            AgentMessage::Assistant(assistant) => Some(assistant),
            _ => None,
        })
        .flat_map(|assistant| assistant.content.iter())
        .filter_map(|block| match block {
            AssistantContentBlock::ToolCall(call) => Some(call.id.as_str()),
            _ => None,
        })
        .collect();
    for position in dropped {
        let entry = &snapshot[*position];
        let Some(AgentMessage::ToolResult(result)) = &entry.message else {
            continue;
        };
        if surviving_calls.contains(result.tool_call_id.as_str()) {
            return Err(format!(
                "context_edit drops tool result {} whose call {} remains in the path",
                entry.id.as_deref().unwrap_or("<inserted>"),
                result.tool_call_id
            ));
        }
    }
    Ok(())
}

fn inserted_entry(
    role: ContextRole,
    text: &str,
    neighbour: Option<&HistoryEntry>,
    fallback_turn: usize,
    timestamp: u64,
    inserted: InsertedRef,
) -> HistoryEntry {
    let turn = neighbour.map_or(fallback_turn, |entry| entry.turn);
    let seq = neighbour.map_or(usize::MAX, |entry| entry.seq);
    let inserted = Some(inserted);
    if role == ContextRole::Notes {
        return HistoryEntry {
            id: None,
            source: None,
            role,
            tokens: text_tokens(text),
            text: text.to_string(),
            message: None,
            turn,
            seq,
            inserted,
        };
    }
    let message = AgentMessage::User(UserMessage {
        content: UserContent::Text(text.to_string()),
        timestamp,
        rest: pa_types::JsonMap::new(),
    });
    HistoryEntry {
        id: None,
        source: None,
        role,
        tokens: estimate_tokens(&message),
        text: text.to_string(),
        message: Some(message),
        turn,
        seq,
        inserted,
    }
}

fn normalize(position: i64, len: usize) -> Option<usize> {
    let len = i64::try_from(len).ok()?;
    let index = if position < 0 {
        len + position
    } else {
        position
    };
    (0..len).contains(&index).then_some(index as usize)
}

/// A half-open range's end bound may be `len` itself (Python's `a[0:len]`).
fn normalize_bound(position: i64, len: usize) -> Option<usize> {
    let len_i64 = i64::try_from(len).ok()?;
    let index = if position < 0 {
        len_i64 + position
    } else {
        position
    };
    (0..=len_i64).contains(&index).then_some(index as usize)
}

fn unpaired(block: &AssistantContentBlock, results: &HashSet<&str>) -> bool {
    matches!(block, AssistantContentBlock::ToolCall(call) if !results.contains(call.id.as_str()))
}

/// The ids of the tool calls a view carries.
fn call_ids(entries: &[HistoryEntry]) -> HashSet<String> {
    entries
        .iter()
        .filter_map(|entry| match entry.message.as_ref() {
            Some(AgentMessage::Assistant(assistant)) => Some(assistant),
            _ => None,
        })
        .flat_map(|assistant| assistant.content.iter())
        .filter_map(|block| match block {
            AssistantContentBlock::ToolCall(call) => Some(call.id.clone()),
            _ => None,
        })
        .collect()
}

/// Take the results whose calls are gone out of a view, in view order.
fn take_unpaired_results(entries: &mut Vec<HistoryEntry>) -> Vec<HistoryEntry> {
    let calls = call_ids(entries);
    let mut unpaired = Vec::new();
    entries.retain(|entry| {
        let Some(AgentMessage::ToolResult(result)) = entry.message.as_ref() else {
            return true;
        };
        if calls.contains(result.tool_call_id.as_str()) {
            return true;
        }
        unpaired.push(entry.clone());
        false
    });
    unpaired
}

/// The result ids a view carries.
pub(super) fn result_ids(entries: &[HistoryEntry]) -> HashSet<&str> {
    entries
        .iter()
        .filter_map(|entry| match entry.message.as_ref() {
            Some(AgentMessage::ToolResult(result)) => Some(result.tool_call_id.as_str()),
            _ => None,
        })
        .collect()
}

/// The tool calls a view carries with no result beside them.
fn unpaired_calls_of(entries: &[HistoryEntry]) -> usize {
    let results = result_ids(entries);
    entries
        .iter()
        .filter_map(|entry| match entry.message.as_ref() {
            Some(AgentMessage::Assistant(assistant)) => Some(assistant),
            _ => None,
        })
        .flat_map(|assistant| assistant.content.iter())
        .filter(|block| unpaired(block, &results))
        .count()
}

/// The messages a view of these entries sends: notes stay behind, and a call
/// whose result is gone leaves its row rather than going out alone.
fn sent_messages(entries: &[HistoryEntry]) -> Vec<AgentMessage> {
    let results = result_ids(entries);
    entries
        .iter()
        .filter_map(|entry| entry.message.as_ref())
        .filter_map(|message| match message {
            AgentMessage::Assistant(assistant) if strands_row(assistant, &results) => None,
            AgentMessage::Assistant(assistant)
                if assistant
                    .content
                    .iter()
                    .any(|block| unpaired(block, &results)) =>
            {
                let mut kept = assistant.clone();
                kept.content.retain(|block| !unpaired(block, &results));
                Some(AgentMessage::Assistant(kept))
            }
            _ => Some(message.clone()),
        })
        .collect()
}

/// Whether the repair leaves an assistant row out of the request: every block
/// it carries is a call with no result. A row with no blocks is kept, so that
/// an imported empty row counts the same in the request and in `sent_count`.
pub(super) fn strands_row(assistant: &AssistantMessage, results: &HashSet<&str>) -> bool {
    !assistant.content.is_empty()
        && assistant
            .content
            .iter()
            .all(|block| unpaired(block, results))
}

fn has_tool_call(entry: &HistoryEntry, id: &str) -> bool {
    matches!(
        entry.message.as_ref(),
        Some(AgentMessage::Assistant(assistant))
            if assistant.content.iter().any(|block| {
                matches!(block, AssistantContentBlock::ToolCall(call) if call.id == id)
            })
    )
}

fn window_entry_id(entry: &HistoryEntry) -> Option<String> {
    entry.id.clone().or_else(|| {
        entry
            .inserted
            .as_ref()
            .map(|inserted| inserted.edit.clone())
    })
}

/// The number of messages `sent_messages` returns, counted without cloning.
fn sent_count(entries: &[HistoryEntry]) -> usize {
    let results = result_ids(entries);
    entries
        .iter()
        .filter(|entry| match entry.message.as_ref() {
            None => false,
            Some(AgentMessage::Assistant(assistant)) => !strands_row(assistant, &results),
            Some(_) => true,
        })
        .count()
}

pub(super) fn text_tokens(text: &str) -> u64 {
    (text.chars().count() as u64).div_ceil(4)
}

pub(super) fn role_of(message: &AgentMessage) -> ContextRole {
    match message {
        AgentMessage::User(_)
        | AgentMessage::BashExecution(_)
        | AgentMessage::Custom(_)
        | AgentMessage::BranchSummary(_)
        | AgentMessage::CompactionSummary(_) => ContextRole::User,
        AgentMessage::Assistant(_) => ContextRole::Assistant,
        AgentMessage::ToolResult(_) => ContextRole::Tool,
    }
}

pub(super) fn message_text(message: &AgentMessage) -> String {
    match message {
        AgentMessage::User(user) => user.content.text(),
        AgentMessage::Custom(custom) => custom.content.text(),
        AgentMessage::ToolResult(result) => content_text(&result.content),
        AgentMessage::BashExecution(bash) => format!("$ {}", bash.command),
        AgentMessage::BranchSummary(summary) => summary.summary.clone(),
        AgentMessage::CompactionSummary(summary) => summary.summary.clone(),
        AgentMessage::Assistant(assistant) => {
            let mut parts = Vec::new();
            for block in &assistant.content {
                match block {
                    AssistantContentBlock::Text(text) => parts.push(text.text.clone()),
                    AssistantContentBlock::Thinking(thinking) => {
                        parts.push(thinking.thinking.clone());
                    }
                    AssistantContentBlock::ToolCall(call) => {
                        parts.push(format!("[tool call: {}]", call.name));
                    }
                }
            }
            parts.join("\n")
        }
    }
}

fn content_text(content: &[pa_types::ai::UserContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            pa_types::ai::UserContentBlock::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn replaced_message(
    role: ContextRole,
    text: &str,
    original: Option<&AgentMessage>,
) -> Option<AgentMessage> {
    match (role, original) {
        (ContextRole::Tool, Some(AgentMessage::ToolResult(result))) => {
            Some(AgentMessage::ToolResult(ToolResultMessage {
                content: vec![text_block(text)],
                ..result.clone()
            }))
        }
        (ContextRole::Assistant, Some(AgentMessage::Assistant(assistant))) => {
            let mut assistant: AssistantMessage = assistant.clone();
            assistant.content = vec![AssistantContentBlock::Text(TextContent {
                text: text.to_string(),
                text_signature: None,
                rest: pa_types::JsonMap::new(),
            })];
            Some(AgentMessage::Assistant(assistant))
        }
        (ContextRole::Notes, _) => None,
        _ => Some(AgentMessage::User(UserMessage {
            content: UserContent::Text(text.to_string()),
            timestamp: original.map_or(0, |message| match message {
                AgentMessage::User(user) => user.timestamp,
                AgentMessage::Assistant(assistant) => assistant.timestamp,
                AgentMessage::ToolResult(result) => result.timestamp,
                AgentMessage::BashExecution(bash) => bash.timestamp,
                AgentMessage::Custom(custom) => custom.timestamp,
                AgentMessage::BranchSummary(summary) => summary.timestamp,
                AgentMessage::CompactionSummary(summary) => summary.timestamp,
            }),
            rest: pa_types::JsonMap::new(),
        })),
    }
}

fn text_block(text: &str) -> pa_types::ai::UserContentBlock {
    pa_types::ai::UserContentBlock::Text(TextContent {
        text: text.to_string(),
        text_signature: None,
        rest: pa_types::JsonMap::new(),
    })
}

pub(super) fn message_from_entry(entry: &FileEntry) -> Option<AgentMessage> {
    match entry {
        FileEntry::Message { message, .. } => Some(message.clone()),
        FileEntry::CustomMessage { payload, .. } => {
            Some(AgentMessage::Custom(create_custom_message(payload, entry)))
        }
        FileEntry::BranchSummary { payload, .. } if !payload.summary.is_empty() => {
            Some(AgentMessage::BranchSummary(BranchSummaryMessage {
                rest: pa_types::JsonMap::new(),
                summary: payload.summary.clone(),
                from_id: payload.from_id.clone(),
                timestamp: timestamp_to_millis(entry.timestamp()),
            }))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{build_session_context, parse_session_entries};
    use pa_types::session::{ContextRole, ContextSelector, ContextTarget};

    fn header() -> String {
        r#"{"type":"session","id":"s","timestamp":"2024-01-01T00:00:00.000Z","cwd":"/w","version":3}"#.to_string()
    }

    fn user_row(id: &str, parent: &str, text: &str) -> String {
        serde_json::json!({
            "type": "message",
            "id": id,
            "parentId": if parent.is_empty() { serde_json::Value::Null } else { serde_json::json!(parent) },
            "timestamp": "2024-01-01T00:00:01.000Z",
            "message": {"role": "user", "content": text, "timestamp": 0}
        })
        .to_string()
    }

    fn assistant_row(id: &str, parent: &str, content: &serde_json::Value) -> String {
        serde_json::json!({
            "type": "message",
            "id": id,
            "parentId": parent,
            "timestamp": "2024-01-01T00:00:02.000Z",
            "message": {
                "role": "assistant",
                "content": content,
                "api": "test",
                "provider": "faux",
                "model": "faux-1",
                "usage": {"input": 10, "output": 1, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 11,
                    "cost": {"input": 10, "output": 1, "cacheRead": 0, "cacheWrite": 0, "total": 11}},
                "stopReason": "stop",
                "timestamp": 0
            }
        })
        .to_string()
    }

    fn text_block(text: &str) -> serde_json::Value {
        serde_json::json!({"type": "text", "text": text})
    }

    fn edit_row(id: &str, parent: &str, changes: &serde_json::Value) -> String {
        serde_json::json!({
            "type": "context_edit",
            "id": id,
            "parentId": parent,
            "timestamp": "2024-01-01T00:00:03.000Z",
            "by": "agent",
            "changes": changes,
        })
        .to_string()
    }

    fn chain(len: usize) -> (Vec<FileEntry>, Vec<String>) {
        let mut lines = vec![header()];
        let mut ids = Vec::new();
        for index in 0..len {
            let id = format!("u{index}");
            let parent = if index == 0 {
                String::new()
            } else {
                format!("u{}", index - 1)
            };
            lines.push(user_row(&id, &parent, &format!("m{index}")));
            ids.push(id);
        }
        (parse_session_entries(&lines.join("\n")), ids)
    }

    fn edit(changes: Vec<ContextChange>) -> ContextEditEntry {
        ContextEditEntry {
            by: "agent".to_string(),
            changes,
            patch: None,
            note: None,
            effect: None,
        }
    }

    fn point(position: i64) -> ContextTarget {
        ContextTarget::Point(ContextSelector::Position(position))
    }

    fn range(start: i64, end: i64) -> ContextTarget {
        ContextTarget::Range(ContextRange {
            start: ContextRangeEnd::Position(start),
            end: ContextRangeEnd::Position(end),
        })
    }

    fn texts(messages: &[AgentMessage]) -> Vec<String> {
        messages.iter().map(message_text).collect()
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn get_last_region_and_id_address_the_same_view() {
        let (entries, ids) = chain(50);
        let walk = walk_history(&entries, None);
        assert_eq!(walk.entries.len(), 50);

        let last = walk.resolve(&point(-1)).unwrap();
        assert_eq!(last, vec![49]);
        assert_eq!(walk.entries[last[0]].text, "m49");

        let region = walk.resolve(&range(12, 41)).unwrap();
        assert_eq!(region.first().copied(), Some(12));
        assert_eq!(region.last().copied(), Some(40));
        assert_eq!(region.len(), 29);

        let by_id = walk.entry_by_id(&ids[7]).unwrap();
        assert_eq!(by_id.text, "m7");
        assert_eq!(by_id.id.as_deref(), Some("u7"));
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn drop_removes_the_region_from_the_request_and_keeps_the_record() {
        let (entries, ids) = chain(20);
        let mut walk = walk_history(&entries, None);
        let counts = walk
            .apply(&edit(vec![ContextChange::Drop { at: range(5, 8) }]), 0)
            .unwrap()
            .counts;
        assert_eq!(counts.dropped, 3);
        assert_eq!(walk.entries.len(), 17);
        assert_eq!(walk.hidden.len(), 3);
        assert!(walk.entry_by_id(&ids[5]).is_some());
        assert_eq!(walk.entry_by_id(&ids[5]).unwrap().text, "m5");
        assert!(!texts(&walk.messages()).contains(&"m5".to_string()));
        assert!(texts(&walk.messages()).contains(&"m4".to_string()));
        assert!(texts(&walk.messages()).contains(&"m8".to_string()));
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn inserted_notes_are_visible_but_never_sent() {
        let (entries, _) = chain(3);
        let mut walk = walk_history(&entries, None);
        let before = texts(&walk.messages());
        let counts = walk
            .apply(
                &edit(vec![ContextChange::Insert {
                    text: "STATE: reading native.rs:417".to_string(),
                    role: ContextRole::Notes,
                    after: ContextAnchor::default(),
                }]),
                0,
            )
            .unwrap()
            .counts;
        assert_eq!(counts.inserted, 1);
        assert_eq!(walk.entries.len(), 4);
        assert_eq!(walk.entries[3].role, ContextRole::Notes);
        assert_eq!(walk.entries[3].text, "STATE: reading native.rs:417");
        assert_eq!(texts(&walk.messages()), before);
    }

    fn patch_row(id: &str, parent: &str, patch: &serde_json::Value) -> String {
        serde_json::json!({
            "type": "context_edit",
            "id": id,
            "parentId": parent,
            "timestamp": "2024-01-01T00:00:03.000Z",
            "by": "agent",
            "patch": patch,
        })
        .to_string()
    }

    /// A commit names rows that already exist: the replacement is an ordinary
    /// message row beside the branch, and the commit only wires it in.
    #[pa_test_scratch::pa_test]
    #[test]
    fn a_commit_hides_named_rows_and_places_a_recorded_row_after_an_anchor() {
        let lines = [
            header(),
            user_row("u0", "", "m0"),
            user_row("u1", "u0", "m1"),
            user_row("u2", "u1", "m2"),
            user_row("u3", "u2", "m3"),
            user_row("c8", "u0", "collapsed: m1 and m2 because"),
            patch_row(
                "e1",
                "u3",
                &serde_json::json!({
                    "hide": ["u1", "u2"],
                    "place": [{"id": "c8", "after": "u0"}],
                }),
            ),
        ];
        let entries = parse_session_entries(&lines.join(
            "
",
        ));
        let walk = walk_history(&entries, Some("e1"));
        assert_eq!(
            texts(&walk.messages()),
            vec!["m0", "collapsed: m1 and m2 because", "m3"]
        );
        assert_eq!(
            walk.entries
                .iter()
                .map(|entry| entry.id.clone())
                .collect::<Vec<_>>(),
            vec![
                Some("u0".to_string()),
                Some("c8".to_string()),
                Some("u3".to_string())
            ],
            "the imported row keeps its record identity"
        );
        assert_eq!(
            walk.entries[1].source.map(|index| entries[index].id()),
            Some(Some("c8")),
            "the view points at the row, not at a copy of its text"
        );
        assert_eq!(walk.hidden.len(), 2, "the record keeps what left the view");
        assert_eq!(walk.skipped_edits, 0);
    }

    /// Composition is all-or-nothing per commit. A patch that names a row it
    /// cannot resolve is left out whole, so the view shows more than the model
    /// asked for, never less.
    #[pa_test_scratch::pa_test]
    #[test]
    fn a_patch_that_cannot_resolve_is_skipped_whole() {
        for patch in [
            serde_json::json!({"hide": ["u1"], "place": [{"id": "absent", "after": "u0"}]}),
            serde_json::json!({"hide": ["u1"], "place": [{"id": "u2", "after": "u0"}]}),
            serde_json::json!({"hide": ["absent"], "place": []}),
            serde_json::json!({"hide": ["u1"], "place": [{"id": "u2", "after": "absent"}]}),
            serde_json::json!({"hide": ["u1"], "place": [{"id": "e1", "after": "u0"}]}),
        ] {
            let lines = [
                header(),
                user_row("u0", "", "m0"),
                user_row("u1", "u0", "m1"),
                user_row("u2", "u1", "m2"),
                user_row("u3", "u2", "m3"),
                patch_row("e1", "u3", &patch),
            ];
            let entries = parse_session_entries(&lines.join(
                "
",
            ));
            let walk = walk_history(&entries, Some("e1"));
            assert_eq!(
                texts(&walk.messages()),
                vec!["m0", "m1", "m2", "m3"],
                "nothing was hidden either: {patch}"
            );
            assert_eq!(walk.skipped_edits, 1, "{patch}");
            assert_eq!(walk.hidden.len(), 0, "{patch}");
        }
    }

    /// A change list a build wrote before it composed views counts view
    /// positions. Once a commit has moved the view, those positions address
    /// other rows, so the walk refuses the row instead of dropping the wrong
    /// ones.
    #[pa_test_scratch::pa_test]
    #[test]
    fn a_position_anchored_change_after_a_commit_is_refused_not_misapplied() {
        let positional = |id: &str, parent: &str| {
            serde_json::json!({
                "type": "context_edit",
                "id": id,
                "parentId": parent,
                "timestamp": "2024-01-01T00:00:03.000Z",
                "by": "agent",
                "changes": [{"op": "drop", "at": [0, 1]}],
                "effect": {
                    "kind": "drop",
                    "turns": [1, 1],
                    "widened": false,
                    "tokensBefore": 1,
                    "tokensAfter": 0,
                    "anchorKind": "position",
                },
            })
            .to_string()
        };
        let lines = [
            header(),
            user_row("u0", "", "m0"),
            user_row("u1", "u0", "m1"),
            user_row("u2", "u1", "m2"),
            user_row("s0", "u0", "condensed"),
            patch_row(
                "e1",
                "u2",
                &serde_json::json!({"hide": ["u1"], "place": [{"id": "s0", "after": "u0"}]}),
            ),
            positional("e2", "e1"),
        ];
        let entries = parse_session_entries(&lines.join(
            "
",
        ));
        let walk = walk_history(&entries, Some("e2"));
        assert_eq!(
            texts(&walk.messages()),
            vec!["m0", "condensed", "m2"],
            "the composed view stands and the positional row dropped nothing"
        );
        assert_eq!(walk.skipped_edits, 1);
        assert!(matches!(
            walk.trace().edit_results.get(&6),
            Some(WalkEditResult::Stale(reason)) if reason.contains("no longer expresses")
        ));

        let lines = [
            header(),
            user_row("u0", "", "m0"),
            user_row("u1", "u0", "m1"),
            positional("e1", "u1"),
        ];
        let entries = parse_session_entries(&lines.join(
            "
",
        ));
        let walk = walk_history(&entries, Some("e1"));
        assert_eq!(
            texts(&walk.messages()),
            vec!["m1"],
            "without a commit the same row still drops position 0"
        );
        assert_eq!(walk.skipped_edits, 0);
    }

    /// The rule lives in `apply_edit`, because that is the entry point the write
    /// path proves a planned row through. A composed walk refuses a positional
    /// change list there and leaves the view alone; the same row still applies
    /// where no commit has composed the record.
    #[pa_test_scratch::pa_test]
    #[test]
    fn apply_edit_refuses_a_positional_row_once_the_view_is_composed() {
        let positional: ContextEditEntry = serde_json::from_value(serde_json::json!({
            "by": "agent",
            "changes": [{"op": "drop", "at": [0, 1]}],
            "effect": {
                "kind": "drop",
                "turns": [1, 1],
                "widened": false,
                "tokensBefore": 1,
                "tokensAfter": 0,
                "anchorKind": "position",
            },
        }))
        .expect("a positional change list");

        let composed = [
            header(),
            user_row("u0", "", "m0"),
            user_row("u1", "u0", "m1"),
            user_row("u2", "u1", "m2"),
            user_row("s0", "u0", "condensed"),
            patch_row(
                "e1",
                "u2",
                &serde_json::json!({"hide": ["u1"], "place": [{"id": "s0", "after": "u0"}]}),
            ),
        ];
        let entries = parse_session_entries(&composed.join(
            "
",
        ));
        let mut walk = walk_history(&entries, Some("e1"));
        assert_eq!(texts(&walk.messages()), vec!["m0", "condensed", "m2"]);
        let before = walk.entries.len();
        let refused = walk
            .apply_edit(&positional, &entries, 0)
            .expect_err("the write path must refuse what replay refuses");
        assert!(refused.contains("no longer expresses"), "{refused}");
        assert_eq!(
            texts(&walk.messages()),
            vec!["m0", "condensed", "m2"],
            "a refused row moves nothing"
        );
        assert_eq!(walk.entries.len(), before);

        let plain = [
            header(),
            user_row("u0", "", "m0"),
            user_row("u1", "u0", "m1"),
        ];
        let entries = parse_session_entries(&plain.join(
            "
",
        ));
        let mut walk = walk_history(&entries, Some("u1"));
        let applied = walk
            .apply_edit(&positional, &entries, 0)
            .expect("without a commit the row still drops by position");
        assert_eq!(applied.touched.len(), 1);
        assert_eq!(texts(&walk.messages()), vec!["m1"]);
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn a_commit_appends_its_notes_to_the_view_and_never_to_the_request() {
        let lines = [
            header(),
            user_row("u0", "", "m0"),
            assistant_row("a0", "u0", &serde_json::json!([text_block("m1")])),
            patch_row(
                "e1",
                "a0",
                &serde_json::json!({"notes": ["STATE: reading native.rs:417"]}),
            ),
        ];
        let entries = parse_session_entries(&lines.join(
            "
",
        ));
        let walk = walk_history(&entries, Some("e1"));
        assert_eq!(texts(&walk.messages()), vec!["m0", "m1"]);
        assert_eq!(walk.entries.len(), 3);
        assert_eq!(walk.entries[2].role, ContextRole::Notes);
        assert_eq!(walk.entries[2].text, "STATE: reading native.rs:417");
    }

    /// A log keeps the rows an older writer made: a v4 change list replays
    /// exactly as it did, and a later commit composes on top of it.
    #[pa_test_scratch::pa_test]
    #[test]
    fn a_change_row_and_a_commit_row_compose_in_one_path() {
        let lines = [
            header(),
            user_row("u0", "", "m0"),
            user_row("u1", "u0", "m1"),
            user_row("u2", "u1", "m2"),
            user_row("u3", "u2", "m3"),
            edit_row(
                "e1",
                "u3",
                &serde_json::json!([{"op": "replace", "at": 0, "text": "older summary"}]),
            ),
            user_row("u4", "e1", "m4"),
            user_row("c9", "u0", "newer summary"),
            patch_row(
                "e2",
                "u4",
                &serde_json::json!({
                    "hide": ["u1", "u2", "u3"],
                    "place": [{"id": "c9", "after": "u0"}],
                    "notes": ["kept for the operator"],
                }),
            ),
        ];
        let entries = parse_session_entries(&lines.join(
            "
",
        ));
        let walk = walk_history(&entries, Some("e2"));
        assert_eq!(
            texts(&walk.messages()),
            vec!["older summary", "newer summary", "m4"],
            "the change list still replaces, and the commit composes over it"
        );
        assert_eq!(walk.entries[3].role, ContextRole::Notes);
    }

    /// The placement anchor is a view entry, so a commit reads the view it was
    /// planned against and a middle insertion lands in the middle.
    #[pa_test_scratch::pa_test]
    #[test]
    fn a_placement_in_the_middle_keeps_the_rows_on_both_sides() {
        let lines = [
            header(),
            user_row("u0", "", "m0"),
            user_row("u1", "u0", "m1"),
            user_row("u2", "u1", "m2"),
            user_row("u3", "u2", "m3"),
            user_row("c8", "u1", "summary of m2"),
            patch_row(
                "e1",
                "u3",
                &serde_json::json!({
                    "hide": ["u2"],
                    "place": [{"id": "c8", "after": "u1"}],
                }),
            ),
        ];
        let entries = parse_session_entries(&lines.join(
            "
",
        ));
        let walk = walk_history(&entries, Some("e1"));
        assert_eq!(
            texts(&walk.messages()),
            vec!["m0", "m1", "summary of m2", "m3"]
        );
        assert_eq!(
            walk.entries
                .iter()
                .map(|entry| entry.id.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("u0"), Some("u1"), Some("c8"), Some("u3")]
        );
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn two_changes_resolve_against_the_pre_edit_view() {
        let (entries, _) = chain(10);
        let mut walk = walk_history(&entries, None);
        walk.apply(
            &edit(vec![
                ContextChange::Drop { at: range(0, 3) },
                ContextChange::Replace {
                    at: ContextSelector::Position(3),
                    text: "review: 28 frames admitted, 44 affordable".to_string(),
                },
            ]),
            0,
        )
        .unwrap();
        assert_eq!(walk.entries.len(), 7);
        assert_eq!(
            walk.entries[0].text,
            "review: 28 frames admitted, 44 affordable"
        );
        assert_eq!(walk.entries[1].text, "m4");
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn dropped_tool_result_cannot_strand_its_call() {
        let content =
            serde_json::json!([{"type":"toolCall","id":"call-1","name":"bash","arguments":{}}]);
        let mut lines = vec![
            header(),
            user_row("u0", "", "run it"),
            assistant_row("a0", "u0", &content),
            serde_json::json!({
                "type": "message",
                "id": "t0",
                "parentId": "a0",
                "timestamp": "2024-01-01T00:00:04.000Z",
                "message": {"role": "toolResult", "toolCallId": "call-1", "toolName": "bash",
                    "content": [text_block("done")], "isError": false, "timestamp": 4}
            })
            .to_string(),
        ];
        lines.push(user_row("u1", "t0", "next"));
        let entries = parse_session_entries(&lines.join("\n"));
        let mut walk = walk_history(&entries, None);
        let before: Vec<String> = texts(&walk.messages());
        let error = walk
            .apply(
                &edit(vec![ContextChange::Drop {
                    at: ContextTarget::Point(ContextSelector::EntryId("t0".to_string())),
                }]),
                0,
            )
            .unwrap_err();
        assert!(error.contains("t0"), "{error}");
        assert!(error.contains("call-1"), "{error}");
        assert_eq!(texts(&walk.messages()), before);
        assert_eq!(walk.entries.len(), 4);
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn replacing_an_assistant_tool_call_is_rejected() {
        let content =
            serde_json::json!([{"type":"toolCall","id":"call-1","name":"bash","arguments":{}}]);
        let lines = [
            header(),
            user_row("u0", "", "run it"),
            assistant_row("a0", "u0", &content),
        ];
        let entries = parse_session_entries(&lines.join("\n"));
        let mut walk = walk_history(&entries, None);
        let error = walk
            .apply(
                &edit(vec![ContextChange::Replace {
                    at: ContextSelector::EntryId("a0".to_string()),
                    text: "rewritten".to_string(),
                }]),
                0,
            )
            .unwrap_err();
        assert!(error.contains("a0"), "{error}");
        assert!(error.contains("tool calls"), "{error}");
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn unknown_op_and_unused_keys_are_parse_errors() {
        let unknown = serde_json::json!({"op": "explode", "at": 1});
        assert!(ContextChange::parse(&unknown)
            .unwrap_err()
            .contains("unknown op"));
        let unused = serde_json::json!({"op": "drop", "at": 1, "text": "x"});
        assert!(ContextChange::parse(&unused)
            .unwrap_err()
            .contains("does not use key 'text'"));
        let insert_unused =
            serde_json::json!({"op": "insert", "text": "x", "role": "notes", "at": 1});
        assert!(ContextChange::parse(&insert_unused)
            .unwrap_err()
            .contains("does not use key 'at'"));
        let missing = serde_json::json!({"op": "replace", "at": 1});
        assert!(ContextChange::parse(&missing)
            .unwrap_err()
            .contains("needs 'text'"));
    }

    /// A row this build cannot decode is kept, not skipped: skipping it would
    /// cut the parent chain, and the walk from the leaf would lose every row
    /// before it as well as the row itself.
    #[pa_test_scratch::pa_test]
    #[test]
    fn a_malformed_row_mid_chain_keeps_the_rows_on_both_sides_of_it() {
        let malformed = r#"{"type":"message","id":"bad","parentId":"u0","timestamp":"2024-01-01T00:00:02.000Z","message":{"role":"assistant"}}"#;
        let lines = [
            header(),
            user_row("u0", "", "one"),
            malformed.to_string(),
            user_row("u1", "bad", "three"),
            assistant_row("a0", "u1", &serde_json::json!([text_block("four")])),
        ];
        let entries = parse_session_entries(&lines.join("\n"));
        assert_eq!(entries.len(), 5, "no row is dropped from the file");
        assert!(matches!(entries[2], FileEntry::Unknown { ref rest }
            if rest.get("id") == Some(&serde_json::json!("bad"))
                && rest.get("parentId") == Some(&serde_json::json!("u0"))));
        let walk = walk_history(&entries, Some("a0"));
        assert_eq!(
            walk.path.len(),
            4,
            "the walk reaches the root through the undecodable row"
        );
        assert_eq!(texts(&walk.messages()), vec!["one", "three", "four"]);
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn an_unknown_op_row_degrades_and_round_trips_verbatim() {
        let line = r#"{"type":"context_edit","id":"e1","parentId":null,"timestamp":"t","by":"agent","changes":[{"op":"explode","at":1}]}"#;
        let parsed: Vec<FileEntry> = parse_session_entries(line);
        assert!(matches!(parsed[0], FileEntry::Unknown { .. }));
        let round_trip = serde_json::to_string(&parsed[0]).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&round_trip).unwrap(),
            serde_json::from_str::<serde_json::Value>(line).unwrap()
        );
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn a_session_without_edits_sends_as_before() {
        let lines = [
            header(),
            user_row("u0", "", "one"),
            assistant_row("a0", "u0", &serde_json::json!([text_block("two")])),
            user_row("u1", "a0", "three"),
        ];
        let entries = parse_session_entries(&lines.join("\n"));
        let walk = walk_history(&entries, None);
        assert_eq!(texts(&walk.messages()), vec!["one", "two", "three"]);
        assert_eq!(
            serde_json::to_value(build_session_context(&entries, None).messages).unwrap(),
            serde_json::to_value(walk.messages()).unwrap()
        );
    }

    fn compaction_row(id: &str, parent: &str, first_kept: Option<&str>) -> String {
        serde_json::json!({
            "type": "compaction",
            "id": id,
            "parentId": parent,
            "timestamp": "2024-01-01T00:00:05.000Z",
            "summary": "the story so far",
            "firstKeptEntryId": first_kept,
            "tokensBefore": 1234
        })
        .to_string()
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn compaction_then_edit_substitutes_on_the_same_walk() {
        let lines = [
            header(),
            user_row("u0", "", "old"),
            user_row("u1", "u0", "kept"),
            compaction_row("c0", "u1", Some("u1")),
            edit_row(
                "e0",
                "c0",
                &serde_json::json!([{"op": "insert", "text": "STATE", "role": "notes"}]),
            ),
            user_row("u2", "e0", "after"),
        ];
        let entries = parse_session_entries(&lines.join("\n"));
        let walk = walk_history(&entries, None);
        let sent = texts(&walk.messages());
        assert_eq!(sent.len(), 3, "{sent:?}");
        assert!(sent[0].contains("the story so far"), "{sent:?}");
        assert_eq!(sent[1], "kept");
        assert_eq!(sent[2], "after");
        assert!(walk
            .entries
            .iter()
            .any(|entry| entry.role == ContextRole::Notes));
        assert!(!sent.contains(&"STATE".to_string()));
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn edit_then_compaction_composes_in_the_other_order() {
        let lines = [
            header(),
            user_row("u0", "", "old"),
            user_row("u1", "u0", "kept"),
            edit_row("e0", "u1", &serde_json::json!([{"op": "drop", "at": 0}])),
            compaction_row("c0", "e0", Some("u1")),
            user_row("u2", "c0", "after"),
        ];
        let entries = parse_session_entries(&lines.join("\n"));
        let walk = walk_history(&entries, None);
        let sent = texts(&walk.messages());
        assert_eq!(sent.len(), 3, "{sent:?}");
        assert!(sent[0].contains("the story so far"), "{sent:?}");
        assert_eq!(sent[1], "kept");
        assert_eq!(sent[2], "after");
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn auto_compaction_fires_only_above_the_threshold() {
        use crate::session_engine::compaction::{
            estimate_context_tokens, threshold_compaction_due, CompactionSettings,
        };
        let assistant = serde_json::json!([text_block("done")]);
        let mut lines = vec![header(), user_row("u0", "", "work")];
        lines.push(assistant_row("a0", "u0", &assistant));
        let entries = parse_session_entries(&lines.join("\n"));
        // 90k tokens of anchored usage under a 100k window and an 80% threshold.
        let mut entries = entries;
        if let Some(FileEntry::Message {
            message: AgentMessage::Assistant(assistant),
            ..
        }) = entries.iter_mut().find(|entry| entry.id() == Some("a0"))
        {
            assistant.usage.total_tokens = 90_000;
        }
        let full = walk_history(&entries, None).messages();
        let settings = CompactionSettings::default();
        assert!(threshold_compaction_due(&full, 100_000, 1_000, &settings));
        let mut edited = walk_history(&entries, None);
        edited
            .apply(&edit(vec![ContextChange::Drop { at: range(0, 2) }]), 0)
            .unwrap();
        let trimmed = edited.messages();
        assert!(!threshold_compaction_due(
            &trimmed, 100_000, 1_000, &settings
        ));
        assert!(estimate_context_tokens(&trimmed).tokens < estimate_context_tokens(&full).tokens);
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn selectors_off_the_path_name_the_rule_and_the_target() {
        let (entries, _) = chain(3);
        let mut walk = walk_history(&entries, None);
        let out_of_range = walk
            .apply(&edit(vec![ContextChange::Drop { at: point(9) }]), 0)
            .unwrap_err();
        assert!(
            out_of_range.contains("off the current path"),
            "{out_of_range}"
        );
        assert!(out_of_range.contains('9'), "{out_of_range}");
        let unknown_id = walk
            .apply(
                &edit(vec![ContextChange::Drop {
                    at: ContextTarget::Point(ContextSelector::EntryId("nope".to_string())),
                }]),
                0,
            )
            .unwrap_err();
        assert!(unknown_id.contains("nope"), "{unknown_id}");
        assert!(unknown_id.contains("not in this session"), "{unknown_id}");
    }

    fn assistant_row_with_usage(id: &str, parent: &str, input: u64) -> String {
        serde_json::json!({
            "type": "message",
            "id": id,
            "parentId": parent,
            "timestamp": "2024-01-01T00:00:02.000Z",
            "message": {
                "role": "assistant",
                "content": [text_block("ok")],
                "api": "test",
                "provider": "faux",
                "model": "faux-1",
                "usage": {"input": input, "output": 1, "cacheRead": 0, "cacheWrite": 0,
                    "totalTokens": input + 1,
                    "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.0}},
                "stopReason": "stop",
                "timestamp": 0
            }
        })
        .to_string()
    }

    fn archived_compaction_row(id: &str, parent: &str) -> String {
        compaction_row_with_archive(id, parent, "standard")
    }

    fn compaction_row_with_archive(id: &str, parent: &str, kind: &str) -> String {
        let representation = if kind == "responses" {
            serde_json::json!({
                "kind": "responses",
                "provider": "openai",
                "endpoint": "responses",
                "model": "m",
                "archive": "body"
            })
        } else {
            serde_json::json!({"kind": "standard"})
        };
        serde_json::json!({
            "type": "compaction",
            "id": id,
            "parentId": parent,
            "timestamp": "2024-01-01T00:00:05.000Z",
            "summary": "the story so far",
            "firstKeptEntryId": parent,
            "tokensBefore": 1234,
            "contextArchive": {
                "version": 1,
                "strategy": "standard",
                "compactor": "c",
                "creatorGeneration": "g",
                "preparedLeaf": parent,
                "coveredEntryIds": ["u0"],
                "representation": representation
            },
        })
        .to_string()
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn edit_then_a_portable_compaction_retires_the_usage_and_the_drift() {
        let big = "x".repeat(200_000);
        let lines = [
            header(),
            user_row("u0", "", &big),
            assistant_row_with_usage("a0", "u0", 90_000),
            edit_row("e0", "a0", &serde_json::json!([{"op": "drop", "at": 0}])),
            compaction_row("c0", "e0", Some("a0")),
        ];
        let entries = parse_session_entries(&lines.join("\n"));
        let walk = walk_history(&entries, None);
        assert!(
            walk.usage_drift.is_clean(),
            "the compaction replaced the prefix the drop corrected"
        );
        assert!(
            walk.usage_drift.boundary.is_some(),
            "a boundary was recorded"
        );
        let messages = walk.messages();
        let chars: u64 = messages.iter().map(estimate_tokens).sum();
        let figure = crate::session_engine::compaction::context_tokens_with_drift(
            &messages,
            walk.usage_drift,
        );
        assert_eq!(figure, chars, "the summary and its retained turn only");
        assert!(figure < 100, "{figure}");
        assert_eq!(
            crate::session_engine::turn_boundary::context_usage(
                &messages,
                walk.usage_drift,
                Some(200_000)
            )
            .unwrap()
            .tokens,
            Some(chars),
            "the status reader reports the figure index reports"
        );
        assert!(
            !crate::session_engine::compaction::threshold_compaction_due_with_drift(
                &messages,
                walk.usage_drift,
                200_000,
                0,
                &crate::session_engine::compaction::CompactionSettings {
                    threshold_percent: 50.0,
                    enabled: true,
                    reserve_tokens: 0,
                    keep_recent_tokens: 1_000,
                }
            ),
            "a retired 90_000-token anchor does not decide"
        );
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn a_native_compaction_retires_the_usage_behind_it() {
        let big = "x".repeat(200_000);
        let kept = "k".repeat(4_000);
        let lines = [
            header(),
            user_row("u0", "", &big),
            assistant_row_with_usage("a0", "u0", 90_000),
            user_row("u1", "a0", &kept),
            compaction_row_with_archive("c0", "u1", "responses"),
        ];
        let entries = parse_session_entries(&lines.join("\n"));
        let walk = walk_history(&entries, None);
        assert!(walk.usage_drift.boundary.is_some());
        let messages = walk.messages();
        assert_eq!(messages.len(), 2, "the native summary is not a message");
        let figure = crate::session_engine::compaction::context_tokens_with_drift(
            &messages,
            walk.usage_drift,
        );
        assert_eq!(figure, 1_001, "the retained 4_000-char row only");
        assert_eq!(
            crate::session_engine::turn_boundary::context_usage(
                &messages,
                walk.usage_drift,
                Some(200_000)
            )
            .unwrap()
            .tokens,
            Some(1_001),
            "a pre-compaction anchor does not measure the request"
        );
        assert!(
            !crate::session_engine::compaction::threshold_compaction_due_with_drift(
                &messages,
                walk.usage_drift,
                200_000,
                0,
                &crate::session_engine::compaction::CompactionSettings {
                    threshold_percent: 50.0,
                    enabled: true,
                    reserve_tokens: 0,
                    keep_recent_tokens: 1_000,
                }
            )
        );
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn an_edit_after_a_compaction_does_not_revive_the_retired_usage() {
        let lines = [
            header(),
            user_row("u0", "", "old"),
            user_row("u1", "u0", "kept"),
            assistant_row_with_usage("a0", "u1", 90_000),
            compaction_row("c0", "a0", Some("u1")),
            edit_row(
                "e0",
                "c0",
                &serde_json::json!([{"op": "replace", "at": "u1", "text": "y".repeat(100_000)}]),
            ),
        ];
        let entries = parse_session_entries(&lines.join("\n"));
        let walk = walk_history(&entries, None);
        let messages = walk.messages();
        let chars: u64 = messages.iter().map(estimate_tokens).sum();
        let figure = crate::session_engine::compaction::context_tokens_with_drift(
            &messages,
            walk.usage_drift,
        );
        assert_eq!(figure, chars, "the view, not the retired anchor");
        assert!(figure < 90_000, "{figure}");
        assert!(
            walk.usage_drift.boundary.is_some(),
            "the edit keeps the compaction boundary"
        );
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn replacing_the_compaction_row_retires_the_usage_it_carried() {
        let big = "x".repeat(40_000);
        let lines = [
            header(),
            user_row("u0", "", &big),
            assistant_row_with_usage("a0", "u0", 80_000),
            archived_compaction_row("c0", "a0"),
            edit_row(
                "e0",
                "c0",
                &serde_json::json!([{"op": "replace", "at": "c0", "text": "rewritten summary"}]),
            ),
        ];
        let entries = parse_session_entries(&lines.join("\n"));
        let walk = walk_history(&entries, None);
        assert!(
            walk.archive.is_none(),
            "replacing the archive row stops its expansion"
        );
        assert!(walk.usage_drift.anchor_lost);
        let messages = walk.messages();
        let chars: u64 = messages.iter().map(estimate_tokens).sum();
        assert_eq!(
            crate::session_engine::compaction::context_tokens_with_drift(
                &messages,
                walk.usage_drift
            ),
            chars,
            "the summary is replaced, so no observation describes the view"
        );
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn a_usage_reported_after_a_compaction_is_honoured_and_clears_the_correction() {
        let lines = [
            header(),
            user_row("u0", "", "old"),
            user_row("u1", "u0", "kept"),
            assistant_row_with_usage("a0", "u1", 90_000),
            compaction_row("c0", "a0", Some("u1")),
            edit_row(
                "e0",
                "c0",
                &serde_json::json!([{"op": "insert", "text": "y".repeat(40_000), "role": "user", "after": 1}]),
            ),
            assistant_row_with_usage("a1", "e0", 20_000),
        ];
        let mut entries = parse_session_entries(&lines.join("\n"));
        if let Some(FileEntry::Message {
            message: AgentMessage::Assistant(assistant),
            ..
        }) = entries.iter_mut().find(|entry| entry.id() == Some("a1"))
        {
            assistant.timestamp = 1_704_067_209_000;
        }
        let retired = walk_history(&entries, Some("e0"));
        assert!(retired.usage_drift.boundary.is_some());
        assert_eq!(
            retired.usage_drift.tokens, 10_000,
            "the insert above the retired anchor corrects nothing yet"
        );
        let retired_figure = crate::session_engine::compaction::context_tokens_with_drift(
            &retired.messages(),
            retired.usage_drift,
        );
        let chars: u64 = retired.messages().iter().map(estimate_tokens).sum();
        assert_eq!(retired_figure, chars, "the anchor is behind the boundary");

        let walk = walk_history(&entries, None);
        let messages = walk.messages();
        let fresh = crate::session_engine::compaction::context_tokens_with_drift(
            &messages,
            walk.usage_drift,
        );
        assert_eq!(
            walk.usage_drift.tokens, 0,
            "the fresh anchor needs no correction"
        );
        assert!(
            walk.usage_drift.boundary.is_some(),
            "the boundary outlives the correction"
        );
        assert_eq!(
            fresh, 20_001,
            "the observation after the boundary is used, with nothing trailing it"
        );
        assert_ne!(fresh, chars);
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn dropping_the_compaction_row_clears_its_archive() {
        let lines = [
            header(),
            user_row("u0", "", "old"),
            user_row("u1", "u0", "kept"),
            archived_compaction_row("c0", "u1"),
            user_row("u2", "c0", "after"),
            edit_row("e0", "u2", &serde_json::json!([{"op": "drop", "at": 0}])),
        ];
        let entries = parse_session_entries(&lines.join("\n"));
        let walk = walk_history(&entries, None);
        assert!(walk.archive.is_none(), "the archive's row left the view");
        assert_eq!(
            walk.entries
                .iter()
                .map(|entry| entry.text.as_str())
                .collect::<Vec<_>>(),
            vec!["kept", "after"],
            "the dropped summary is hidden"
        );
        assert!(walk
            .hidden
            .iter()
            .any(|entry| entry.source.is_some() && entry.role == ContextRole::User));
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn a_native_archive_is_an_addressable_view_entry() {
        let lines = [
            header(),
            user_row("u0", "", "old"),
            user_row("u1", "u0", "kept"),
            compaction_row_with_archive("c0", "u1", "responses"),
            user_row("u2", "c0", "after"),
            edit_row("e1", "u2", &serde_json::json!([{"op": "drop", "at": "c0"}])),
        ];
        let entries = parse_session_entries(&lines.join("\n"));
        let walk = walk_history(&entries, None);
        assert!(
            walk.archive.is_none(),
            "dropping the archive's view entry stops its expansion"
        );
        assert_eq!(
            walk.entries
                .iter()
                .map(|entry| entry.text.as_str())
                .collect::<Vec<_>>(),
            vec!["kept", "after"]
        );
        assert_eq!(walk.messages().len(), 2, "a view-only entry is never sent");
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn a_native_summary_owns_the_first_turn_by_itself() {
        let row = serde_json::json!({
            "type": "compaction",
            "id": "c0",
            "parentId": "a1",
            "timestamp": "2024-01-01T00:00:05.000Z",
            "summary": "the story so far",
            "firstKeptEntryId": "u1",
            "tokensBefore": 1234,
            "contextArchive": {
                "version": 1,
                "strategy": "standard",
                "compactor": "c",
                "creatorGeneration": "g",
                "preparedLeaf": "a0",
                "coveredEntryIds": ["u0", "a0"],
                "representation": {
                    "kind": "responses",
                    "provider": "openai",
                    "endpoint": "responses",
                    "model": "m",
                    "archive": "body"
                }
            },
        })
        .to_string();
        let lines = [
            header(),
            user_row("u0", "", "old"),
            assistant_row(
                "a0",
                "u0",
                &serde_json::json!([{"type":"text","text":"ok"}]),
            ),
            user_row("u1", "a0", "kept"),
            assistant_row(
                "a1",
                "u1",
                &serde_json::json!([{"type":"text","text":"ok"}]),
            ),
            row,
            user_row("u2", "c0", "after"),
        ];
        let entries = parse_session_entries(&lines.join("\n"));
        let walk = walk_history(&entries, None);
        assert_eq!(
            walk.entries
                .iter()
                .map(|entry| entry.text.as_str())
                .collect::<Vec<_>>(),
            vec!["the story so far", "kept", "ok", "after"]
        );
        assert_eq!(
            super::turn_numbers(&walk.entries),
            vec![1, 2, 2, 3],
            "the summary is turn 1 alone, exactly as a portable summary is"
        );
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn an_untouched_archive_survives_the_walk() {
        let lines = [
            header(),
            user_row("u0", "", "old"),
            user_row("u1", "u0", "kept"),
            archived_compaction_row("c0", "u1"),
            user_row("u2", "c0", "after"),
        ];
        let entries = parse_session_entries(&lines.join("\n"));
        let walk = walk_history(&entries, None);
        assert!(walk.archive.is_some());
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn dropping_a_row_before_the_usage_anchor_moves_the_estimate() {
        let big = "x".repeat(40_000);
        let lines = [
            header(),
            user_row("u0", "", &big),
            user_row("u1", "u0", "kept"),
            assistant_row_with_usage("a0", "u1", 20_000),
            user_row("u2", "a0", "after"),
        ];
        let entries = parse_session_entries(&lines.join("\n"));
        let mut walk = walk_history(&entries, None);
        let before = crate::session_engine::compaction::context_tokens_with_drift(
            &walk.messages(),
            walk.usage_drift,
        );
        walk.apply(&edit(vec![ContextChange::Drop { at: point(0) }]), 0)
            .unwrap();
        assert_eq!(walk.usage_drift.tokens, -10_000, "40_000 chars / 4");
        let after = crate::session_engine::compaction::context_tokens_with_drift(
            &walk.messages(),
            walk.usage_drift,
        );
        assert_eq!(after, before - 10_000, "{before} -> {after}");
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn an_edit_that_removes_the_usage_anchor_falls_back_to_the_char_count() {
        let big = "x".repeat(40_000);
        let lines = [
            header(),
            user_row("u0", "", &big),
            user_row("u1", "u0", "kept"),
            assistant_row_with_usage("a0", "u1", 1_000),
            user_row("u2", "a0", "after"),
        ];
        let entries = parse_session_entries(&lines.join("\n"));
        let mut walk = walk_history(&entries, None);
        walk.apply(&edit(vec![ContextChange::Drop { at: point(2) }]), 0)
            .unwrap();
        assert!(walk.usage_drift.anchor_lost);
        let estimate = crate::session_engine::compaction::context_tokens_with_drift(
            &walk.messages(),
            walk.usage_drift,
        );
        let chars: u64 = walk.messages().iter().map(estimate_tokens).sum();
        assert_eq!(estimate, chars, "no anchor: the whole view is estimated");
        assert!(estimate > 10_000, "{estimate}");
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn deleting_below_the_threshold_stops_compaction_from_firing() {
        let big = "x".repeat(400_000);
        let lines = [
            header(),
            user_row("u0", "", &big),
            user_row("u1", "u0", "kept"),
            assistant_row_with_usage("a0", "u1", 90_000),
            edit_row("e0", "a0", &serde_json::json!([{"op": "drop", "at": 0}])),
        ];
        let entries = parse_session_entries(&lines.join("\n"));
        let walk = walk_history(&entries, None);
        let settings = crate::session_engine::compaction::CompactionSettings {
            threshold_percent: 90.0,
            enabled: true,
            reserve_tokens: 0,
            keep_recent_tokens: 1_000,
        };
        let messages = walk.messages();
        assert!(
            crate::session_engine::compaction::threshold_compaction_due(
                &messages, 100_000, 0, &settings
            ),
            "the uncorrected anchor still reports the dropped row"
        );
        assert!(
            !crate::session_engine::compaction::threshold_compaction_due_with_drift(
                &messages,
                walk.usage_drift,
                100_000,
                0,
                &settings
            ),
            "the edited view fits"
        );
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn drop_and_replace_naming_one_entry_is_rejected() {
        let (entries, _ids) = chain(4);
        let mut walk = walk_history(&entries, None);
        let error = walk
            .apply(
                &edit(vec![
                    ContextChange::Drop { at: range(0, 3) },
                    ContextChange::Replace {
                        at: ContextSelector::Position(1),
                        text: "rewritten".to_string(),
                    },
                ]),
                0,
            )
            .unwrap_err();
        assert!(error.contains("drop and replace"), "{error}");
        assert_eq!(walk.entries.len(), 4, "a rejected edit mutates nothing");
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn replacing_a_row_before_the_usage_anchor_counts_the_replacement() {
        let lines = [
            header(),
            user_row("u0", "", "x"),
            user_row("u1", "u0", "kept"),
            assistant_row_with_usage("a0", "u1", 2_000),
            user_row("u2", "a0", "after"),
        ];
        let entries = parse_session_entries(&lines.join(
            "
",
        ));
        let mut walk = walk_history(&entries, None);
        let old_tokens = walk.entries[0].tokens;
        let before = crate::session_engine::compaction::context_tokens_with_drift(
            &walk.messages(),
            walk.usage_drift,
        );
        walk.apply(
            &edit(vec![ContextChange::Replace {
                at: ContextSelector::Position(0),
                text: "y".repeat(200_000),
            }]),
            0,
        )
        .unwrap();
        let after = crate::session_engine::compaction::context_tokens_with_drift(
            &walk.messages(),
            walk.usage_drift,
        );
        assert_eq!(
            walk.usage_drift.tokens,
            50_000 - i64::try_from(old_tokens).unwrap(),
            "the replacement's own estimate less the row it replaced"
        );
        assert_eq!(after, before - old_tokens + 50_000, "{before} -> {after}");
        assert!(after > 49_000, "{after}");
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn a_view_without_an_anchor_compacts_on_its_own_char_count() {
        let big = "x".repeat(500_000);
        let lines = [
            header(),
            user_row("u0", "", &big),
            assistant_row_with_usage("a0", "u0", 1_000),
            edit_row("e0", "a0", &serde_json::json!([{"op": "drop", "at": 1}])),
        ];
        let entries = parse_session_entries(&lines.join(
            "
",
        ));
        let walk = walk_history(&entries, None);
        let settings = crate::session_engine::compaction::CompactionSettings {
            threshold_percent: 95.0,
            enabled: true,
            reserve_tokens: 0,
            keep_recent_tokens: 1_000,
        };
        let messages = walk.messages();
        assert!(walk.usage_drift.anchor_lost);
        let estimate = crate::session_engine::compaction::context_tokens_with_drift(
            &messages,
            walk.usage_drift,
        );
        assert_eq!(estimate, 125_000, "500_000 chars / 4");
        assert!(
            crate::session_engine::compaction::threshold_compaction_due_with_drift(
                &messages,
                walk.usage_drift,
                100_000,
                0,
                &settings
            ),
            "a 125_000-token view over a 100_000 window is due"
        );
        assert!(
            !crate::session_engine::compaction::threshold_compaction_due_with_drift(
                &messages,
                walk.usage_drift,
                200_000,
                0,
                &settings
            ),
            "and a view that fits is not"
        );
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn dropping_the_compaction_row_leaves_no_anchor_for_the_prefix() {
        let lines = [
            header(),
            user_row("u0", "", "old"),
            compaction_row("c0", "u0", Some("u1")),
            user_row("u1", "c0", "kept"),
            assistant_row_with_usage("a0", "u1", 90_000),
            edit_row("e0", "a0", &serde_json::json!([{"op": "drop", "at": 0}])),
        ];
        let entries = parse_session_entries(&lines.join(
            "
",
        ));
        let walk = walk_history(&entries, None);
        assert!(
            walk.usage_drift.anchor_lost,
            "the dropped summary was part of what the anchor counted"
        );
        let estimate = crate::session_engine::compaction::context_tokens_with_drift(
            &walk.messages(),
            walk.usage_drift,
        );
        let chars: u64 = walk.messages().iter().map(estimate_tokens).sum();
        assert_eq!(estimate, chars, "no anchor: the whole view is estimated");
        assert!(estimate < 100, "{estimate}");
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn replace_then_drop_naming_one_entry_is_rejected_too() {
        let (entries, _ids) = chain(4);
        let mut walk = walk_history(&entries, None);
        let error = walk
            .apply(
                &edit(vec![
                    ContextChange::Replace {
                        at: ContextSelector::Position(1),
                        text: "rewritten".to_string(),
                    },
                    ContextChange::Drop { at: point(1) },
                ]),
                0,
            )
            .unwrap_err();
        assert!(error.contains("drop and replace"), "{error}");
        assert_eq!(walk.entries.len(), 4, "a rejected edit mutates nothing");
        assert_eq!(walk.entries[1].text, "m1");
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn a_fresh_usage_anchor_resets_the_edit_correction() {
        let big = "x".repeat(200_000);
        let lines = [
            header(),
            user_row("u0", "", &big),
            user_row("u1", "u0", "kept"),
            assistant_row_with_usage("a0", "u1", 90_000),
            edit_row("e0", "a0", &serde_json::json!([{"op": "drop", "at": 2}])),
            assistant_row_with_usage("a1", "e0", 40_000),
            user_row("u2", "a1", "after"),
            edit_row("e1", "u2", &serde_json::json!([{"op": "drop", "at": "u1"}])),
        ];
        let lost = walk_history(&parse_session_entries(&lines[..5].join("\n")), None);
        assert!(
            lost.usage_drift.anchor_lost,
            "dropping a0 leaves no observation that covers the view"
        );
        let lost_figure = crate::session_engine::compaction::context_tokens_with_drift(
            &lost.messages(),
            lost.usage_drift,
        );
        let lost_chars: u64 = lost.messages().iter().map(estimate_tokens).sum();
        assert_eq!(lost_figure, lost_chars);
        assert!(lost_figure > 50_000, "{lost_figure}");

        let walk = walk_history(&parse_session_entries(&lines.join("\n")), None);
        let settings = crate::session_engine::compaction::CompactionSettings {
            threshold_percent: 1.0,
            enabled: true,
            reserve_tokens: 0,
            keep_recent_tokens: 1_000,
        };
        let after_second_edit = crate::session_engine::compaction::context_tokens_with_drift(
            &walk.messages(),
            walk.usage_drift,
        );
        let dropped = walk
            .hidden
            .iter()
            .find(|entry| entry.id.as_deref() == Some("u1"))
            .unwrap();
        assert_eq!(
            walk.usage_drift.tokens,
            -i64::try_from(dropped.tokens).unwrap(),
            "the second edit drops one row above the 40_000 anchor"
        );
        let trailing = estimate_tokens(walk.messages().last().unwrap());
        assert_eq!(
            after_second_edit,
            40_001 + trailing - dropped.tokens,
            "the anchor reports the edited view, without the 50_000-token drop"
        );
        assert!(
            !walk.usage_drift.anchor_lost,
            "the first edit's lost anchor is forgotten once a new one reports"
        );
        assert!(
            crate::session_engine::compaction::threshold_compaction_due_with_drift(
                &walk.messages(),
                walk.usage_drift,
                200_000,
                0,
                &settings,
            ),
            "a fresh 40_000-token observation is not the 0 the stale drift claimed"
        );
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn a_note_before_the_anchor_does_not_move_the_estimate() {
        let big = "x".repeat(200_000);
        let note = "y".repeat(200_000);
        let lines = [
            header(),
            user_row("u0", "", &big),
            assistant_row_with_usage("a0", "u0", 90_000),
            edit_row(
                "e0",
                "a0",
                &serde_json::json!([{"op": "insert", "text": note, "role": "notes", "after": 0}]),
            ),
            edit_row("e1", "e0", &serde_json::json!([{"op": "drop", "at": 1}])),
            edit_row(
                "e2",
                "e1",
                &serde_json::json!([{"op": "insert", "text": note, "role": "notes", "after": 0}]),
            ),
            edit_row(
                "e3",
                "e2",
                &serde_json::json!([{"op": "replace", "at": 1, "text": "z".repeat(100_000)}]),
            ),
        ];
        let entries = parse_session_entries(&lines.join("\n"));
        let walk = walk_history(&entries, None);
        assert_eq!(walk.skipped_edits, 0);
        assert!(
            walk.usage_drift.is_clean(),
            "a note has no message, so no edit of one changes what the anchor counted"
        );
        let estimate = crate::session_engine::compaction::context_tokens_with_drift(
            &walk.messages(),
            walk.usage_drift,
        );
        assert_eq!(
            estimate,
            crate::session_engine::compaction::estimate_context_tokens(&walk.messages()).tokens,
            "no correction: the anchor plus whatever trails it"
        );
        assert!((90_000..91_000).contains(&estimate), "{estimate}");
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn a_range_end_an_earlier_edit_dropped_uses_the_off_path_rule() {
        let (entries, _ids) = chain(5);
        let mut walk = walk_history(&entries, None);
        walk.apply(&edit(vec![ContextChange::Drop { at: point(1) }]), 0)
            .unwrap();
        let error = walk
            .apply(
                &edit(vec![ContextChange::Drop {
                    at: ContextTarget::Range(ContextRange {
                        start: ContextRangeEnd::PathBound,
                        end: ContextRangeEnd::EntryId("u1".to_string()),
                    }),
                }]),
                0,
            )
            .unwrap_err();
        assert!(error.contains("no longer live"), "{error}");
        assert!(error.contains("u1"), "{error}");
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn an_insert_anchored_to_a_dropped_row_still_resolves() {
        let (entries, _ids) = chain(6);
        let mut walk = walk_history(&entries, None);
        walk.apply(
            &edit(vec![
                ContextChange::Drop { at: point(2) },
                ContextChange::Insert {
                    text: "STATE".to_string(),
                    role: ContextRole::Notes,
                    after: ContextAnchor::Position(2),
                },
            ]),
            0,
        )
        .unwrap();
        let ids: Vec<Option<&str>> = walk
            .entries
            .iter()
            .map(|entry| entry.id.as_deref())
            .collect();
        assert_eq!(
            ids,
            vec![
                Some("u0"),
                Some("u1"),
                None,
                Some("u3"),
                Some("u4"),
                Some("u5")
            ]
        );
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn an_edit_that_no_longer_resolves_is_counted_rather_than_silently_skipped() {
        let lines = [
            header(),
            user_row("u0", "", "one"),
            user_row("u1", "u0", "two"),
            user_row("u2", "u1", "three"),
            edit_row(
                "e0",
                "u2",
                &serde_json::json!([{"op": "drop", "at": [0, 2]}]),
            ),
            edit_row("e1", "e0", &serde_json::json!([{"op": "drop", "at": 3}])),
        ];
        let entries = parse_session_entries(&lines.join("\n"));
        let walk = walk_history(&entries, None);
        assert_eq!(walk.skipped_edits, 1, "e1 addresses a row e0 removed");
        assert_eq!(
            walk.entries
                .iter()
                .map(|entry| entry.text.as_str())
                .collect::<Vec<_>>(),
            vec!["three"]
        );
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn an_inserted_note_can_be_dropped_by_position_and_survives_compaction() {
        let lines = [
            header(),
            user_row("u0", "", "one"),
            edit_row(
                "e0",
                "u0",
                &serde_json::json!([{"op": "insert", "text": "STATE", "after": 0}]),
            ),
            compaction_row("c0", "e0", Some("u0")),
        ];
        let entries = parse_session_entries(&lines.join("\n"));
        let walk = walk_history(&entries, None);
        let notes: Vec<&HistoryEntry> = walk
            .entries
            .iter()
            .filter(|entry| entry.role == ContextRole::Notes)
            .collect();
        assert_eq!(notes.len(), 1, "a note is not a covered record");
        assert!(notes[0].id.is_none());
        assert_eq!(walk.messages().len(), 2, "summary plus the kept row");
    }
    #[pa_test_scratch::pa_test]
    #[test]
    fn an_edit_that_drops_a_call_sizes_the_view_it_leaves() {
        let content = serde_json::json!([text_block("running it"), tool_call_block("call-1")]);
        let lines = [
            header(),
            user_row("u0", "", "go"),
            assistant_row("a0", "u0", &content),
            tool_result_row("t0", "a0", "call-1", "done"),
            user_row("u1", "t0", "next"),
        ];
        let entries = parse_session_entries(&lines.join("\n"));
        let mut walk = walk_history(&entries, None);
        assert_eq!(
            walk.unpaired_calls(),
            0,
            "the pair is whole before the edit"
        );

        let applied = walk
            .apply(&edit(vec![ContextChange::Drop { at: point(1) }]), 0)
            .unwrap();
        assert_eq!(applied.counts.dropped, 1);
        assert_eq!(
            applied.after.estimate,
            walk.sent_estimate(),
            "the receipt sizes the view it leaves, not the one it passed through"
        );
        assert!(
            walk.hidden
                .iter()
                .any(|entry| entry.id.as_deref() == Some("t0")),
            "the stranded result left the view"
        );
        assert_eq!(
            applied.after.entries,
            u32::try_from(walk.entries.len()).unwrap()
        );
    }

    fn tool_call_block(id: &str) -> serde_json::Value {
        serde_json::json!({"type": "toolCall", "id": id, "name": "bash", "arguments": {}})
    }

    fn tool_result_row(id: &str, parent: &str, call: &str, text: &str) -> String {
        serde_json::json!({
            "type": "message",
            "id": id,
            "parentId": parent,
            "timestamp": "2024-01-01T00:00:04.000Z",
            "message": {"role": "toolResult", "toolCallId": call, "toolName": "bash",
                "content": [{"type": "text", "text": text}], "isError": false, "timestamp": 4}
        })
        .to_string()
    }

    fn entry_sum(walk: &HistoryWalk) -> u64 {
        walk.entries
            .iter()
            .filter(|entry| entry.message.is_some())
            .map(|entry| entry.tokens)
            .sum()
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn a_paired_tool_result_stays_in_the_view() {
        let content =
            serde_json::json!([{"type":"toolCall","id":"call-1","name":"bash","arguments":{}}]);
        let lines = [
            header(),
            user_row("u0", "", "run it"),
            assistant_row("a0", "u0", &content),
            tool_result_row("t0", "a0", "call-1", "done"),
            user_row("u1", "t0", "next"),
        ];
        let entries = parse_session_entries(&lines.join("\n"));
        let walk = walk_history(&entries, None);
        assert_eq!(
            walk.messages()
                .iter()
                .filter(|message| matches!(message, AgentMessage::ToolResult(_)))
                .count(),
            1
        );
        assert!(walk.hidden.is_empty());
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn an_imported_row_that_loses_its_call_leaves_its_result_out_of_the_view() {
        let lines = [
            header(),
            user_row("u0", "", "run it"),
            assistant_row(
                "a0",
                "u0",
                &serde_json::json!([text_block("no call survived")]),
            ),
            tool_result_row("t0", "a0", "call-1", "done"),
            user_row("u1", "t0", "next"),
        ];
        let entries = parse_session_entries(&lines.join("\n"));
        let mut walk = walk_history(&entries, None);
        assert!(
            walk.entries
                .iter()
                .all(|entry| !matches!(&entry.message, Some(AgentMessage::ToolResult(_)))),
            "an unpaired result is not sent"
        );
        assert!(
            walk.hidden
                .iter()
                .any(|entry| entry.id.as_deref() == Some("t0")),
            "the record still holds the result"
        );
        assert_eq!(
            texts(&walk.messages()),
            vec!["run it", "no call survived", "next"],
            "the session still opens and reads"
        );
        walk.apply(&edit(vec![ContextChange::Drop { at: point(0) }]), 0)
            .unwrap();
        assert_eq!(texts(&walk.messages()), vec!["no call survived", "next"]);
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn a_tool_call_without_its_result_leaves_the_request_and_keeps_its_text() {
        let content = serde_json::json!([text_block("running it"), tool_call_block("call-1")]);
        let lines = [
            header(),
            user_row("u0", "", "go"),
            assistant_row("a0", "u0", &content),
            user_row("u1", "a0", "next"),
        ];
        let entries = parse_session_entries(&lines.join("\n"));
        let walk = walk_history(&entries, None);
        assert_eq!(walk.unpaired_calls(), 1);
        let messages = walk.messages();
        assert_eq!(texts(&messages), vec!["go", "running it", "next"]);
        let AgentMessage::Assistant(assistant) = &messages[1] else {
            panic!("the assistant row stays");
        };
        assert_eq!(assistant.content.len(), 1, "the call block is left out");
        assert!(
            matches!(&assistant.content[0], AssistantContentBlock::Text(text) if text.text == "running it")
        );
        assert_eq!(
            walk.entries
                .iter()
                .filter(|entry| matches!(&entry.message, Some(AgentMessage::Assistant(_))))
                .count(),
            1,
            "the view keeps the row it cannot send"
        );
        assert!(walk.hidden.is_empty(), "nothing left the view");
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn a_bare_unpaired_tool_call_row_leaves_the_request_entirely() {
        let content = serde_json::json!([tool_call_block("call-1")]);
        let lines = [
            header(),
            user_row("u0", "", "go"),
            assistant_row("a0", "u0", &content),
            user_row("u1", "a0", "next"),
        ];
        let entries = parse_session_entries(&lines.join("\n"));
        let walk = walk_history(&entries, None);
        assert_eq!(texts(&walk.messages()), vec!["go", "next"]);
        assert_eq!(walk.unpaired_calls(), 1);
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn sent_estimate_counts_what_the_repair_actually_sends() {
        let unpaired = |content: serde_json::Value| {
            let lines = [
                header(),
                user_row("u0", "", "go"),
                assistant_row("a0", "u0", &content),
                user_row("u1", "a0", "next"),
            ];
            walk_history(&parse_session_entries(&lines.join("\n")), None)
        };

        let kept = unpaired(serde_json::json!([
            text_block("running it"),
            tool_call_block("call-1")
        ]));
        assert!(
            kept.sent_estimate() < entry_sum(&kept),
            "the call had weight"
        );

        let bare = unpaired(serde_json::json!([tool_call_block("call-1")]));
        assert!(
            bare.sent_estimate() < entry_sum(&bare),
            "the whole row is left out"
        );

        let lines = [
            header(),
            user_row("u0", "", "go"),
            assistant_row("a0", "u0", &serde_json::json!([tool_call_block("call-1")])),
            tool_result_row("t0", "a0", "call-1", "done"),
            user_row("u1", "t0", "next"),
        ];
        let paired = walk_history(&parse_session_entries(&lines.join("\n")), None);
        assert_eq!(
            paired.sent_estimate(),
            entry_sum(&paired),
            "nothing to repair"
        );
        assert_eq!(paired.unpaired_calls(), 0);
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn a_position_recorded_over_a_hidden_row_names_the_same_row_on_replay() {
        use crate::session::collapse;
        let lines = [
            header(),
            user_row("u0", "", "m0"),
            assistant_row("a0", "u0", &serde_json::json!([text_block("no call")])),
            tool_result_row("t0", "a0", "call-1", "ttt"),
            user_row("u1", "t0", &format!("m1{}", "x".repeat(200))),
            user_row("u2", "u1", &format!("m2{}", "x".repeat(200))),
            user_row("u3", "u2", &format!("m3{}", "x".repeat(200))),
        ];
        let entries = parse_session_entries(&lines.join("\n"));
        let mut walk = walk_history(&entries, None);
        assert_eq!(walk.hidden.len(), 1, "the orphan result left the view");

        let first = collapse::plan(
            &walk,
            &entries,
            &serde_json::json!({"turn": 3, "text": "x".repeat(40)}),
        )
        .unwrap();
        walk.apply(&first.entry, 0).unwrap();
        let second = collapse::plan(
            &walk,
            &entries,
            &serde_json::json!({"turn": 3, "text": "y".repeat(20)}),
        )
        .unwrap();
        assert!(
            format!("{:?}", second.entry.changes).contains("Position(3)"),
            "the record names the rewritten row by position: {:?}",
            second.entry.changes
        );
        walk.apply(&second.entry, 0).unwrap();
        let promised: Vec<String> = walk
            .entries
            .iter()
            .map(|entry| entry.text.clone())
            .collect();

        let mut record = lines.to_vec();
        for (id, changes) in [("e1", &first.entry), ("e2", &second.entry)] {
            record.push(edit_row(
                id,
                if id == "e1" { "u3" } else { "e1" },
                &serde_json::to_value(&changes.changes).unwrap(),
            ));
        }
        let replay = walk_history(&parse_session_entries(&record.join("\n")), None);
        let replayed: Vec<String> = replay
            .entries
            .iter()
            .map(|entry| entry.text.clone())
            .collect();
        assert_eq!(
            replayed, promised,
            "replay sees the view the receipt promised"
        );
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn message_count_is_the_number_of_messages_the_request_sends() {
        let calling = serde_json::json!([text_block("running"), tool_call_block("call-1")]);
        let bare = serde_json::json!([tool_call_block("call-9")]);
        let shapes: Vec<Vec<String>> = vec![
            vec![
                header(),
                user_row("u0", "", "one"),
                assistant_row("a0", "u0", &serde_json::json!([text_block("two")])),
            ],
            // A row imported with no blocks at all: the repair keeps it, so it
            // is one message in the request and one in the count.
            vec![
                header(),
                user_row("u0", "", "one"),
                assistant_row("a0", "u0", &serde_json::json!([])),
                user_row("u1", "a0", "two"),
            ],
            vec![
                header(),
                user_row("u0", "", "go"),
                assistant_row("a0", "u0", &calling),
                tool_result_row("t0", "a0", "call-1", "done"),
                user_row("u1", "t0", "next"),
            ],
            // A call with no result and a result with no call: the repair keeps
            // the assistant's text and drops both loose ends.
            vec![
                header(),
                user_row("u0", "", "go"),
                assistant_row("a0", "u0", &calling),
                tool_result_row("t0", "a0", "call-1", "orphan"),
                assistant_row("a1", "t0", &bare),
                user_row("u1", "a1", "next"),
            ],
        ];
        for lines in shapes {
            let walk = walk_history(&parse_session_entries(&lines.join("\n")), None);
            assert_eq!(
                walk.message_count(),
                walk.messages().len(),
                "the count agrees with the request the repair builds"
            );
        }
    }
    #[test]
    fn request_window_keeps_a_tool_call_with_its_result() {
        let lines = [
            header(),
            user_row("u1", "", "run it"),
            assistant_row("a1", "u1", &serde_json::json!([tool_call_block("call-1")])),
            tool_result_row("t0", "a1", "call-1", "done"),
            user_row("u2", "t0", "next"),
            assistant_row(
                "a2",
                "u2",
                &serde_json::json!([{"type":"text","text":"ok"}]),
            ),
        ];
        let entries = parse_session_entries(&lines.join("\n"));
        let window = request_window(&entries, Some("a2"), 3).expect("tool window");
        assert_eq!(
            window.first_kept_entry_id, "a1",
            "a window starting on a result takes its call"
        );
        assert_eq!(window.messages, 4, "the request carries call and result");
        let later = request_window(&entries, Some("a2"), 2).expect("later window");
        assert_eq!(later.first_kept_entry_id, "u2");
        assert_eq!(later.messages, 2);
    }

    #[test]
    fn request_window_resolves_inserted_and_dropped_views_to_record_rows() {
        let lines = [
            header(),
            user_row("u1", "", "one"),
            assistant_row(
                "a1",
                "u1",
                &serde_json::json!([{"type":"text","text":"ok"}]),
            ),
            user_row("u2", "a1", "two"),
            edit_row(
                "e1",
                "u2",
                &serde_json::json!([{"op": "insert", "text": "inserted", "role": "user", "after": 2}]),
            ),
            assistant_row(
                "a2",
                "e1",
                &serde_json::json!([{"type":"text","text":"ok"}]),
            ),
        ];
        let entries = parse_session_entries(&lines.join("\n"));
        let full = request_window(&entries, Some("a2"), usize::MAX).expect("full window");
        assert_eq!(full.first_kept_entry_id, "u1");
        assert_eq!(full.last_entry_id, "a2");
        assert_eq!(full.messages, 5, "the inserted message is sent");
        let inserted = request_window(&entries, Some("a2"), 2).expect("inserted boundary");
        assert_eq!(inserted.first_kept_entry_id, "e1");
        assert_eq!(inserted.last_entry_id, "a2");
        assert_eq!(inserted.messages, 2);

        let lines = [
            header(),
            user_row("u1", "", "one"),
            assistant_row(
                "a1",
                "u1",
                &serde_json::json!([{"type":"text","text":"ok"}]),
            ),
            user_row("u2", "a1", "two"),
            assistant_row(
                "a2",
                "u2",
                &serde_json::json!([{"type":"text","text":"ok"}]),
            ),
            edit_row(
                "e2",
                "a2",
                &serde_json::json!([{"op": "drop", "at": [0, 1]}]),
            ),
        ];
        let entries = parse_session_entries(&lines.join("\n"));
        let dropped = request_window(&entries, Some("e2"), 1).expect("dropped window");
        assert_eq!(dropped.first_kept_entry_id, "a2");
        assert_eq!(dropped.last_entry_id, "a2");
        assert_eq!(dropped.messages, 1);
    }
}
