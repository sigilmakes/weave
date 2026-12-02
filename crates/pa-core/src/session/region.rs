//! The live-view history surface: one selector vocabulary over
//! [`HistoryWalk`], one region reading, and one status.
//!
//! A selector is a one-key dict. `read` and `edit` share the same turn keys and
//! the same turn numbering; `edit` alone accepts `at_end` and `text`. An edit's
//! write plan lives in [`super::collapse`]. Every refusal is a value: nothing
//! here returns `Err` for a rule the caller broke, and a refusal never touches
//! the record. A record-scoped search and an entry read live in
//! [`super::record`].
use std::collections::BTreeMap;

use serde_json::{json, Value};

use pa_types::session::FileEntry;

use super::history::{HistoryEntry, HistoryWalk};

/// Characters of history text one `read` call returns before it reports a
/// cut.
pub const READ_CHAR_LIMIT: usize = 64 * 1024;

const LARGEST_LIMIT: usize = 8;
const PREVIEW_LIMIT: usize = 120;
const SELECTOR_KEYS: [&str; 5] = ["turn", "turns", "last", "label", "at_end"];
const FINDING_KEY: &str = "largest";

/// Which call is asking, so a key outside that call's set is refused by name.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Method {
    Read,
    Edit,
}

impl Method {
    fn keys(self) -> &'static str {
        match self {
            Self::Read => "turn, turns, last, label",
            Self::Edit => "turn, turns, last, label, at_end",
        }
    }
}

/// A refusal is data: the rule that rejected the call, and a selector the same
/// call accepts when one exists.
#[derive(Debug, Clone)]
pub struct Refusal {
    pub kind: &'static str,
    pub message: String,
    pub fix: Option<Value>,
}

impl Refusal {
    pub(crate) fn new(kind: &'static str, message: String) -> Self {
        Self {
            kind,
            message,
            fix: None,
        }
    }

    pub(crate) fn fixing(mut self, fix: Value) -> Self {
        self.fix = Some(fix);
        self
    }

    /// The record's own rule rejected the planned write.
    #[must_use]
    pub fn refused(message: String) -> Self {
        Self::new("refused", message)
    }

    /// A message arrived between the snapshot and the append, twice.
    #[must_use]
    pub fn stale() -> Self {
        Self::new(
            "stale",
            "the session changed while the edit was being planned; nothing was written, so the same call can be retried".to_string(),
        )
    }

    /// Render the refusal as the surface's error result.
    #[must_use]
    pub fn value(&self, method: &str, selector: &Value) -> Value {
        json!({
            "ok": false,
            "error": {
                "kind": self.kind,
                "method": method,
                "selector": selector,
                "message": self.message,
                "fix": self.fix,
            },
        })
    }
}

pub(crate) fn bad_selector(message: String) -> Refusal {
    Refusal::new("bad-selector", message)
}

fn out_of_range(message: String, fix: Value) -> Refusal {
    Refusal::new("out-of-range", message).fixing(fix)
}

enum Selector {
    Turn(u32),
    Turns(u32, Option<u32>),
    Last(u32),
    Label(String),
    End,
    Largest(u32),
}

pub(crate) struct Region {
    pub(crate) start: usize,
    pub(crate) end: usize,
}

/// Turn numbers for the current view: turn 1 is its oldest turn, and a user
/// role row starts the next one.
fn turn_numbers(walk: &HistoryWalk) -> Vec<u32> {
    super::history::turn_numbers(&walk.entries)
}

/// The newest turn is the one being served, so it is not addressable.
pub(crate) fn newest_addressable(turns: &[u32]) -> Option<u32> {
    turns
        .iter()
        .max()
        .copied()
        .filter(|newest| *newest > 1)
        .map(|newest| newest - 1)
}

fn selector_of(selector: &Value, method: Method) -> Result<Selector, Refusal> {
    let Some(object) = selector.as_object() else {
        return Err(bad_selector(format!(
            "a selector is a dict with exactly one key from {}",
            method.keys()
        )));
    };
    let mut found: Option<(&str, &Value)> = None;
    for (key, value) in object {
        if key == "text" {
            continue;
        }
        if key == FINDING_KEY {
            return value
                .as_u64()
                .filter(|count| *count >= 1)
                .map(|count| Selector::Largest(count.min(u64::from(u32::MAX)) as u32))
                .ok_or_else(|| bad_selector("largest takes a positive int".to_string()));
        }
        if !SELECTOR_KEYS.contains(&key.as_str()) {
            return Err(bad_selector(format!(
                "unknown selector key {key:?}; the keys are {}",
                method.keys()
            )));
        }
        if let Some((first, _)) = found {
            return Err(bad_selector(format!(
                "exactly one selector key per call, not {first:?} and {key:?}"
            )));
        }
        found = Some((key.as_str(), value));
    }
    let Some((key, value)) = found else {
        return Err(bad_selector(format!(
            "a call takes exactly one selector key: {}",
            method.keys()
        )));
    };
    match key {
        "turn" => positive(value, "turn").map(Selector::Turn),
        "turns" => {
            let bounds = value
                .as_array()
                .filter(|bounds| bounds.len() == 2)
                .ok_or_else(|| {
                    bad_selector("turns takes [start, end] or [start, null]".to_string())
                })?;
            let start = positive(&bounds[0], "the turns start")?;
            let end = match &bounds[1] {
                Value::Null => None,
                value => Some(positive(value, "the turns end")?),
            };
            if end.is_some_and(|end| end < start) {
                return Err(bad_selector(
                    "the turns end precedes its start; a range runs oldest to newest".to_string(),
                ));
            }
            Ok(Selector::Turns(start, end))
        }
        "last" => positive(value, "last").map(Selector::Last),
        "label" => value
            .as_str()
            .filter(|label| !label.is_empty())
            .map(|label| Selector::Label(label.to_string()))
            .ok_or_else(|| bad_selector("label takes one non-empty string".to_string())),
        _ => match value.as_bool() {
            Some(true) => Ok(Selector::End),
            _ => Err(bad_selector("at_end takes true".to_string())),
        },
    }
}

fn positive(value: &Value, what: &str) -> Result<u32, Refusal> {
    let number = value
        .as_u64()
        .filter(|number| *number >= 1)
        .ok_or_else(|| bad_selector(format!("{what} takes a positive int")))?;
    u32::try_from(number).map_err(|_| bad_selector(format!("{what} is past every turn")))
}

/// Labels name a target entry: the last write wins, and `null` clears one.
fn labels(entries: &[FileEntry]) -> BTreeMap<String, String> {
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    for entry in entries {
        let FileEntry::Label { payload, .. } = entry else {
            continue;
        };
        match &payload.label {
            Some(label) if !label.is_empty() => {
                map.retain(|_, target| target != &payload.target_id);
                map.insert(label.clone(), payload.target_id.clone());
            }
            _ => {
                map.retain(|_, target| target != &payload.target_id);
            }
        }
    }
    map
}

/// The view position of the summary the request replays, if it carries one.
///
/// A portable summary is a real message; a native archive's summary is a
/// view-only entry with no message. Either way the entry carries the accepted
/// archive row as its source, and rewriting it drops the archive it stands for,
/// so it stays out of reach.
pub(crate) fn summary_position(walk: &HistoryWalk) -> Option<usize> {
    let archive = walk.trace().archive_source?;
    walk.entries
        .iter()
        .rposition(|entry| entry.source == Some(archive))
}

fn region_of(
    walk: &HistoryWalk,
    entries: &[FileEntry],
    turns: &[u32],
    selector: &Selector,
) -> Result<Region, Refusal> {
    let addressable = newest_addressable(turns).ok_or_else(|| {
        out_of_range(
            "no turn is settled yet: the newest turn is the one being served".to_string(),
            Value::Null,
        )
    })?;
    let (first, last) = match selector {
        Selector::Turn(turn) => (*turn, *turn),
        Selector::Turns(start, end) => (*start, end.unwrap_or(addressable)),
        Selector::Last(count) => (addressable.saturating_sub(count - 1).max(1), addressable),
        Selector::Label(name) => {
            let target = labels(entries).get(name).cloned().ok_or_else(|| {
                out_of_range(
                    format!("no label named {name:?} is recorded in this session"),
                    json!({"last": 1}),
                )
            })?;
            let position = walk
                .entries
                .iter()
                .position(|entry| entry.id.as_deref() == Some(target.as_str()))
                .ok_or_else(|| {
                    out_of_range(
                        format!("the label {name:?} names a row the view no longer shows"),
                        json!({"last": 1}),
                    )
                })?;
            let turn = turns[position];
            if turn > addressable {
                return Err(out_of_range(
                    format!("the label {name:?} sits in the turn being served"),
                    json!({"turns": [1, addressable]}),
                ));
            }
            (turn, turn)
        }
        Selector::End | Selector::Largest(_) => {
            return Err(bad_selector(
                "at_end is an append point and largest is a finding; neither is a region"
                    .to_string(),
            ));
        }
    };
    if first > addressable {
        return Err(out_of_range(
            format!(
                "turn {first} is not addressable; turns 1 to {addressable} are settled and turn {} is the one being served",
                addressable + 1
            ),
            json!({"turns": [1, addressable]}),
        ));
    }
    let last = last.min(addressable);
    let start = turns
        .iter()
        .position(|turn| *turn == first)
        .ok_or_else(|| out_of_range(format!("no turn {first} is in the view"), Value::Null))?;
    let end = turns
        .iter()
        .rposition(|turn| *turn == last)
        .map(|position| position + 1)
        .ok_or_else(|| out_of_range(format!("no turn {last} is in the view"), Value::Null))?;
    Ok(Region { start, end })
}

/// Resolve one selector for an edit, turning a status finding into a refusal.
pub(crate) fn select_for_edit(
    walk: &HistoryWalk,
    entries: &[FileEntry],
    selector: &Value,
) -> Result<Option<Region>, Refusal> {
    match selector_of(selector, Method::Edit)? {
        Selector::End => Ok(None),
        Selector::Largest(count) => Err(largest_refusal(walk, count)),
        parsed => {
            let turns = turn_numbers(walk);
            region_of(walk, entries, &turns, &parsed).map(Some)
        }
    }
}

/// A status finding names turns; it is never a region.
fn largest_refusal(walk: &HistoryWalk, count: u32) -> Refusal {
    let turns = turn_numbers(walk);
    let mut ranked = ranked_entries(walk, &turns);
    ranked.truncate(count as usize);
    let refusal = bad_selector(
        "largest is a status finding, not a region; pass one of the turn selectors it reports"
            .to_string(),
    );
    match ranked.first() {
        Some((_, turn)) => refusal.fixing(json!({"turn": turn})),
        None => refusal,
    }
}

/// Settled entries carrying request weight, biggest first.
fn ranked_entries(walk: &HistoryWalk, turns: &[u32]) -> Vec<(usize, u32)> {
    let Some(addressable) = newest_addressable(turns) else {
        return Vec::new();
    };
    let mut ranked: Vec<(usize, u32)> = walk
        .entries
        .iter()
        .enumerate()
        .filter(|(position, entry)| entry.message.is_some() && turns[*position] <= addressable)
        .map(|(position, _)| (position, turns[position]))
        .collect();
    ranked.sort_by_key(|(position, _)| std::cmp::Reverse(walk.entries[*position].tokens));
    ranked
}

/// The tokens the request carries: what the walk actually sends, after a row
/// that lost a tool call to the repair is counted for what it still contributes.
#[must_use]
pub fn estimate(walk: &HistoryWalk) -> u64 {
    walk.sent_estimate()
}

/// The live view's size, as an edit receipt reports it.
#[must_use]
pub fn size(walk: &HistoryWalk) -> Value {
    json!({
        "entries": walk.entries.len(),
        "estimate": estimate(walk),
    })
}

/// How full the request is, and where its weight sits.
///
/// `estimate` counts what the request carries, so a row whose tool call the
/// repair left out is counted for its remaining text only; `hidden` and
/// `unpaired_calls` say what the view and the request do not carry, and
/// `skipped_edits` says how many edits no longer resolve against the record.
/// `largest` ranks rows by their own weight, so in a repaired session its
/// `tokens` can sum above `estimate`: the row is still there, part of it is not
/// sent.
#[must_use]
pub fn status(walk: &HistoryWalk, window: Option<u64>, used: Option<u64>) -> Value {
    let turns = turn_numbers(walk);
    let summary = summary_position(walk);
    let mut ranked = ranked_entries(walk, &turns);
    ranked.truncate(LARGEST_LIMIT);
    let largest: Vec<Value> = ranked
        .iter()
        .map(|(position, turn)| {
            json!({
                "selector": {"turn": turn},
                "tokens": walk.entries[*position].tokens,
                "preview": preview(&walk.entries[*position], Some(*position) == summary),
            })
        })
        .collect();
    let hidden_estimate: u64 = walk
        .hidden
        .iter()
        .filter(|entry| entry.message.is_some())
        .map(|entry| entry.tokens)
        .sum();
    json!({
        "ok": true,
        "used": used,
        "window": window,
        "estimate": estimate(walk),
        "messages": walk.message_count(),
        "hidden": walk.hidden.len(),
        "hidden_estimate": hidden_estimate,
        "unpaired_calls": walk.unpaired_calls(),
        "skipped_edits": walk.skipped_edits,
        "largest": largest,
    })
}

fn preview(entry: &HistoryEntry, summary: bool) -> String {
    let flat = entry.text.split_whitespace().collect::<Vec<_>>().join(" ");
    let flat = flat.chars().take(PREVIEW_LIMIT).collect::<String>();
    let kind = if summary {
        "summary"
    } else {
        entry.role.as_str()
    };
    format!("{kind} \u{00b7} {flat}")
}

/// The exact text of one region, one item per turn.
///
/// # Errors
///
/// Returns a refusal for a selector outside the settled turns, a key this call
/// does not take, or a status finding.
pub fn read(walk: &HistoryWalk, entries: &[FileEntry], selector: &Value) -> Result<Value, Refusal> {
    if selector.get("text").is_some() {
        return Err(bad_selector(format!(
            "read does not take text; its selector keys are {}",
            Method::Read.keys()
        )));
    }
    match selector_of(selector, Method::Read)? {
        Selector::End => Err(bad_selector(
            "read names a region; at_end is an edit selector".to_string(),
        )),
        Selector::Largest(count) => Err(largest_refusal(walk, count)),
        parsed => read_region(walk, entries, &parsed),
    }
}

fn read_region(
    walk: &HistoryWalk,
    entries: &[FileEntry],
    parsed: &Selector,
) -> Result<Value, Refusal> {
    let turns = turn_numbers(walk);
    let region = region_of(walk, entries, &turns, parsed)?;
    let mut items: Vec<Value> = Vec::new();
    let mut tokens = 0u64;
    let mut chars = 0usize;
    let mut truncated = false;
    let mut position = region.start;
    while position < region.end {
        let turn = turns[position];
        let mut text = String::new();
        let mut item_tokens = 0u64;
        let mut first = true;
        while position < region.end && turns[position] == turn {
            let entry = &walk.entries[position];
            let separator = usize::from(!first) * 2;
            let mut piece = entry.text.clone();
            let mut cut = false;
            if chars + separator + piece.chars().count() > READ_CHAR_LIMIT {
                let room = READ_CHAR_LIMIT.saturating_sub(chars + separator);
                piece = piece.chars().take(room).collect();
                cut = true;
            }
            if !first {
                text.push_str("\n\n");
                chars += separator;
            }
            chars += piece.chars().count();
            item_tokens += if cut {
                (piece.chars().count() as u64).div_ceil(4)
            } else {
                entry.tokens
            };
            text.push_str(&piece);
            first = false;
            position += 1;
            if cut {
                truncated = true;
                break;
            }
        }
        tokens += item_tokens;
        if !text.is_empty() || item_tokens > 0 {
            items.push(json!({
                "selector": {"turn": turn},
                "text": text,
                "tokens": item_tokens,
            }));
        }
        if truncated {
            break;
        }
    }
    if position < region.end {
        truncated = true;
    }
    Ok(json!({
        "ok": true,
        "turns": items,
        "tokens": tokens,
        "truncated": truncated,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::collapse;
    use crate::session::{parse_session_entries, walk_history};

    fn header() -> String {
        r#"{"type":"session","id":"s","timestamp":"2024-01-01T00:00:00.000Z","cwd":"/w","version":3}"#.to_string()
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

    fn label_row(id: &str, parent: &str, target: &str, label: Option<&str>) -> String {
        let label = match label {
            Some(label) => format!("\"{label}\""),
            None => "null".to_string(),
        };
        format!(
            r#"{{"type":"label","id":"{id}","parentId":"{parent}","timestamp":"2024-01-01T00:00:03.000Z","targetId":"{target}","label":{label}}}"#
        )
    }

    fn view(lines: &[String]) -> (Vec<FileEntry>, HistoryWalk) {
        let entries = parse_session_entries(&lines.join("\n"));
        let walk = walk_history(&entries, None);
        (entries, walk)
    }

    /// A view of `turns` user turns, each one row; the last one is being served.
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

    /// The same view with real weight in every turn, so a rewrite can gain.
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

    fn turn(item: &Value) -> u32 {
        item["selector"]["turn"].as_u64().expect("a turn selector") as u32
    }

    #[test]
    fn read_names_one_item_per_turn_and_refuses_the_newest_turn() {
        let (entries, walk) = chain(3);
        let one = read(&walk, &entries, &json!({"turn": 1})).unwrap();
        assert_eq!(one["turns"].as_array().unwrap().len(), 1);
        assert_eq!(one["turns"][0]["text"], "m0");
        assert!(one["turns"][0]["tokens"].as_u64().unwrap() > 0);
        assert_eq!(one["truncated"], false);

        let span = read(&walk, &entries, &json!({"turns": [1, 2]})).unwrap();
        assert_eq!(
            span["turns"]
                .as_array()
                .unwrap()
                .iter()
                .map(turn)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(
            span["tokens"].as_u64().unwrap(),
            one["tokens"].as_u64().unwrap() * 2
        );

        let newest = refusal(read(&walk, &entries, &json!({"turn": 3})));
        assert_eq!(newest.kind, "out-of-range");
        assert_eq!(newest.fix, Some(json!({"turns": [1, 2]})));
        assert!(
            newest.message.contains("being served"),
            "{}",
            newest.message
        );
    }

    #[test]
    fn read_refuses_the_keys_it_does_not_take() {
        let (entries, walk) = chain(3);
        let append = refusal(read(&walk, &entries, &json!({"at_end": true})));
        assert_eq!(append.kind, "bad-selector");
        assert!(append.message.contains("at_end"), "{}", append.message);

        let text = refusal(read(&walk, &entries, &json!({"turn": 1, "text": "x"})));
        assert_eq!(text.kind, "bad-selector");
        assert!(text.message.contains("text"), "{}", text.message);

        let unknown = refusal(read(&walk, &entries, &json!({"span": 2})));
        assert_eq!(unknown.kind, "bad-selector");
        assert!(!unknown.message.contains("at_end"), "{}", unknown.message);

        let weighted = view(&[
            header(),
            user_row("u0", "", "small"),
            user_row("u1", "u0", &"y".repeat(400)),
            user_row("u2", "u1", "newest"),
        ]);
        let largest = refusal(read(&weighted.1, &weighted.0, &json!({"largest": 2})));
        assert_eq!(largest.kind, "bad-selector");
        assert_eq!(
            largest.fix,
            Some(json!({"turn": 2})),
            "the biggest settled turn"
        );
    }

    #[test]
    fn one_selector_key_and_no_coercion() {
        let (entries, walk) = chain(4);
        for selector in [
            json!({}),
            json!({"turn": 1, "last": 1}),
            json!({"turrn": 1}),
            json!({"turn": true}),
            json!({"turn": "1"}),
            json!({"turn": 0}),
            json!({"turns": [3, 2]}),
            json!({"turns": [1]}),
            json!({"last": 1.5}),
            json!(12),
        ] {
            let refusal = refusal(read(&walk, &entries, &selector));
            assert_eq!(
                refusal.kind, "bad-selector",
                "{selector} should be a bad selector, got {:?}",
                refusal.kind
            );
        }
        let two = refusal(read(&walk, &entries, &json!({"turn": 1, "last": 1})));
        assert!(two.message.contains("exactly one"), "{}", two.message);
        let unknown = refusal(read(&walk, &entries, &json!({"turrn": 1})));
        assert!(unknown.message.contains("turrn"), "{}", unknown.message);
    }

    #[test]
    fn last_and_a_null_end_count_from_the_newest_settled_turn() {
        let (entries, walk) = chain(5);
        let last = read(&walk, &entries, &json!({"last": 2})).unwrap();
        assert_eq!(
            last["turns"]
                .as_array()
                .unwrap()
                .iter()
                .map(turn)
                .collect::<Vec<_>>(),
            vec![3, 4]
        );
        let over = read(&walk, &entries, &json!({"last": 99})).unwrap();
        assert_eq!(over["turns"].as_array().unwrap().len(), 4);
        let tail = read(&walk, &entries, &json!({"turns": [3, null]})).unwrap();
        assert_eq!(
            tail["turns"]
                .as_array()
                .unwrap()
                .iter()
                .map(turn)
                .collect::<Vec<_>>(),
            vec![3, 4]
        );
    }

    #[test]
    fn a_label_names_its_turn_and_a_cleared_label_names_nothing() {
        let mut lines = vec![header()];
        lines.push(user_row("u0", "", "one"));
        lines.push(user_row("u1", "u0", "two"));
        lines.push(label_row("l0", "u1", "u0", Some("checkpoint")));
        lines.push(user_row("u2", "l0", "three"));
        let (entries, walk) = view(&lines);
        let read_labelled = read(&walk, &entries, &json!({"label": "checkpoint"})).unwrap();
        assert_eq!(turn(&read_labelled["turns"][0]), 1);

        let missing = refusal(read(&walk, &entries, &json!({"label": "nope"})));
        assert_eq!(missing.kind, "out-of-range");

        let mut cleared = lines.clone();
        cleared.push(label_row("l1", "u2", "u0", None));
        let (entries, walk) = view(&cleared);
        let cleared = refusal(read(&walk, &entries, &json!({"label": "checkpoint"})));
        assert_eq!(cleared.kind, "out-of-range");
    }

    #[test]
    fn status_counts_sent_entries_and_reports_the_biggest_settled_ones() {
        let mut lines = vec![header()];
        lines.push(user_row("u0", "", &"x".repeat(4_000)));
        lines.push(user_row("u1", "u0", "small"));
        lines.push(user_row("u2", "u1", &"y".repeat(400)));
        let (entries, mut walk) = view(&lines);
        let plan = crate::session::collapse::plan(
            &walk,
            &entries,
            &json!({"at_end": true, "text": "STATE"}),
        )
        .unwrap();
        walk.apply(&plan.entry, 0).unwrap();

        let status = super::status(&walk, Some(200_000), Some(1_234));
        assert_eq!(status["ok"], true);
        assert_eq!(status["used"], 1_234);
        assert_eq!(status["window"], 200_000);
        assert_eq!(
            status["messages"],
            walk.messages().len(),
            "a caller sizing a message selector has the count the request carries"
        );
        assert_eq!(
            status["estimate"],
            walk.entries
                .iter()
                .filter(|entry| entry.message.is_some())
                .map(|entry| entry.tokens)
                .sum::<u64>(),
            "a note adds no weight"
        );
        let largest = status["largest"].as_array().unwrap();
        assert_eq!(turn(&largest[0]), 1, "the biggest settled turn first");
        assert!(
            largest.iter().all(|item| turn(item) <= 2),
            "the turn being served is never a finding"
        );

        let empty = super::status(&walk, None, None);
        assert_eq!(empty["window"], Value::Null);
        assert_eq!(empty["used"], Value::Null);
    }

    #[test]
    fn status_reports_what_the_view_does_not_send() {
        let (entries, mut walk) = padded(4);
        let plan = crate::session::collapse::plan(&walk, &entries, &json!({"turn": 2})).unwrap();
        walk.apply(&plan.entry, 0).unwrap();
        let status = status(&walk, Some(1000), Some(500));
        assert_eq!(status["hidden"], 1);
        assert!(status["hidden_estimate"].as_u64().unwrap() > 0);
        assert_eq!(status["unpaired_calls"], 0);
        assert_eq!(status["skipped_edits"], 0);
    }

    #[test]
    fn an_edit_never_takes_a_search_query() {
        let (entries, walk) = chain(3);
        let edit = refusal(collapse::plan(&walk, &entries, &json!({"query": "x"})));
        assert_eq!(edit.kind, "bad-selector");
        assert!(
            edit.message.contains("unknown selector key"),
            "{}",
            edit.message
        );
    }
}
