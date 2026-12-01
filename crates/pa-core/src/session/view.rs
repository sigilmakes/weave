//! The session view: one projection of the walk plus the record's own shape
//! (depth, children, labels, places, edit effects). Pure: no clock, no I/O, no
//! registry.

use std::collections::{BTreeMap, HashMap, HashSet};

use pa_types::session::{ContextRepresentation, FileEntry};
use pa_types::session_view::{
    ArchiveKind, Effect, InputRow, Label, LiveView, ModelRef, Place, Row, SessionFacts,
    SessionView, Unresolved, ViewEntry,
};

use super::history::{turn_numbers, walk_history, HistoryWalk, WalkEditResult};

/// The record rows of a session log, with every `session` header removed.
///
/// A header is not a record row, and a caller that keeps it shifts every
/// source index by one. Adapters that read a file (`SessionFile`, a
/// `history_snapshot`) pass their entries through this before projecting.
#[must_use]
pub fn rows_without_header(entries: &[FileEntry]) -> Vec<FileEntry> {
    entries
        .iter()
        .filter(|entry| !matches!(entry, FileEntry::Header { .. }))
        .cloned()
        .collect()
}

/// Project one leaf of a session record.
///
/// Each record row becomes exactly one [`Row`] at the same index; the
/// `session` header, if a caller leaves one in, is stripped first. The
/// projection is total — a row this build cannot interpret is
/// [`Place::NotSent`], an edit that no longer resolves is [`Place::Stale`]
/// with the walk's own message, and an unresolved fork is carried in
/// [`SessionView::unresolved`]. None of these add, remove, or reorder a
/// record row. An unknown `active_leaf` falls back to the record's last row
/// instead of yielding an empty view.
///
/// `Row::index` and `InputRow` positions are record-row positions after the
/// header strip. An adapter that cross-references its own file slice passes
/// that slice through [`rows_without_header`] first.
///
/// `missing_forks` is supplied by composition; Phase 1a passes an empty slice.
#[must_use]
pub fn from_log(
    rows: &[InputRow],
    active_leaf: Option<&str>,
    missing_forks: &[Unresolved],
) -> SessionView {
    let record_rows: Vec<&InputRow> = rows
        .iter()
        .filter(|row| !matches!(row.entry, FileEntry::Header { .. }))
        .collect();
    let entries: Vec<FileEntry> = record_rows.iter().map(|row| row.entry.clone()).collect();
    let resolved_leaf = match active_leaf {
        Some(id) if !id.is_empty() && entries.iter().any(|entry| entry.id() == Some(id)) => {
            Some(id.to_string())
        }
        _ => entries.last().and_then(FileEntry::id).map(str::to_owned),
    };
    let walk = walk_history(&entries, resolved_leaf.as_deref());
    let trace = walk.trace();
    let (depth, children) = depths_and_children(&entries);
    let labels = active_labels(&entries);
    let view_positions: HashMap<usize, u32> = walk
        .entries
        .iter()
        .enumerate()
        .filter_map(|(position, entry)| {
            entry
                .source
                .and_then(|source| u32::try_from(position).ok().map(|p| (source, p)))
        })
        .collect();
    let on_path: HashSet<usize> = walk.path_rows().iter().copied().collect();
    let turns = turn_numbers(&walk.entries);
    let mut out = Vec::with_capacity(record_rows.len());
    for row in &record_rows {
        let index = out.len();
        let place = place_of(index, &walk, &view_positions, &on_path, &entries);
        let effect = match trace.edit_results.get(&index) {
            Some(WalkEditResult::Applied(applied)) => Some(Effect {
                touched: applied.touched.clone(),
                before: applied.before,
                after: applied.after,
                drift_delta: applied.drift_delta,
                anchor_lost: applied.anchor_lost,
            }),
            _ => None,
        };
        let replaced_by = trace
            .replaced_by
            .get(&index)
            .map(|source| row_id(&entries, *source));
        let view_position = match &place {
            Place::InView { position } => Some(*position),
            // A commit that applied sits where the view changed: the entries in
            // front of it are the seam it occupies on the spine.
            Place::Applied => match trace.edit_results.get(&index) {
                Some(WalkEditResult::Applied(applied)) => Some(applied.seam),
                _ => None,
            },
            _ => None,
        };
        out.push(Row {
            index,
            entry: row.entry.clone(),
            origin: row.origin.clone(),
            depth: depth.get(index).copied().unwrap_or(0),
            children: children.get(index).copied().unwrap_or(0),
            label: row.entry.id().and_then(|id| labels.get(id)).cloned(),
            place,
            view_position,
            replaced_by,
            effect,
        });
    }
    let live = live_view(&walk, resolved_leaf.as_deref(), &view_positions, &turns);
    SessionView {
        facts: SessionFacts { labels },
        rows: out,
        live,
        fork: None,
        unresolved: missing_forks.to_vec(),
    }
}

fn place_of(
    index: usize,
    walk: &HistoryWalk,
    view_positions: &HashMap<usize, u32>,
    on_path: &HashSet<usize>,
    entries: &[FileEntry],
) -> Place {
    let trace = walk.trace();
    if let Some(result) = trace.edit_results.get(&index) {
        return match result {
            WalkEditResult::Applied(_) => Place::Applied,
            WalkEditResult::Stale(error) => Place::Stale {
                error: error.clone(),
            },
        };
    }
    if let Some(position) = view_positions.get(&index) {
        return Place::InView {
            position: *position,
        };
    }
    if let Some(removed) = trace.removed_by(index) {
        return match removed {
            super::history::HiddenBy::Edit(source) => Place::Dropped {
                by: row_id(entries, source),
            },
            super::history::HiddenBy::Compaction(source) => Place::Covered {
                by: row_id(entries, source),
            },
            super::history::HiddenBy::Unpaired => Place::Unpaired,
        };
    }
    if on_path.contains(&index) {
        Place::NotSent
    } else {
        Place::OffPath
    }
}

fn row_id(entries: &[FileEntry], source: usize) -> String {
    entries
        .get(source)
        .and_then(FileEntry::id)
        .unwrap_or_default()
        .to_string()
}

fn live_view(
    walk: &HistoryWalk,
    resolved_leaf: Option<&str>,
    view_positions: &HashMap<usize, u32>,
    turns: &[u32],
) -> LiveView {
    let entries: Vec<ViewEntry> = walk
        .entries
        .iter()
        .enumerate()
        .map(|(position, entry)| ViewEntry {
            id: entry.id.clone(),
            source: entry.source.and_then(|source| u32::try_from(source).ok()),
            role: entry.role,
            tokens: entry.tokens,
            text: entry.text.clone(),
            turn: turns.get(position).copied().unwrap_or(1),
            seq: entry.seq,
        })
        .collect();
    let estimate = walk.sent_estimate();
    let hidden_estimate = walk
        .hidden
        .iter()
        .filter(|entry| entry.message.is_some())
        .map(|entry| entry.tokens)
        .sum();
    let archive = walk
        .trace()
        .archive_source
        .map(|_| match walk.archive.as_ref() {
            Some(archive)
                if !matches!(
                    archive.representation,
                    ContextRepresentation::Standard { .. }
                ) =>
            {
                ArchiveKind::Native
            }
            _ => ArchiveKind::Portable,
        });
    let archive_row = walk
        .trace()
        .archive_source
        .and_then(|source| view_positions.get(&source).copied());
    let active_leaf = resolved_leaf.map(str::to_owned);
    LiveView {
        entries,
        estimate,
        drift: walk.usage_drift,
        anchor_lost: walk.usage_drift.anchor_lost,
        hidden: u32::try_from(walk.hidden.len()).unwrap_or(u32::MAX),
        hidden_estimate,
        unpaired_calls: u32::try_from(walk.unpaired_calls()).unwrap_or(u32::MAX),
        skipped_edits: u32::try_from(walk.skipped_edits).unwrap_or(u32::MAX),
        active_leaf,
        archive,
        archive_row,
        model: walk.model.as_ref().map(|(provider, model_id)| ModelRef {
            provider: provider.clone(),
            model_id: model_id.clone(),
        }),
        thinking_level: walk.thinking_level.clone(),
        service_tier: walk.service_tier,
    }
}

/// Depth and direct-child counts, computed iteratively with memoisation.
/// A cycle has no root, so every row on the cycle is depth 0.
fn depths_and_children(entries: &[FileEntry]) -> (Vec<u32>, Vec<u32>) {
    let by_id: HashMap<&str, usize> = entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| entry.id().map(|id| (id, index)))
        .collect();
    let parent: Vec<Option<usize>> = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            entry
                .parent_id()
                .and_then(|id| by_id.get(id).copied())
                .filter(|&parent| parent != index)
        })
        .collect();
    let mut depth = vec![0u32; entries.len()];
    let mut state = vec![0u8; entries.len()];
    let mut stack: Vec<usize> = Vec::new();
    for start in 0..entries.len() {
        if state[start] == 2 {
            continue;
        }
        stack.clear();
        let mut current = Some(start);
        while let Some(index) = current {
            match state[index] {
                2 => break,
                1 => {
                    for &member in &stack {
                        state[member] = 2;
                        depth[member] = 0;
                    }
                    break;
                }
                _ => {
                    state[index] = 1;
                    stack.push(index);
                    current = parent[index];
                }
            }
        }
        while let Some(index) = stack.pop() {
            if state[index] == 2 {
                continue;
            }
            let resolved = parent[index].map_or(0, |parent| {
                if state[parent] == 2 {
                    depth[parent].saturating_add(1)
                } else {
                    0
                }
            });
            depth[index] = resolved;
            state[index] = 2;
        }
    }
    let mut children = vec![0u32; entries.len()];
    for parent in parent.iter().flatten() {
        children[*parent] = children[*parent].saturating_add(1);
    }
    (depth, children)
}

/// Active label per target id: last `label` row wins, a null label clears it.
fn active_labels(entries: &[FileEntry]) -> BTreeMap<String, Label> {
    let mut labels = BTreeMap::new();
    for entry in entries {
        let FileEntry::Label { payload, .. } = entry else {
            continue;
        };
        match &payload.label {
            Some(text) => {
                labels.insert(
                    payload.target_id.clone(),
                    Label {
                        text: text.clone(),
                        by: entry.id().unwrap_or_default().to_string(),
                        timestamp: entry.timestamp().to_string(),
                    },
                );
            }
            None => {
                labels.remove(&payload.target_id);
            }
        }
    }
    labels
}

#[cfg(test)]
#[path = "view_tests.rs"]
mod tests;
