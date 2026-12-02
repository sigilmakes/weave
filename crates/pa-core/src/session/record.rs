//! Record-scoped retrieval: one search over every recorded row and one read of
//! a recorded row's own text, independent of the live view.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use pa_types::session::{AgentMessage, ContextChange, ContextEditEntry, ContextRole, FileEntry};

use super::history::{
    message_from_entry, message_text, result_ids, role_of, strands_row, text_tokens, turn_numbers,
    HiddenBy, HistoryEntry, HistoryWalk, WalkEditResult,
};
use super::region::{bad_selector, Refusal, READ_CHAR_LIMIT};
use crate::session_engine::compaction::estimate_tokens;

const PREVIEW_LIMIT: usize = 120;
const SEARCH_MATCH_LIMIT: usize = 20;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    Record,
    View,
}

#[derive(Clone, Copy)]
struct Placement {
    place: &'static str,
    turn: Option<u32>,
}

/// Search every recorded row, or the rows the request carries, for a
/// case-insensitive literal match.
///
/// # Errors
///
/// Returns a refusal for a selector that is not a search dict, a missing or
/// empty query, an unknown scope, or an unknown key.
pub(crate) fn search(
    entries: &[FileEntry],
    walk: &HistoryWalk,
    selector: &Value,
) -> Result<Value, Refusal> {
    let (query, scope) = parse_search(selector)?;
    let hits = match scope {
        Scope::Record => record_hits(entries, walk, &query),
        Scope::View => view_hits(walk, &query),
    };
    let count = hits.len();
    let matches: Vec<Value> = hits.into_iter().take(SEARCH_MATCH_LIMIT).collect();
    Ok(json!({
        "ok": true,
        "matches": matches,
        "count": count,
        "truncated": count > SEARCH_MATCH_LIMIT,
    }))
}

/// The exact text one recorded row carries, addressed by its id.
///
/// # Errors
///
/// Returns a refusal for a selector that is not exactly an entry id, an
/// unknown id, or a row that carries no text.
pub(crate) fn read_entry(entries: &[FileEntry], selector: &Value) -> Result<Value, Refusal> {
    let Some(object) = selector.as_object() else {
        return Err(bad_selector(
            "read takes one selector key; entry names one recorded row".to_string(),
        ));
    };
    if object.len() != 1 || !object.contains_key("entry") {
        return Err(bad_selector(
            "the entry selector is the only key a record read takes".to_string(),
        ));
    }
    let id = object
        .get("entry")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| bad_selector("entry takes a non-empty row id".to_string()))?;
    let Some(index) = entries.iter().position(|entry| entry.id() == Some(id)) else {
        return Err(Refusal::new(
            "unknown-entry",
            format!("no recorded row in this session has the id {id:?}"),
        ));
    };
    let Some((text, tokens)) = row_text(&entries[index]) else {
        return Err(Refusal::new(
            "no-text",
            format!("the recorded row {id:?} carries no text"),
        ));
    };
    let truncated = text.chars().count() > READ_CHAR_LIMIT;
    let text = if truncated {
        text.chars().take(READ_CHAR_LIMIT).collect()
    } else {
        text
    };
    let tokens = if truncated {
        text_tokens(&text)
    } else {
        tokens
    };
    Ok(json!({
        "ok": true,
        "entry": id,
        "text": text,
        "tokens": tokens,
        "truncated": truncated,
    }))
}

fn parse_search(selector: &Value) -> Result<(String, Scope), Refusal> {
    let Some(object) = selector.as_object() else {
        return Err(bad_selector(
            "a search is a dict with `query` and an optional `scope`".to_string(),
        ));
    };
    if let Some(key) = object
        .keys()
        .find(|key| !matches!(key.as_str(), "query" | "scope"))
    {
        return Err(bad_selector(format!(
            "unknown search key {key:?}; the keys are query and scope"
        )));
    }
    let query = object
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|query| !query.is_empty())
        .ok_or_else(|| bad_selector("query must be a non-empty string".to_string()))?
        .to_string();
    let scope = match object.get("scope") {
        None => Scope::Record,
        Some(Value::String(scope)) if scope == "record" => Scope::Record,
        Some(Value::String(scope)) if scope == "view" => Scope::View,
        Some(_) => {
            return Err(bad_selector(
                "scope takes \"record\" or \"view\"".to_string(),
            ));
        }
    };
    Ok((query, scope))
}

fn record_hits(entries: &[FileEntry], walk: &HistoryWalk, query: &str) -> Vec<Value> {
    let turns = turn_numbers(&walk.entries);
    let results = result_ids(&walk.entries);
    let width = query.chars().count();
    let mut hits = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let Some(id) = entry.id() else {
            continue;
        };
        if let FileEntry::ContextEdit { payload, .. } = entry {
            edit_hits(payload, id, index, walk, &turns, query, &mut hits);
            continue;
        }
        let Some((text, role, tokens)) = row_text_parts(entry) else {
            continue;
        };
        let Some(hit) = find_hit(&text, query) else {
            continue;
        };
        let placement = message_placement(walk, index, &text, &turns, &results);
        hits.push(match_value(
            id,
            role,
            &snippet(&text, hit, width),
            tokens,
            placement,
        ));
    }
    hits
}

fn view_hits(walk: &HistoryWalk, query: &str) -> Vec<Value> {
    let turns = turn_numbers(&walk.entries);
    let results = result_ids(&walk.entries);
    let width = query.chars().count();
    walk.entries
        .iter()
        .enumerate()
        .filter_map(|(position, entry)| {
            let message = entry.message.as_ref()?;
            if matches!(message, AgentMessage::Assistant(assistant) if strands_row(assistant, &results))
            {
                return None;
            }
            let hit = find_hit(&entry.text, query)?;
            let owner = owning_id(entry)?;
            Some(match_value(
                &owner,
                entry.role.as_str(),
                &snippet(&entry.text, hit, width),
                entry.tokens,
                Placement {
                    place: "in_view",
                    turn: turns.get(position).copied(),
                },
            ))
        })
        .collect()
}

fn edit_hits(
    payload: &ContextEditEntry,
    edit_id: &str,
    edit_index: usize,
    walk: &HistoryWalk,
    turns: &[u32],
    query: &str,
    hits: &mut Vec<Value>,
) {
    let width = query.chars().count();
    let mut slot = 0u32;
    for change in &payload.changes {
        let ContextChange::Insert { text, role, .. } = change else {
            continue;
        };
        let current = slot;
        slot = slot.saturating_add(1);
        let Some(hit) = find_hit(text, query) else {
            continue;
        };
        let placement = inserted_placement(walk, edit_index, edit_id, current, text, turns);
        hits.push(match_value(
            edit_id,
            role.as_str(),
            &snippet(text, hit, width),
            text_tokens(text),
            placement,
        ));
    }
    let notes = payload
        .patch
        .iter()
        .flat_map(|patch| patch.notes.iter())
        .chain(payload.note.iter());
    for note in notes {
        let Some(hit) = find_hit(note, query) else {
            continue;
        };
        let placement = note_placement(walk, edit_index, edit_id, note, turns);
        hits.push(match_value(
            edit_id,
            ContextRole::Notes.as_str(),
            &snippet(note, hit, width),
            text_tokens(note),
            placement,
        ));
    }
}

fn message_placement(
    walk: &HistoryWalk,
    source: usize,
    text: &str,
    turns: &[u32],
    results: &HashSet<&str>,
) -> Placement {
    if let Some(position) = walk
        .entries
        .iter()
        .position(|entry| entry.source == Some(source))
    {
        let entry = &walk.entries[position];
        if entry.text != text {
            return Placement {
                place: "not_sent",
                turn: None,
            };
        }
        let turn = turns.get(position).copied();
        let unsent = match entry.message.as_ref() {
            Some(AgentMessage::Assistant(assistant)) => strands_row(assistant, results),
            Some(_) => false,
            None => entry.role == ContextRole::Notes,
        };
        return Placement {
            place: if unsent { "not_sent" } else { "in_view" },
            turn,
        };
    }
    let place = match walk.trace().removed_by(source) {
        Some(HiddenBy::Edit(_)) => "dropped",
        Some(HiddenBy::Compaction(_)) => "covered",
        Some(HiddenBy::Unpaired) => "unpaired",
        None if walk.path_rows().contains(&source) => "not_sent",
        None => "off_path",
    };
    Placement { place, turn: None }
}

fn inserted_placement(
    walk: &HistoryWalk,
    edit_index: usize,
    edit_id: &str,
    slot: u32,
    text: &str,
    turns: &[u32],
) -> Placement {
    match walk.trace().edit_results.get(&edit_index) {
        None => Placement {
            place: "off_path",
            turn: None,
        },
        Some(WalkEditResult::Stale(_)) => Placement {
            place: "stale",
            turn: None,
        },
        Some(WalkEditResult::Applied(_)) => {
            if let Some(position) = walk
                .entries
                .iter()
                .position(|entry| inserted_is(entry, edit_id, slot))
            {
                let entry = &walk.entries[position];
                if entry.text == text {
                    return Placement {
                        place: if entry.role == ContextRole::Notes {
                            "not_sent"
                        } else {
                            "in_view"
                        },
                        turn: turns.get(position).copied(),
                    };
                }
            }
            if walk
                .hidden
                .iter()
                .any(|entry| inserted_is(entry, edit_id, slot))
            {
                return Placement {
                    place: "dropped",
                    turn: None,
                };
            }
            Placement {
                place: "not_sent",
                turn: None,
            }
        }
    }
}

fn note_placement(
    walk: &HistoryWalk,
    edit_index: usize,
    edit_id: &str,
    text: &str,
    turns: &[u32],
) -> Placement {
    let place = match walk.trace().edit_results.get(&edit_index) {
        None => "off_path",
        Some(WalkEditResult::Stale(_)) => "stale",
        Some(WalkEditResult::Applied(_)) => "not_sent",
    };
    let turn = walk
        .entries
        .iter()
        .position(|entry| {
            entry.role == ContextRole::Notes
                && entry.text == text
                && entry
                    .inserted
                    .as_ref()
                    .is_some_and(|inserted| inserted.edit == edit_id)
        })
        .and_then(|position| turns.get(position).copied());
    Placement { place, turn }
}

fn inserted_is(entry: &HistoryEntry, edit_id: &str, slot: u32) -> bool {
    entry
        .inserted
        .as_ref()
        .is_some_and(|inserted| inserted.edit == edit_id && inserted.slot == slot)
}

fn owning_id(entry: &HistoryEntry) -> Option<String> {
    entry.id.clone().or_else(|| {
        entry
            .inserted
            .as_ref()
            .map(|inserted| inserted.edit.clone())
    })
}

fn match_value(entry: &str, role: &str, preview: &str, tokens: u64, placement: Placement) -> Value {
    let mut object = Map::new();
    object.insert("entry".to_string(), Value::String(entry.to_string()));
    object.insert("role".to_string(), Value::String(role.to_string()));
    object.insert("preview".to_string(), Value::String(preview.to_string()));
    object.insert("tokens".to_string(), Value::from(tokens));
    object.insert(
        "place".to_string(),
        Value::String(placement.place.to_string()),
    );
    if let Some(turn) = placement.turn {
        object.insert("turn".to_string(), Value::from(turn));
    }
    Value::Object(object)
}

fn row_text_parts(entry: &FileEntry) -> Option<(String, &'static str, u64)> {
    if let FileEntry::Compaction { payload, .. } = entry {
        return Some((
            payload.summary.clone(),
            ContextRole::User.as_str(),
            text_tokens(&payload.summary),
        ));
    }
    let message = message_from_entry(entry)?;
    Some((
        message_text(&message),
        role_of(&message).as_str(),
        estimate_tokens(&message),
    ))
}

fn row_text(entry: &FileEntry) -> Option<(String, u64)> {
    if let FileEntry::ContextEdit { payload, .. } = entry {
        let text = edit_text(payload)?;
        return Some((text.clone(), text_tokens(&text)));
    }
    let (text, _, tokens) = row_text_parts(entry)?;
    Some((text, tokens))
}

fn edit_text(payload: &ContextEditEntry) -> Option<String> {
    let mut parts: Vec<String> = payload
        .changes
        .iter()
        .filter_map(|change| match change {
            ContextChange::Insert { text, .. } if !text.is_empty() => Some(text.clone()),
            _ => None,
        })
        .collect();
    if let Some(patch) = &payload.patch {
        parts.extend(patch.notes.iter().filter(|note| !note.is_empty()).cloned());
    }
    if let Some(note) = payload.note.as_ref().filter(|note| !note.is_empty()) {
        parts.push(note.clone());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

/// The char index of the first case-insensitive literal match, if any.
fn find_hit(text: &str, query: &str) -> Option<usize> {
    let offset = text.to_lowercase().find(&query.to_lowercase())?;
    let mut folded = 0usize;
    for (index, ch) in text.chars().enumerate() {
        let width: usize = ch.to_lowercase().map(char::len_utf8).sum();
        if offset < folded + width {
            return Some(index);
        }
        folded += width;
    }
    None
}

/// Up to [`PREVIEW_LIMIT`] chars of a row around its first hit, whole chars
/// only.
fn snippet(text: &str, hit: usize, width: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    let hit_end = (hit + width.max(1)).min(chars.len());
    let budget = PREVIEW_LIMIT - usize::from(hit > 0) - usize::from(hit_end < chars.len());
    let start = hit.saturating_sub(budget / 3);
    let end = (start + budget).min(chars.len());
    let start = end.saturating_sub(budget);
    let mut out = String::new();
    if start > 0 {
        out.push('\u{2026}');
    }
    out.extend(&chars[start..end]);
    if end < chars.len() {
        out.push('\u{2026}');
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{parse_session_entries, walk_history};
    use serde_json::json;
    use serde_json::Value;

    fn header(version: u32) -> String {
        format!(
            r#"{{"type":"session","id":"s","timestamp":"2024-01-01T00:00:00.000Z","cwd":"/w","version":{version}}}"#
        )
    }

    fn parent(value: &str) -> Value {
        if value.is_empty() {
            Value::Null
        } else {
            Value::String(value.to_string())
        }
    }

    fn user_row(id: &str, parent_id: &str, text: &str) -> String {
        json!({
            "type": "message",
            "id": id,
            "parentId": parent(parent_id),
            "timestamp": "2024-01-01T00:00:01.000Z",
            "message": {"role": "user", "content": text, "timestamp": 0}
        })
        .to_string()
    }

    fn assistant_row(id: &str, parent_id: &str, content: &Value) -> String {
        json!({
            "type": "message",
            "id": id,
            "parentId": parent(parent_id),
            "timestamp": "2024-01-01T00:00:02.000Z",
            "message": {
                "role": "assistant",
                "content": content,
                "api": "test",
                "provider": "faux",
                "model": "m",
                "usage": {"input": 1, "output": 1, "cacheRead": 0, "cacheWrite": 0,
                    "totalTokens": 2,
                    "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}},
                "stopReason": "stop",
                "timestamp": 0
            }
        })
        .to_string()
    }

    fn tool_call(call: &str) -> Value {
        json!([{"type": "toolCall", "id": call, "name": "bash", "arguments": {}}])
    }

    fn tool_result_row(id: &str, parent_id: &str, call: &str, text: &str) -> String {
        json!({
            "type": "message",
            "id": id,
            "parentId": parent(parent_id),
            "timestamp": "2024-01-01T00:00:03.000Z",
            "message": {"role": "toolResult", "toolCallId": call, "toolName": "bash",
                "content": [{"type": "text", "text": text}], "isError": false, "timestamp": 3}
        })
        .to_string()
    }

    fn edit_row(id: &str, parent_id: &str, changes: &Value) -> String {
        json!({
            "type": "context_edit",
            "id": id,
            "parentId": parent(parent_id),
            "timestamp": "2024-01-01T00:00:04.000Z",
            "by": "agent",
            "changes": changes
        })
        .to_string()
    }

    fn patch_row(id: &str, parent_id: &str, patch: &Value) -> String {
        json!({
            "type": "context_edit",
            "id": id,
            "parentId": parent(parent_id),
            "timestamp": "2024-01-01T00:00:04.000Z",
            "by": "agent",
            "patch": patch
        })
        .to_string()
    }

    fn compaction_row(id: &str, parent_id: &str, summary: &str, first_kept: &str) -> String {
        json!({
            "type": "compaction",
            "id": id,
            "parentId": parent(parent_id),
            "timestamp": "2024-01-01T00:00:05.000Z",
            "summary": summary,
            "firstKeptEntryId": first_kept,
            "tokensBefore": 1234
        })
        .to_string()
    }

    fn label_row(id: &str, parent_id: &str, target: &str) -> String {
        json!({
            "type": "label",
            "id": id,
            "parentId": parent(parent_id),
            "timestamp": "2024-01-01T00:00:06.000Z",
            "targetId": target,
            "label": "mark"
        })
        .to_string()
    }

    fn view(lines: &[String]) -> (Vec<FileEntry>, HistoryWalk) {
        let entries = parse_session_entries(&lines.join("\n"));
        let walk = walk_history(&entries, None);
        (entries, walk)
    }

    fn chain(texts: &[&str]) -> (Vec<FileEntry>, HistoryWalk) {
        let mut lines = vec![header(3)];
        for (index, text) in texts.iter().enumerate() {
            let parent = if index == 0 {
                String::new()
            } else {
                format!("u{}", index - 1)
            };
            lines.push(user_row(&format!("u{index}"), &parent, text));
        }
        view(&lines)
    }

    fn refusal<T>(result: Result<T, Refusal>) -> Refusal {
        result.err().expect("the call should have refused")
    }

    fn found(entries: &[FileEntry], walk: &HistoryWalk, query: &str) -> Value {
        search(entries, walk, &json!({"query": query})).unwrap()
    }

    fn match_at(found: &Value, index: usize) -> &Value {
        &found["matches"][index]
    }

    #[test]
    fn a_collapsed_row_is_found_by_record_search_and_read_by_entry() {
        let (entries, walk) = view(&[
            header(3),
            user_row("u0", "", "needle collapsed"),
            user_row("u1", "u0", "keep me"),
            user_row("u2", "u1", "tail"),
            edit_row("e0", "u2", &json!([{"op": "drop", "at": 0}])),
        ]);
        assert_eq!(walk.hidden.len(), 1);
        let hits = found(&entries, &walk, "needle");
        assert_eq!(hits["count"], 1);
        let hit = match_at(&hits, 0);
        assert_eq!(hit["entry"], "u0");
        assert_eq!(hit["place"], "dropped");
        assert_eq!(hit["role"], "user");
        assert!(hit["turn"].is_null(), "a hidden row has no view turn");

        let live = search(
            &entries,
            &walk,
            &json!({"query": "needle", "scope": "view"}),
        )
        .unwrap();
        assert_eq!(live["count"], 0, "the view no longer carries the row");

        let read = read_entry(&entries, &json!({"entry": "u0"})).unwrap();
        assert_eq!(read["text"], "needle collapsed");
        assert!(read["tokens"].as_u64().unwrap() > 0);
        assert_eq!(read["truncated"], false);
    }

    #[test]
    fn a_covered_row_is_found_by_record_search_and_read_by_entry() {
        let (entries, walk) = view(&[
            header(3),
            user_row("u0", "", "needle covered"),
            user_row("u1", "u0", "second"),
            compaction_row("c0", "u1", "needle summary", "u2"),
            user_row("u2", "c0", "third"),
            user_row("u3", "u2", "fourth"),
        ]);
        assert_eq!(walk.hidden.len(), 2);
        let hits = found(&entries, &walk, "needle");
        assert_eq!(hits["count"], 2);
        assert_eq!(match_at(&hits, 0)["entry"], "u0");
        assert_eq!(match_at(&hits, 0)["place"], "covered");
        assert!(match_at(&hits, 0)["turn"].is_null());
        assert_eq!(match_at(&hits, 1)["entry"], "c0");
        assert_eq!(match_at(&hits, 1)["place"], "in_view");
        assert_eq!(match_at(&hits, 1)["turn"], 1, "the summary owns turn 1");

        let read = read_entry(&entries, &json!({"entry": "u0"})).unwrap();
        assert_eq!(read["text"], "needle covered");
        let summary = read_entry(&entries, &json!({"entry": "c0"})).unwrap();
        assert_eq!(summary["text"], "needle summary");
    }

    #[test]
    fn an_off_path_row_is_found_and_read_without_touching_the_view() {
        let (entries, walk) = view(&[
            header(3),
            user_row("u0", "", "root"),
            user_row("b0", "u0", "needle abandoned"),
            user_row("u1", "u0", "main"),
            user_row("u2", "u1", "tail"),
        ]);
        let hits = found(&entries, &walk, "needle");
        assert_eq!(hits["count"], 1);
        assert_eq!(match_at(&hits, 0)["entry"], "b0");
        assert_eq!(match_at(&hits, 0)["place"], "off_path");
        assert!(match_at(&hits, 0)["turn"].is_null());
        let read = read_entry(&entries, &json!({"entry": "b0"})).unwrap();
        assert_eq!(read["text"], "needle abandoned");
    }

    #[test]
    fn a_replaced_row_stays_readable_as_its_recorded_pre_edit_text() {
        let (entries, walk) = view(&[
            header(3),
            user_row("u0", "", "needle original"),
            user_row("u1", "u0", "tail"),
            edit_row(
                "e0",
                "u1",
                &json!([{"op": "replace", "at": 0, "text": "replacement text"}]),
            ),
        ]);
        let hits = found(&entries, &walk, "needle");
        assert_eq!(hits["count"], 1);
        assert_eq!(match_at(&hits, 0)["entry"], "u0");
        assert_eq!(match_at(&hits, 0)["place"], "not_sent");
        assert!(
            match_at(&hits, 0)["turn"].is_null(),
            "the view carries different text at that row"
        );
        let read = read_entry(&entries, &json!({"entry": "u0"})).unwrap();
        assert_eq!(read["text"], "needle original");

        let live = search(
            &entries,
            &walk,
            &json!({"query": "replacement", "scope": "view"}),
        )
        .unwrap();
        assert_eq!(live["count"], 1);
        assert_eq!(match_at(&live, 0)["entry"], "u0");
        assert_eq!(match_at(&live, 0)["place"], "in_view");
        assert_eq!(match_at(&live, 0)["turn"], 1);
    }

    #[test]
    fn legacy_inserted_text_is_found_and_read_through_its_edit_row() {
        let (entries, walk) = view(&[
            header(3),
            user_row("u0", "", "root"),
            user_row("u1", "u0", "next"),
            user_row("u2", "u1", "tail"),
            edit_row(
                "e0",
                "u2",
                &json!([{"op": "insert", "text": "needle inserted", "role": "user"}]),
            ),
        ]);
        let hits = found(&entries, &walk, "needle");
        assert_eq!(hits["count"], 1);
        assert_eq!(match_at(&hits, 0)["entry"], "e0");
        assert_eq!(match_at(&hits, 0)["role"], "user");
        assert_eq!(match_at(&hits, 0)["place"], "in_view");
        assert!(match_at(&hits, 0)["turn"].as_u64().unwrap() > 0);
        let read = read_entry(&entries, &json!({"entry": "e0"})).unwrap();
        assert_eq!(read["text"], "needle inserted");
    }

    #[test]
    fn legacy_inserted_text_dropped_by_a_later_edit_stays_searchable() {
        let (entries, walk) = view(&[
            header(3),
            user_row("u0", "", "root"),
            user_row("u1", "u0", "next"),
            user_row("u2", "u1", "tail"),
            edit_row(
                "e0",
                "u2",
                &json!([{"op": "insert", "text": "needle inserted", "role": "user"}]),
            ),
            edit_row("e1", "e0", &json!([{"op": "drop", "at": [3, 4]}])),
        ]);
        assert_eq!(walk.hidden.len(), 1);
        let hits = found(&entries, &walk, "needle");
        assert_eq!(hits["count"], 1);
        assert_eq!(match_at(&hits, 0)["entry"], "e0");
        assert_eq!(match_at(&hits, 0)["place"], "dropped");
        assert!(match_at(&hits, 0)["turn"].is_null());
        let read = read_entry(&entries, &json!({"entry": "e0"})).unwrap();
        assert_eq!(read["text"], "needle inserted");
    }

    #[test]
    fn a_note_is_found_and_read_through_its_edit_row() {
        let (entries, walk) = view(&[
            header(3),
            user_row("u0", "", "root"),
            user_row("u1", "u0", "tail"),
            edit_row(
                "e0",
                "u1",
                &json!([{"op": "insert", "text": "needle note", "role": "notes"}]),
            ),
        ]);
        let hits = found(&entries, &walk, "needle");
        assert_eq!(hits["count"], 1);
        assert_eq!(match_at(&hits, 0)["entry"], "e0");
        assert_eq!(match_at(&hits, 0)["role"], "notes");
        assert_eq!(match_at(&hits, 0)["place"], "not_sent");
        assert!(
            match_at(&hits, 0)["turn"].as_u64().is_some(),
            "the note sits in the view even though the request never sends it"
        );
        let read = read_entry(&entries, &json!({"entry": "e0"})).unwrap();
        assert_eq!(read["text"], "needle note");
    }

    #[test]
    fn a_patch_commit_places_hides_and_notes_are_all_addressable() {
        let (entries, walk) = view(&[
            header(4),
            user_row("u0", "", "needle hidden"),
            user_row("u1", "u0", "live tail"),
            user_row("p0", "u1", "needle placed"),
            patch_row(
                "e0",
                "u1",
                &json!({
                    "hide": ["u0"],
                    "place": [{"id": "p0", "after": "u1"}],
                    "notes": ["needle note"]
                }),
            ),
        ]);
        let hits = found(&entries, &walk, "needle");
        assert_eq!(hits["count"], 3);
        assert_eq!(match_at(&hits, 0)["entry"], "u0");
        assert_eq!(match_at(&hits, 0)["place"], "dropped");
        assert_eq!(match_at(&hits, 1)["entry"], "p0");
        assert_eq!(match_at(&hits, 1)["place"], "in_view");
        assert_eq!(match_at(&hits, 1)["turn"], 2);
        assert_eq!(match_at(&hits, 2)["entry"], "e0");
        assert_eq!(match_at(&hits, 2)["role"], "notes");
        assert_eq!(match_at(&hits, 2)["place"], "not_sent");

        let read = read_entry(&entries, &json!({"entry": "p0"})).unwrap();
        assert_eq!(read["text"], "needle placed");
        let commit = read_entry(&entries, &json!({"entry": "e0"})).unwrap();
        assert_eq!(commit["text"], "needle note");
    }

    #[test]
    fn a_stale_edit_row_is_searchable_and_readable() {
        let (entries, walk) = view(&[
            header(3),
            user_row("u0", "", "root"),
            user_row("u1", "u0", "tail"),
            edit_row(
                "e0",
                "u1",
                &json!([
                    {"op": "drop", "at": [99, 100]},
                    {"op": "insert", "text": "needle stale", "role": "user"}
                ]),
            ),
        ]);
        assert_eq!(walk.skipped_edits, 1);
        let hits = found(&entries, &walk, "needle");
        assert_eq!(hits["count"], 1);
        assert_eq!(match_at(&hits, 0)["entry"], "e0");
        assert_eq!(match_at(&hits, 0)["place"], "stale");
        let read = read_entry(&entries, &json!({"entry": "e0"})).unwrap();
        assert_eq!(read["text"], "needle stale");
    }

    #[test]
    fn an_unpaired_result_is_marked_and_a_stranded_call_is_not_sent() {
        let (entries, walk) = view(&[
            header(3),
            user_row("u0", "", "run it"),
            assistant_row("a0", "u0", &tool_call("call-1")),
            tool_result_row("r0", "a0", "call-2", "needle orphan"),
            user_row("u1", "r0", "later"),
        ]);
        let orphan = found(&entries, &walk, "needle");
        assert_eq!(orphan["count"], 1);
        assert_eq!(match_at(&orphan, 0)["entry"], "r0");
        assert_eq!(match_at(&orphan, 0)["place"], "unpaired");
        assert!(match_at(&orphan, 0)["turn"].is_null());
        let read = read_entry(&entries, &json!({"entry": "r0"})).unwrap();
        assert_eq!(read["text"], "needle orphan");

        let stranded = found(&entries, &walk, "tool call");
        assert_eq!(stranded["count"], 1);
        assert_eq!(match_at(&stranded, 0)["entry"], "a0");
        assert_eq!(match_at(&stranded, 0)["place"], "not_sent");
        assert_eq!(
            match_at(&stranded, 0)["turn"],
            1,
            "the row sits in the view even though the request leaves it out"
        );
    }

    #[test]
    fn a_live_hit_carries_its_place_and_turn_in_both_scopes() {
        let (entries, walk) = chain(&["needle first", "middle", "needle last"]);
        let record = found(&entries, &walk, "  NEEDLE  ");
        assert_eq!(record["count"], 2);
        assert_eq!(record["truncated"], false);
        let first = match_at(&record, 0);
        assert_eq!(first["entry"], "u0");
        assert_eq!(first["role"], "user");
        assert_eq!(first["place"], "in_view");
        assert_eq!(first["turn"], 1);
        assert!(first["tokens"].as_u64().unwrap() > 0);
        assert!(first["preview"].as_str().unwrap().contains("needle"));
        assert_eq!(match_at(&record, 1)["turn"], 3);

        let live = search(
            &entries,
            &walk,
            &json!({"query": "needle", "scope": "view"}),
        )
        .unwrap();
        assert_eq!(
            live, record,
            "every live hit is the same match in both scopes"
        );
    }

    #[test]
    fn a_search_caps_its_matches_and_reports_how_many_it_found() {
        let texts: Vec<String> = (0..25).map(|index| format!("match {index}")).collect();
        let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
        let (entries, walk) = chain(&refs);
        let hits = found(&entries, &walk, "match");
        assert_eq!(
            hits["matches"].as_array().unwrap().len(),
            SEARCH_MATCH_LIMIT
        );
        assert_eq!(hits["count"], 25);
        assert_eq!(hits["truncated"], true);

        let texts: Vec<String> = (0..SEARCH_MATCH_LIMIT)
            .map(|index| format!("hit {index}"))
            .collect();
        let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
        let (entries, walk) = chain(&refs);
        let exact = found(&entries, &walk, "hit");
        assert_eq!(
            exact["matches"].as_array().unwrap().len(),
            SEARCH_MATCH_LIMIT
        );
        assert_eq!(exact["count"], SEARCH_MATCH_LIMIT);
        assert_eq!(exact["truncated"], false);
    }

    #[test]
    fn a_preview_keeps_whole_chars_around_the_hit() {
        let body = format!("{} needle {}", "\u{e9}".repeat(300), "\u{fc}".repeat(300));
        let (entries, walk) = chain(&[&body, "tail"]);
        let hits = found(&entries, &walk, "NEEDLE");
        let preview = match_at(&hits, 0)["preview"].as_str().unwrap();
        assert!(preview.chars().count() <= PREVIEW_LIMIT, "{preview}");
        assert!(preview.contains("needle"), "{preview}");
        assert!(
            preview.starts_with('\u{2026}') && preview.ends_with('\u{2026}'),
            "both sides are cut: {preview}"
        );

        let (entries, walk) = chain(&["needle only"]);
        let short = found(&entries, &walk, "needle");
        assert_eq!(match_at(&short, 0)["preview"], "needle only");
    }

    #[test]
    fn a_search_is_a_two_key_dict_and_an_entry_read_is_one_key() {
        let (entries, walk) = chain(&["root", "tail"]);
        for selector in [
            json!(null),
            json!(12),
            json!([]),
            json!({}),
            json!({"query": ""}),
            json!({"query": "   "}),
            json!({"query": 12}),
            json!({"query": "x", "turn": 1}),
            json!({"query": "x", "scope": "all"}),
            json!({"query": "x", "scope": null}),
        ] {
            let refused = refusal(search(&entries, &walk, &selector));
            assert_eq!(
                refused.kind, "bad-selector",
                "{selector} should be a bad selector"
            );
        }
        let empty = refusal(search(&entries, &walk, &json!({"query": "  "})));
        assert_eq!(empty.message, "query must be a non-empty string");
        let unknown = refusal(search(&entries, &walk, &json!({"query": "x", "turrn": 1})));
        assert!(unknown.message.contains("turrn"), "{}", unknown.message);

        for selector in [
            json!(null),
            json!({}),
            json!({"turn": 1}),
            json!({"entry": 12}),
            json!({"entry": ""}),
            json!({"entry": "u0", "turn": 1}),
        ] {
            let refused = refusal(read_entry(&entries, &selector));
            assert_eq!(
                refused.kind, "bad-selector",
                "{selector} should be a bad selector"
            );
        }
        let missing = refusal(read_entry(&entries, &json!({"entry": "nope"})));
        assert_eq!(missing.kind, "unknown-entry");

        let (entries, walk) = view(&[
            header(3),
            user_row("u0", "", "root"),
            label_row("l0", "u0", "u0"),
        ]);
        assert_eq!(walk.entries.len(), 1);
        let no_text = refusal(read_entry(&entries, &json!({"entry": "l0"})));
        assert_eq!(no_text.kind, "no-text");
    }

    #[test]
    fn a_search_and_an_entry_read_never_change_the_record_or_the_view() {
        let (entries, walk) = view(&[
            header(3),
            user_row("u0", "", "needle one"),
            user_row("u1", "u0", "needle two"),
            edit_row("e0", "u1", &json!([{"op": "drop", "at": 1}])),
        ]);
        let rows = |walk: &HistoryWalk| {
            walk.entries
                .iter()
                .chain(&walk.hidden)
                .map(|entry| {
                    (
                        entry.id.clone(),
                        entry.source,
                        entry.turn,
                        entry.text.clone(),
                        entry.tokens,
                    )
                })
                .collect::<Vec<_>>()
        };
        let before_entries = entries.clone();
        let before_view = rows(&walk);
        found(&entries, &walk, "needle");
        read_entry(&entries, &json!({"entry": "u0"})).unwrap();
        read_entry(&entries, &json!({"entry": "u1"})).unwrap();
        assert_eq!(entries, before_entries);
        assert_eq!(rows(&walk), before_view);
    }
}
