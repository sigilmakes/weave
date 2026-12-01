//! The span rewrite behind `history.edit`: one pure plan, one recorded row.
//!
//! `history.edit` on a span is the collapse. This module turns a selector into
//! the changes that carry it out: it widens the named region to whole turns,
//! keeps a tool call and its result on the same side, pins every boundary to a
//! record id where one exists, refuses an edit that cannot gain or that would
//! cover the accepted archive, and records the effect it measured. Nothing here
//! writes; a refusal leaves the record untouched.

use std::collections::HashMap;

use serde_json::Value;

use pa_types::ai::AssistantContentBlock;
use pa_types::session::{
    AgentMessage, ContextAnchor, ContextAnchorKind, ContextChange, ContextEditEntry,
    ContextEditKind, ContextEditNote, ContextRange, ContextRangeEnd, ContextRole, ContextSelector,
    ContextTarget, FileEntry,
};

use super::history::{HistoryEntry, HistoryWalk};
use super::region::{bad_selector, newest_addressable, select_for_edit, summary_position, Refusal};

/// One planned write: the row to append, what it does, and the effect it claims.
pub struct Plan {
    /// The v3/v4 change-list form of the same edit. A log older than v4 can hold
    /// only this one, and so can an edit whose region names a row that has no id
    /// to point at.
    pub entry: ContextEditEntry,
    /// The composition form: hide named rows, place a message row that already
    /// exists, append notes. `None` when the region cannot be named by id.
    pub commit: Option<PatchPlan>,
    /// `replaced`, `dropped`, or `appended`.
    pub action: &'static str,
    /// Pre-edit turn bounds after widening, one pair per edited span.
    pub turns: Vec<[u32; 2]>,
    /// Inserted notes the edit keeps inside the region.
    pub kept_notes: usize,
    /// The planned span grew beyond the named region: to whole turns, or to
    /// keep a tool call with its result.
    pub widened: bool,
}

/// The composition one edit commit records. Every member names a row id: the
/// committed rows are the content, and this plan only wires them into the view.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PatchPlan {
    pub hide: Vec<String>,
    /// Replacement and inserted rows to append before the commit, with the row
    /// each derives from and the view entry each lands after.
    pub place: Vec<PlacedMessage>,
    pub notes: Vec<String>,
}

/// One message row the edit needs in the log before its commit can name it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacedMessage {
    pub text: String,
    /// The row this message derives from; `None` starts a root branch.
    pub parent: Option<String>,
    /// The view entry this message lands after; `None` lands at the view start.
    pub after: Option<String>,
}

/// A half-open run of live-view positions.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Span {
    start: usize,
    end: usize,
}

/// Plan the one write a call asks for, pinned to the record's own ids.
///
/// # Errors
///
/// Returns a refusal for a bad selector, an unaddressable turn, a region that
/// covers the archive the request replays, a region that would separate a tool
/// call from its result across the turn being served, a rewrite that does not
/// gain, or an edit that would write nothing.
pub fn plan(walk: &HistoryWalk, entries: &[FileEntry], selector: &Value) -> Result<Plan, Refusal> {
    let text = match selector.get("text") {
        None | Some(Value::Null) => "",
        Some(Value::String(text)) => text.as_str(),
        Some(_) => return Err(bad_selector("text takes a string".to_string())),
    };
    let Some(region) = select_for_edit(walk, entries, selector)? else {
        if text.is_empty() {
            return Err(Refusal::new(
                "empty-edit",
                "at_end appends text; an empty note would write nothing".to_string(),
            ));
        }
        return Ok(note_plan(text));
    };
    let turns = super::history::turn_numbers(&walk.entries);
    let named = Span {
        start: region.start,
        end: region.end,
    };
    let mut span = widen(&turns, named);
    refuse_archive(walk, &turns, span)?;
    span = repair_pairing(walk, &turns, span)?;
    refuse_archive(walk, &turns, span)?;

    let kept_notes = (span.start..span.end)
        .filter(|position| is_note(&walk.entries[*position]))
        .count();
    let drop_positions: Vec<usize> = (span.start..span.end)
        .filter(|position| !is_note(&walk.entries[*position]))
        .collect();
    if drop_positions.is_empty() {
        return Err(Refusal::new(
            "empty-edit",
            "the region holds only notes; there is nothing to drop and no place to put the text"
                .to_string(),
        ));
    }
    let before = sent_tokens(&walk.entries[span.start..span.end]);
    let after = text_tokens(text);
    if !text.is_empty() && after >= before {
        return Err(Refusal::new(
            "no-gain",
            format!(
                "the replacement is not smaller than the region: {after} tokens for {before}; a rewrite must free more than it adds"
            ),
        ));
    }

    let mut changes: Vec<ContextChange> = Vec::new();
    if !text.is_empty() {
        changes.push(ContextChange::Insert {
            text: text.to_string(),
            role: ContextRole::User,
            after: insertion_anchor(walk, span.start),
        });
    }
    changes.extend(drop_changes(walk, &drop_positions));
    let anchor_kind = if changes.iter().any(|change| match change {
        ContextChange::Insert { after, .. } => {
            !matches!(after, ContextAnchor::EntryId(_) | ContextAnchor::Start)
        }
        ContextChange::Drop { at } => target_is_positional(at),
        ContextChange::Replace { .. } => false,
    }) {
        ContextAnchorKind::Position
    } else {
        ContextAnchorKind::Ids
    };
    let action = if text.is_empty() {
        "dropped"
    } else {
        "replaced"
    };
    let bounds = turn_bounds(&turns, span);
    let kind = if text.is_empty() {
        ContextEditKind::Drop
    } else {
        ContextEditKind::Collapse
    };
    let effect = ContextEditNote {
        kind,
        turns: vec![bounds.0, bounds.1],
        widened: span != named,
        tokens_before: before,
        tokens_after: after,
        anchor_kind,
    };
    Ok(Plan {
        commit: patch_plan(walk, &drop_positions, text).map(|place| {
            let mut commit = place;
            commit.notes = Vec::new();
            commit
        }),
        entry: ContextEditEntry {
            by: "agent".to_string(),
            changes,
            patch: None,
            note: None,
            effect: Some(effect),
        },
        action,
        turns: vec![[bounds.0, bounds.1]],
        kept_notes,
        widened: span != named,
    })
}

/// The id-only form of the same edit: the rows that leave, and the message row
/// that takes their place. `None` when a row it must name has no id, which only
/// a v3/v4 change list can address.
fn patch_plan(walk: &HistoryWalk, drop_positions: &[usize], text: &str) -> Option<PatchPlan> {
    let hide = drop_positions
        .iter()
        .map(|position| walk.entries[*position].id.clone())
        .collect::<Option<Vec<String>>>()?;
    if text.is_empty() {
        return Some(PatchPlan {
            hide,
            place: Vec::new(),
            notes: Vec::new(),
        });
    }
    let start = *drop_positions.first()?;
    let after = match insertion_anchor(walk, start) {
        ContextAnchor::EntryId(id) => Some(id),
        ContextAnchor::Start => None,
        ContextAnchor::Position(_) => return None,
    };
    Some(PatchPlan {
        hide,
        place: vec![PlacedMessage {
            text: text.to_string(),
            parent: after.clone(),
            after,
        }],
        notes: Vec::new(),
    })
}

fn note_plan(text: &str) -> Plan {
    let tokens = text_tokens(text);
    Plan {
        commit: Some(PatchPlan {
            hide: Vec::new(),
            place: Vec::new(),
            notes: vec![text.to_string()],
        }),
        entry: ContextEditEntry {
            by: "agent".to_string(),
            changes: vec![ContextChange::Insert {
                text: text.to_string(),
                role: ContextRole::Notes,
                after: ContextAnchor::Position(-1),
            }],
            patch: None,
            note: None,
            effect: Some(ContextEditNote {
                kind: ContextEditKind::Note,
                turns: Vec::new(),
                widened: false,
                tokens_before: 0,
                tokens_after: tokens,
                anchor_kind: ContextAnchorKind::Position,
            }),
        },
        action: "appended",
        turns: Vec::new(),
        kept_notes: 0,
        widened: false,
    }
}

/// Expand a run of positions outward to the turns its ends fall in.
fn widen(turns: &[u32], span: Span) -> Span {
    let Some(first) = turns.get(span.start).copied() else {
        return span;
    };
    let Some(last) = turns.get(span.end.saturating_sub(1)).copied() else {
        return span;
    };
    let start = turns.iter().position(|turn| *turn == first).unwrap_or(0);
    let end = turns
        .iter()
        .rposition(|turn| *turn == last)
        .map_or(span.end, |position| position + 1);
    Span {
        start: start.min(span.start),
        end: end.max(span.end),
    }
}

fn turn_bounds(turns: &[u32], span: Span) -> (u32, u32) {
    let first = turns.get(span.start).copied().unwrap_or(1);
    let last = turns
        .get(span.end.saturating_sub(1))
        .copied()
        .unwrap_or(first);
    (first, last)
}

fn is_note(entry: &HistoryEntry) -> bool {
    entry.role == ContextRole::Notes
}

fn sent_tokens(entries: &[HistoryEntry]) -> u64 {
    entries
        .iter()
        .filter(|entry| entry.message.is_some())
        .map(|entry| entry.tokens)
        .sum()
}

fn text_tokens(text: &str) -> u64 {
    (text.chars().count() as u64).div_ceil(4)
}

/// The row the replacement text lands after: an id where the boundary row has
/// one, the view start for a root region, a position for an inserted row.
fn insertion_anchor(walk: &HistoryWalk, start: usize) -> ContextAnchor {
    if start == 0 {
        return ContextAnchor::Start;
    }
    anchor(&walk.entries[start - 1], start - 1)
}

/// Drop changes over the positions that leave, coalesced into consecutive runs.
/// A run that ends at the path bound says so, so a later append cannot move the
/// region's end.
fn drop_changes(walk: &HistoryWalk, positions: &[usize]) -> Vec<ContextChange> {
    let mut changes = Vec::new();
    let mut index = 0usize;
    while index < positions.len() {
        let first = positions[index];
        let mut last = first;
        while index + 1 < positions.len() && positions[index + 1] == last + 1 {
            index += 1;
            last = positions[index];
        }
        changes.push(ContextChange::Drop {
            at: ContextTarget::Range(ContextRange {
                start: range_end(&walk.entries[first], first),
                end: match walk.entries.get(last + 1) {
                    None => ContextRangeEnd::PathBound,
                    Some(entry) => range_end(entry, last + 1),
                },
            }),
        });
        index += 1;
    }
    changes
}

fn target_is_positional(target: &ContextTarget) -> bool {
    match target {
        ContextTarget::Point(selector) => !matches!(selector, ContextSelector::EntryId(_)),
        ContextTarget::Range(range) => {
            !matches!(
                range.start,
                ContextRangeEnd::PathBound | ContextRangeEnd::EntryId(_)
            ) || !matches!(
                range.end,
                ContextRangeEnd::PathBound | ContextRangeEnd::EntryId(_)
            )
        }
    }
}

fn range_end(entry: &HistoryEntry, position: usize) -> ContextRangeEnd {
    match entry.id.clone() {
        Some(id) => ContextRangeEnd::EntryId(id),
        None => ContextRangeEnd::Position(position as i64),
    }
}

fn anchor(entry: &HistoryEntry, position: usize) -> ContextAnchor {
    match entry.id.clone() {
        Some(id) => ContextAnchor::EntryId(id),
        None => ContextAnchor::Position(position as i64),
    }
}

/// The accepted archive's row is compaction's to move. A span edit that covers
/// it refuses, and names the first turn after it so the next call can work.
fn refuse_archive(walk: &HistoryWalk, turns: &[u32], span: Span) -> Result<(), Refusal> {
    let Some(summary) = summary_position(walk) else {
        return Ok(());
    };
    if !(span.start..span.end).contains(&summary) {
        return Ok(());
    }
    let after = turns.get(summary).copied().unwrap_or(1) + 1;
    let refusal = Refusal::new(
        "covers-archive",
        "the region covers the summary the request replays; rewriting it would drop the archive it stands for, which is compaction's change to make".to_string(),
    );
    match newest_addressable(turns) {
        Some(addressable) if after <= addressable => {
            Err(refusal.fixing(serde_json::json!({"turns": [after, null]})))
        }
        _ => Err(refusal),
    }
}

/// A tool call and its result leave the view together. Turn granularity gets
/// this for free unless a queued message split the pair across turns; then the
/// region widens outward until both sides are inside. A pair split by the turn
/// being served cannot be widened, so it refuses.
fn repair_pairing(walk: &HistoryWalk, turns: &[u32], mut span: Span) -> Result<Span, Refusal> {
    let Some(addressable) = newest_addressable(turns) else {
        return Ok(span);
    };
    let calls = call_positions(walk);
    let results = result_positions(walk);
    for _ in 0..=walk.entries.len() {
        let mut next = span;
        for (position, entry) in walk.entries.iter().enumerate() {
            let inside = (span.start..span.end).contains(&position);
            match &entry.message {
                Some(AgentMessage::Assistant(assistant)) => {
                    if !inside {
                        continue;
                    }
                    for block in &assistant.content {
                        let AssistantContentBlock::ToolCall(call) = block else {
                            continue;
                        };
                        if let Some(result) = results.get(call.id.as_str()) {
                            if !(span.start..span.end).contains(result) {
                                next = cover(turns, next, *result);
                            }
                        }
                    }
                }
                Some(AgentMessage::ToolResult(result)) => {
                    if !inside {
                        continue;
                    }
                    if let Some(call) = calls.get(result.tool_call_id.as_str()) {
                        if !(span.start..span.end).contains(call) {
                            next = cover(turns, next, *call);
                        }
                    }
                }
                _ => {}
            }
        }
        if next == span {
            let (first, last) = turn_bounds(turns, span);
            if first > addressable || last > addressable {
                return Err(Refusal::new(
                    "pairing",
                    "the region's tool pair reaches into the turn being served, so the call and its result cannot leave together".to_string(),
                ));
            }
            return Ok(span);
        }
        span = next;
    }
    Ok(span)
}

fn cover(turns: &[u32], span: Span, position: usize) -> Span {
    widen(
        turns,
        Span {
            start: span.start.min(position),
            end: span.end.max(position + 1),
        },
    )
}

fn call_positions(walk: &HistoryWalk) -> HashMap<&str, usize> {
    let mut calls = HashMap::new();
    for (position, entry) in walk.entries.iter().enumerate() {
        let Some(AgentMessage::Assistant(assistant)) = &entry.message else {
            continue;
        };
        for block in &assistant.content {
            if let AssistantContentBlock::ToolCall(call) = block {
                calls.insert(call.id.as_str(), position);
            }
        }
    }
    calls
}

fn result_positions(walk: &HistoryWalk) -> HashMap<&str, usize> {
    let mut results = HashMap::new();
    for (position, entry) in walk.entries.iter().enumerate() {
        if let Some(AgentMessage::ToolResult(result)) = &entry.message {
            results.insert(result.tool_call_id.as_str(), position);
        }
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{parse_session_entries, walk_history};
    use serde_json::json;

    fn header() -> String {
        r#"{"type":"session","id":"s","timestamp":"2024-01-01T00:00:00.000Z","cwd":"/w","version":4}"#.to_string()
    }

    fn row(id: &str, parent: &str, body: &str) -> String {
        let parent = if parent.is_empty() {
            "null".to_string()
        } else {
            format!("\"{parent}\"")
        };
        format!(
            r#"{{"type":"message","id":"{id}","parentId":{parent},"timestamp":"2024-01-01T00:00:01.000Z","message":{body}}}"#
        )
    }

    fn user_row(id: &str, parent: &str, text: &str) -> String {
        row(
            id,
            parent,
            &format!(r#"{{"role":"user","content":"{text}","timestamp":0}}"#),
        )
    }

    fn assistant_row(id: &str, parent: &str, content: &str) -> String {
        format!(
            r#"{{"type":"message","id":"{id}","parentId":"{parent}","timestamp":"2024-01-01T00:00:02.000Z","message":{{"role":"assistant","content":{content},"api":"test","provider":"faux","model":"m","usage":{{"input":1,"output":1,"cacheRead":0,"cacheWrite":0,"totalTokens":2,"cost":{{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}}}},"stopReason":"stop","timestamp":0}}}}"#
        )
    }

    fn tool_result_row(id: &str, parent: &str, call: &str, text: &str) -> String {
        format!(
            r#"{{"type":"message","id":"{id}","parentId":"{parent}","timestamp":"2024-01-01T00:00:03.000Z","message":{{"role":"toolResult","toolCallId":"{call}","toolName":"bash","content":[{{"type":"text","text":"{text}"}}],"isError":false,"timestamp":3}}}}"#
        )
    }

    fn call_block(call: &str) -> String {
        format!(r#"[{{"type":"toolCall","id":"{call}","name":"bash","arguments":{{}}}}]"#)
    }

    fn compaction_row(id: &str, parent: &str) -> String {
        format!(
            r#"{{"type":"compaction","id":"{id}","parentId":"{parent}","timestamp":"2024-01-01T00:00:05.000Z","summary":"the story so far","firstKeptEntryId":"{parent}","tokensBefore":1234}}"#
        )
    }

    fn native_compaction_row(id: &str, parent: &str, first_kept: &str, covered: &str) -> String {
        format!(
            r#"{{"type":"compaction","id":"{id}","parentId":"{parent}","timestamp":"2024-01-01T00:00:05.000Z","summary":"the story so far","firstKeptEntryId":"{first_kept}","tokensBefore":1234,"contextArchive":{{"version":1,"strategy":"standard","compactor":"c","creatorGeneration":"g","preparedLeaf":"{parent}","coveredEntryIds":{covered},"representation":{{"kind":"responses","provider":"openai","endpoint":"responses","model":"m","archive":"body"}}}}}}"#
        )
    }

    fn note_edit(id: &str, parent: &str, after: &str) -> String {
        format!(
            r#"{{"type":"context_edit","id":"{id}","parentId":"{parent}","timestamp":"2024-01-01T00:00:04.000Z","by":"agent","changes":[{{"op":"insert","text":"STATE: keep me","role":"notes","after":"{after}"}}]}}"#
        )
    }

    fn view(lines: &[String]) -> (Vec<FileEntry>, HistoryWalk) {
        let entries = parse_session_entries(&lines.join("\n"));
        let walk = walk_history(&entries, None);
        (entries, walk)
    }

    fn chain(turns: usize) -> (Vec<FileEntry>, HistoryWalk) {
        let mut lines = vec![header()];
        for index in 0..turns {
            let parent = if index == 0 {
                String::new()
            } else {
                format!("u{}", index - 1)
            };
            lines.push(user_row(
                &format!("u{index}"),
                &parent,
                &format!("m{index}"),
            ));
        }
        view(&lines)
    }

    fn padded(turns: usize) -> (Vec<FileEntry>, HistoryWalk) {
        let mut lines = vec![header()];
        for index in 0..turns {
            let parent = if index == 0 {
                String::new()
            } else {
                format!("u{}", index - 1)
            };
            lines.push(user_row(
                &format!("u{index}"),
                &parent,
                &format!("m{index}{}", "x".repeat(200)),
            ));
        }
        view(&lines)
    }

    fn refusal<T>(result: Result<T, Refusal>) -> Refusal {
        result.err().expect("the call should have refused")
    }

    fn note(plan: &Plan) -> &ContextEditNote {
        plan.entry
            .effect
            .as_ref()
            .expect("a planned edit records its effect")
    }

    #[test]
    fn a_span_is_recorded_as_ids_not_positions() {
        let (entries, walk) = padded(5);
        let plan = plan(&walk, &entries, &json!({"turns": [2, 3], "text": "tiny"})).unwrap();
        assert_eq!(plan.action, "replaced");
        assert_eq!(plan.turns, vec![[2, 3]]);
        assert!(!note(&plan).widened);
        assert_eq!(note(&plan).kind, ContextEditKind::Collapse);
        assert_eq!(note(&plan).anchor_kind, ContextAnchorKind::Ids);
        assert!(matches!(
            plan.entry.changes[0],
            ContextChange::Insert {
                after: ContextAnchor::EntryId(ref anchor),
                ..
            } if anchor == "u0"
        ));
        assert!(matches!(
            &plan.entry.changes[1],
            ContextChange::Drop {
                at: ContextTarget::Range(ContextRange {
                    start: ContextRangeEnd::EntryId(start),
                    end: ContextRangeEnd::EntryId(end),
                })
            } if start == "u1" && end == "u3"
        ));
    }

    #[test]
    fn a_drop_records_the_weight_it_freed() {
        let (entries, mut walk) = padded(4);
        let before = walk.sent_estimate();
        let plan = plan(&walk, &entries, &json!({"turn": 2})).unwrap();
        assert_eq!(plan.action, "dropped");
        assert_eq!(note(&plan).kind, ContextEditKind::Drop);
        assert_eq!(note(&plan).tokens_after, 0);
        assert!(note(&plan).tokens_before > 0);
        walk.apply(&plan.entry, 0).unwrap();
        assert_eq!(walk.entries.len(), 3);
        assert!(walk.sent_estimate() < before);
    }

    #[test]
    fn a_root_span_inserts_at_start_and_does_not_inherit_the_first_role() {
        let lines = vec![
            header(),
            assistant_row("a0", "", r#"[{"type":"text","text":"no call"}]"#),
            user_row("u1", "a0", "one"),
            user_row("u2", "u1", "two"),
        ];
        let (entries, mut walk) = view(&lines);
        assert_eq!(walk.entries[0].role, ContextRole::Assistant);
        let plan = plan(&walk, &entries, &json!({"turn": 1, "text": "summary"})).unwrap();
        assert!(matches!(
            plan.entry.changes[0],
            ContextChange::Insert {
                after: ContextAnchor::Start,
                role: ContextRole::User,
                ..
            }
        ));
        walk.apply(&plan.entry, 0).unwrap();
        assert_eq!(walk.entries[0].text, "summary");
        assert_eq!(walk.entries[0].role, ContextRole::User);
        assert!(matches!(
            walk.entries[0].message,
            Some(AgentMessage::User(_))
        ));
        assert_eq!(
            super::super::history::turn_numbers(&walk.entries)[0],
            1,
            "the prepended row opens the first turn"
        );
    }

    #[test]
    fn the_text_lands_immediately_after_its_anchor() {
        let (entries, mut walk) = padded(5);
        let plan = plan(&walk, &entries, &json!({"turn": 3, "text": "tiny"})).unwrap();
        walk.apply(&plan.entry, 0).unwrap();
        let texts: Vec<&str> = walk
            .entries
            .iter()
            .map(|entry| entry.text.as_str())
            .collect();
        assert_eq!(texts.len(), 5);
        assert!(texts[0].starts_with("m0"), "{texts:?}");
        assert!(texts[1].starts_with("m1"), "{texts:?}");
        assert_eq!(texts[2], "tiny", "{texts:?}");
        assert!(texts[3].starts_with("m3"), "{texts:?}");
    }

    #[test]
    fn a_mid_turn_range_widens_to_whole_turns() {
        let turns = [1, 1, 2, 2, 3];
        let widened = widen(&turns, Span { start: 1, end: 3 });
        assert_eq!((widened.start, widened.end), (0, 4));
        assert_eq!(turn_bounds(&turns, widened), (1, 2));
    }

    #[test]
    fn a_pair_split_by_a_queued_message_widens_the_region_and_keeps_the_pair() {
        let lines = vec![
            header(),
            user_row("u0", "", "run it"),
            assistant_row("a0", "u0", &call_block("call-1")),
            user_row("u1", "a0", "queued"),
            tool_result_row("t0", "u1", "call-1", "done"),
            user_row("u2", "t0", "after"),
        ];
        let (entries, mut walk) = view(&lines);
        let plan = plan(&walk, &entries, &json!({"turn": 2})).unwrap();
        assert_eq!(plan.turns, vec![[1, 2]], "the region widened to the call");
        assert!(note(&plan).widened);
        let before = walk.entries.len();
        walk.apply(&plan.entry, 0).unwrap();
        assert_eq!(
            walk.entries.len(),
            1,
            "only the turn after the pair survives"
        );
        assert_eq!(walk.unpaired_calls(), 0, "the pair left together");
        assert!(walk.entries.len() < before);
    }

    #[test]
    fn a_pair_reaching_the_served_turn_refuses() {
        let lines = vec![
            header(),
            user_row("u0", "", "run it"),
            assistant_row("a0", "u0", &call_block("call-1")),
            user_row("u1", "a0", "next"),
            tool_result_row("t0", "u1", "call-1", "done"),
        ];
        let (entries, walk) = view(&lines);
        let refused = refusal(plan(&walk, &entries, &json!({"turn": 1})));
        assert_eq!(refused.kind, "pairing");
        assert_eq!(refused.fix, None, "the turn being served cannot be widened");
    }

    #[test]
    fn no_gain_is_measured_on_the_region_the_edit_leaves() {
        let (entries, walk) = padded(4);
        let refused = refusal(plan(
            &walk,
            &entries,
            &json!({"turn": 2, "text": "x".repeat(4_000)}),
        ));
        assert_eq!(refused.kind, "no-gain");
        assert!(refused.message.contains("tokens"), "{}", refused.message);
    }

    #[test]
    fn covering_the_archive_refuses_with_a_usable_fix() {
        let lines = vec![
            header(),
            user_row("u0", "", "old"),
            user_row("u1", "u0", "kept"),
            compaction_row("c0", "u1"),
            user_row("u2", "c0", "after"),
        ];
        let (entries, walk) = view(&lines);
        let covered = refusal(plan(&walk, &entries, &json!({"turns": [1, 2]})));
        assert_eq!(covered.kind, "covers-archive");
        let fix = covered.fix.expect("a fix");
        assert_eq!(fix, json!({"turns": [2, null]}));
        let plan = plan(&walk, &entries, &fix).expect("the fix works");
        assert_eq!(plan.action, "dropped");
    }

    #[test]
    fn an_empty_append_refuses_and_a_note_appends_to_the_view_only() {
        let (entries, mut walk) = padded(4);
        let empty = refusal(plan(&walk, &entries, &json!({"at_end": true})));
        assert_eq!(empty.kind, "empty-edit");

        let sent = walk.messages().len();
        let plan = plan(
            &walk,
            &entries,
            &json!({"at_end": true, "text": "STATE: x"}),
        )
        .unwrap();
        assert_eq!(plan.action, "appended");
        assert!(plan.turns.is_empty());
        assert_eq!(note(&plan).kind, ContextEditKind::Note);
        walk.apply(&plan.entry, 0).unwrap();
        assert_eq!(walk.entries.len(), 5);
        assert_eq!(walk.entries[4].role, ContextRole::Notes);
        assert_eq!(walk.messages().len(), sent, "a note is never sent");
    }

    #[test]
    fn a_boundary_fallback_records_a_position_and_says_so() {
        let (entries, mut walk) = padded(4);
        let first = plan(
            &walk,
            &entries,
            &json!({"turn": 2, "text": "a".repeat(120)}),
        )
        .unwrap();
        assert_eq!(note(&first).anchor_kind, ContextAnchorKind::Ids);
        walk.apply(&first.entry, 0).unwrap();
        assert!(
            walk.entries[1].id.is_none(),
            "the row is inserted, not recorded"
        );

        let again = plan(&walk, &entries, &json!({"turn": 2, "text": "b".repeat(40)})).unwrap();
        assert_eq!(note(&again).anchor_kind, ContextAnchorKind::Position);
        assert!(matches!(
            again.entry.changes[1],
            ContextChange::Drop {
                at: ContextTarget::Range(ContextRange {
                    start: ContextRangeEnd::Position(1),
                    end: ContextRangeEnd::EntryId(ref id),
                }),
            } if id == "u2"
        ));
        walk.apply(&again.entry, 0).unwrap();
        assert_eq!(walk.entries[1].text, "b".repeat(40));
        assert_eq!(walk.entries.len(), 4);
    }

    #[test]
    fn a_rewritten_turn_can_be_covered_by_a_span_after_a_reread() {
        let (entries, mut walk) = padded(4);
        let first = plan(
            &walk,
            &entries,
            &json!({"turn": 2, "text": "a".repeat(120)}),
        )
        .unwrap();
        walk.apply(&first.entry, 0).unwrap();

        let span = plan(&walk, &entries, &json!({"turns": [2, 3]})).unwrap();
        assert_eq!(span.action, "dropped");
        assert_eq!(note(&span).anchor_kind, ContextAnchorKind::Position);
        walk.apply(&span.entry, 0).unwrap();
        assert_eq!(walk.entries.len(), 2);
        assert_eq!(walk.entries[0].text, format!("m0{}", "x".repeat(200)));
        assert_eq!(walk.entries[1].text, format!("m3{}", "x".repeat(200)));
        assert_eq!(
            walk.hidden.len(),
            3,
            "the inserted row and both dropped rows"
        );
    }

    #[test]
    fn an_inserted_note_inside_the_region_is_kept_and_counted() {
        let lines = vec![
            header(),
            user_row("u0", "", "one"),
            note_edit("e0", "u0", "u0"),
            user_row("u1", "e0", "two"),
            user_row("u2", "u1", "three"),
        ];
        let (entries, mut walk) = view(&lines);
        assert_eq!(walk.entries[1].role, ContextRole::Notes);
        let plan = plan(&walk, &entries, &json!({"turns": [1, 2]})).unwrap();
        assert_eq!(plan.kept_notes, 1);
        assert_eq!(
            plan.entry.changes.len(),
            2,
            "one run either side of the note"
        );
        walk.apply(&plan.entry, 0).unwrap();
        assert_eq!(walk.entries.len(), 2);
        assert_eq!(walk.entries[0].role, ContextRole::Notes);
        assert_eq!(walk.entries[1].text, "three");
    }

    #[test]
    fn a_refusal_leaves_the_view_untouched_and_the_next_call_works() {
        let (entries, mut walk) = padded(4);
        let texts: Vec<String> = walk
            .entries
            .iter()
            .map(|entry| entry.text.clone())
            .collect();
        let refused = refusal(plan(
            &walk,
            &entries,
            &json!({"turn": 2, "text": "z".repeat(2_000)}),
        ));
        assert_eq!(refused.kind, "no-gain");
        assert_eq!(
            walk.entries
                .iter()
                .map(|entry| entry.text.clone())
                .collect::<Vec<_>>(),
            texts,
            "a refusal plans nothing, so nothing changed"
        );

        let plan = plan(&walk, &entries, &json!({"turn": 2, "text": "z"})).unwrap();
        walk.apply(&plan.entry, 0).unwrap();
        assert_eq!(walk.entries[1].text, "z");
    }

    #[test]
    fn a_label_naming_no_live_entry_refuses_without_a_parse() {
        let (entries, walk) = chain(4);
        let refused = refusal(plan(
            &walk,
            &entries,
            &json!({"label": "nope", "text": "x"}),
        ));
        assert_eq!(refused.kind, "out-of-range");
        let two = refusal(plan(
            &walk,
            &entries,
            &json!({"turn": 1, "last": 2, "text": "x"}),
        ));
        assert_eq!(two.kind, "bad-selector");
        assert!(two.message.contains("exactly one"), "{}", two.message);
    }

    #[test]
    fn the_note_round_trips_through_the_row() {
        let (entries, walk) = padded(4);
        let plan = plan(&walk, &entries, &json!({"turn": 2, "text": "tiny"})).unwrap();
        let row = FileEntry::ContextEdit {
            payload: plan.entry,
            base: pa_types::session::EntryBase {
                id: Some("e1".to_string()),
                parent_id: Some("u3".to_string()),
                timestamp: Some("2024-01-01T00:00:06.000Z".to_string()),
                rest: pa_types::JsonMap::new(),
            },
        };
        let json = serde_json::to_string(&row).unwrap();
        let decoded: FileEntry = serde_json::from_str(&json).unwrap();
        let FileEntry::ContextEdit { payload, .. } = decoded else {
            panic!("a context edit");
        };
        assert!(payload.note.is_none(), "the effect is its own field");
        let effect = payload.effect.expect("the effect");
        assert_eq!(effect.kind, ContextEditKind::Collapse);
        assert_eq!(effect.turns, vec![2, 2]);
        assert_eq!(effect.anchor_kind, ContextAnchorKind::Ids);
        assert!(json.contains("\"anchorKind\":\"ids\""), "{json}");
        assert!(json.contains("\"tokensBefore\""), "{json}");
    }
    fn payload_row(id: &str, parent: &str, payload: &ContextEditEntry) -> String {
        let mut value = serde_json::to_value(payload).unwrap();
        let object = value.as_object_mut().unwrap();
        object.insert("type".to_string(), json!("context_edit"));
        object.insert("id".to_string(), json!(id));
        object.insert("parentId".to_string(), json!(parent));
        object.insert("timestamp".to_string(), json!("2024-01-01T00:00:06.000Z"));
        value.to_string()
    }

    #[test]
    fn a_recorded_span_replays_identically_after_an_unrelated_append() {
        let mut lines = vec![header()];
        for index in 0..4 {
            let parent = if index == 0 {
                String::new()
            } else {
                format!("u{}", index - 1)
            };
            lines.push(user_row(
                &format!("u{index}"),
                &parent,
                &format!("m{index}{}", "x".repeat(200)),
            ));
        }
        let (entries, mut walk) = view(&lines);
        let plan = plan(&walk, &entries, &json!({"turn": 2, "text": "tiny"})).unwrap();
        walk.apply(&plan.entry, 0).unwrap();
        let promised: Vec<String> = walk
            .entries
            .iter()
            .map(|entry| entry.text.clone())
            .collect();

        let mut record = lines.clone();
        record.push(payload_row("e1", "u3", &plan.entry));
        record.push(user_row("u4", "e1", "later"));
        let (_, replay) = view(&record);
        let replayed: Vec<String> = replay
            .entries
            .iter()
            .map(|entry| entry.text.clone())
            .collect();
        assert_eq!(
            replayed[..promised.len()],
            promised[..],
            "the ids the edit recorded still name the same rows"
        );
        assert_eq!(replayed.last().unwrap(), "later");
    }

    #[test]
    fn derived_turns_match_the_view_and_reset_behind_a_compaction() {
        let compaction = r#"{"type":"compaction","id":"c0","parentId":"u1","timestamp":"2024-01-01T00:00:05.000Z","summary":"the story so far","firstKeptEntryId":null,"tokensBefore":1234}"#.to_string();
        let lines = vec![
            header(),
            user_row("u0", "", "old"),
            user_row("u1", "u0", "also old"),
            compaction,
            user_row("u2", "c0", "after"),
            user_row("u3", "u2", "newest"),
        ];
        let (entries, walk) = view(&lines);
        let turns = super::super::history::turn_numbers(&walk.entries);
        assert_eq!(turns, vec![1, 2, 3], "the summary is turn 1");
        let plan = plan(&walk, &entries, &json!({"turn": 2})).unwrap();
        assert_eq!(plan.action, "dropped");
        assert_eq!(plan.turns, vec![[2, 2]]);
        assert_eq!(note(&plan).turns, vec![2, 2]);
        assert!(plan.entry.changes.iter().any(|change| matches!(
            change,
            ContextChange::Drop {
                at: ContextTarget::Range(ContextRange {
                    start: ContextRangeEnd::EntryId(id),
                    ..
                })
            } if id == "u2"
        )));
    }

    #[test]
    fn a_native_archive_summary_is_out_of_reach_too() {
        let lines = vec![
            header(),
            user_row("u0", "", "one"),
            assistant_row("a0", "u0", r#"[{"type":"text","text":"ok"}]"#),
            user_row("u1", "a0", "two"),
            assistant_row("a1", "u1", r#"[{"type":"text","text":"ok"}]"#),
            native_compaction_row("c0", "a1", "u1", r#"["u0", "a0"]"#),
            user_row("u2", "c0", "three"),
            assistant_row("a2", "u2", r#"[{"type":"text","text":"ok"}]"#),
            user_row("u3", "a2", "four"),
        ];
        let (entries, walk) = view(&lines);
        assert_eq!(walk.entries[0].text, "the story so far");
        assert!(
            walk.entries[0].message.is_none(),
            "a native summary is view-only"
        );
        let turns = super::super::history::turn_numbers(&walk.entries);
        assert_eq!(
            &turns[..3],
            &[1, 2, 2],
            "the summary owns turn 1 and the first kept turn opens turn 2"
        );
        let refused = refusal(plan(&walk, &entries, &json!({"turn": 1, "text": "s"})));
        assert_eq!(refused.kind, "covers-archive");
        assert_eq!(refused.fix, Some(json!({"turns": [2, null]})));
        let read = super::super::region::read(&walk, &entries, &json!({"turn": 1})).unwrap();
        assert_eq!(
            read["turns"].as_array().unwrap().len(),
            1,
            "turn 1 is the summary alone"
        );
        assert_eq!(read["turns"][0]["text"], "the story so far");
        let plan = plan(&walk, &entries, &json!({"turn": 2, "text": "s"})).unwrap();
        assert_eq!(
            plan.turns,
            vec![[2, 2]],
            "the first turn after the archive collapses"
        );
    }
}
