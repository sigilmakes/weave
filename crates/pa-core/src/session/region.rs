//! The model-facing history surface: one selector vocabulary, one reading, and
//! one write plan over [`HistoryWalk`].
//!
//! A selector is a one-key dict. `read` and `edit` share the same turn keys and
//! the same turn numbering; `read` alone searches with `query`, and `edit`
//! alone accepts `at_end` and `text`. Every refusal is a value: nothing here
//! returns `Err` for a rule the caller broke, and a refusal never touches the
//! record.

use std::collections::{BTreeMap, HashSet};

use serde_json::{json, Value};

use pa_types::session::{
    AgentMessage, ContextAnchor, ContextChange, ContextEditEntry, ContextRange, ContextRangeEnd,
    ContextRole, ContextSelector, ContextTarget, FileEntry,
};

use super::history::{result_ids, strands_row, HistoryEntry, HistoryWalk};

/// Characters of turn text one `read` call returns before it reports a cut.
pub const READ_CHAR_LIMIT: usize = 64 * 1024;

const LARGEST_LIMIT: usize = 8;
const PREVIEW_LIMIT: usize = 120;
const SEARCH_MATCH_LIMIT: usize = 20;
const SELECTOR_KEYS: [&str; 6] = ["turn", "turns", "last", "label", "at_end", "query"];
const FINDING_KEY: &str = "largest";

/// Which call is asking, so a key outside that call's set is refused by name.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Read,
    Edit,
}

impl Method {
    fn keys(self) -> &'static str {
        match self {
            Self::Read => "turn, turns, last, label, query",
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
    fn new(kind: &'static str, message: String) -> Self {
        Self {
            kind,
            message,
            fix: None,
        }
    }

    fn fixing(mut self, fix: Value) -> Self {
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

fn bad_selector(message: String) -> Refusal {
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
    Query(String),
}

struct Region {
    start: usize,
    end: usize,
    turns: (u32, u32),
}

impl Region {
    fn selector(&self) -> Value {
        if self.turns.0 == self.turns.1 {
            json!({"turn": self.turns.0})
        } else {
            json!({"turns": [self.turns.0, self.turns.1]})
        }
    }
}

/// One edit the caller asked for, resolved against the view as it stands.
pub struct Plan {
    pub entry: ContextEditEntry,
    pub action: &'static str,
    pub selector: Value,
}

/// Turn numbers for the current view: turn 1 is its oldest turn, and a user
/// role row starts the next one.
fn turn_numbers(walk: &HistoryWalk) -> Vec<u32> {
    super::history::turn_numbers(&walk.entries)
}

/// The newest turn is the one being served, so it is not addressable.
fn newest_addressable(turns: &[u32]) -> Option<u32> {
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
        "query" => value
            .as_str()
            .map(str::trim)
            .filter(|query| !query.is_empty())
            .map(|query| Selector::Query(query.to_string()))
            .ok_or_else(|| bad_selector("query must be a non-empty string".to_string())),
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
/// A portable summary is a real message and rewriting it would drop the archive
/// it stands for, so it stays out of reach. A native archive's summary is a
/// view-only entry with no message, and an edit that drops or replaces it
/// clears the archive, so leaving it addressable is how that archive is
/// cleared.
fn summary_position(walk: &HistoryWalk) -> Option<usize> {
    let archive = walk.trace().archive_source?;
    walk.entries
        .iter()
        .rposition(|entry| entry.source == Some(archive) && entry.message.is_some())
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
        Selector::End | Selector::Largest(_) | Selector::Query(_) => {
            return Err(bad_selector(
                "at_end is an append point, largest is a finding, and query is a search; none is a region"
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
    Ok(Region {
        start,
        end,
        turns: (first, last),
    })
}

/// Resolve one selector for an edit, turning a status finding into a refusal.
fn select_for_edit(
    walk: &HistoryWalk,
    entries: &[FileEntry],
    selector: &Value,
) -> Result<Option<Region>, Refusal> {
    match selector_of(selector, Method::Edit)? {
        Selector::End => Ok(None),
        Selector::Largest(count) => Err(largest_refusal(walk, count)),
        Selector::Query(_) => Err(bad_selector(format!(
            "query is a read selector; edit takes {}",
            Method::Edit.keys()
        ))),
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
/// `unpaired_calls` say what the view and the request do not carry. `largest`
/// ranks rows by their own weight, so in a repaired session its `tokens` can
/// sum above `estimate`: the row is still there, part of it is not sent.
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

/// The exact text of one region, one item per turn, or the rows a query
/// matches.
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
        Selector::Query(query) => Ok(search(walk, &query)),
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

/// The rows the request carries whose text contains `query`, up to
/// [`SEARCH_MATCH_LIMIT`] of them.
fn search(walk: &HistoryWalk, query: &str) -> Value {
    let turns = turn_numbers(walk);
    let results = result_ids(&walk.entries);
    let mut count = 0usize;
    let mut matches: Vec<Value> = Vec::new();
    for (position, entry) in walk.entries.iter().enumerate() {
        if entry.message.is_none() {
            continue;
        }
        if let Some(AgentMessage::Assistant(assistant)) = entry.message.as_ref() {
            if strands_row(assistant, &results) {
                continue;
            }
        }
        let Some(hit) = find_hit(&entry.text, query) else {
            continue;
        };
        count += 1;
        if matches.len() == SEARCH_MATCH_LIMIT {
            continue;
        }
        matches.push(json!({
            "turn": turns[position],
            "role": entry.role.as_str(),
            "preview": snippet(&entry.text, hit, query.chars().count()),
            "tokens": entry.tokens,
        }));
    }
    json!({
        "ok": true,
        "matches": matches,
        "count": count,
        "truncated": count > SEARCH_MATCH_LIMIT,
    })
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

/// Plan the one write a call asks for, pinned to the record's own ids.
///
/// # Errors
///
/// Returns a refusal for a bad selector, an unaddressable turn, a region that
/// covers the summary the request replays, a region that separates a tool call
/// from its result, a rewrite that does not gain, an empty append, or a row
/// without a record identity.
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
        return Ok(Plan {
            entry: ContextEditEntry {
                by: "agent".to_string(),
                changes: vec![ContextChange::Insert {
                    text: text.to_string(),
                    role: ContextRole::Notes,
                    after: ContextAnchor::Position(-1),
                }],
                note: None,
            },
            action: "appended",
            selector: json!({"at_end": true}),
        });
    };
    let turns = turn_numbers(walk);
    if let Some(summary) = summary_position(walk) {
        if (region.start..region.end).contains(&summary) {
            let after = turns[summary] + 1;
            let refusal = Refusal::new(
                "covers-summary",
                "the region covers the compaction summary the request replays; rewriting it would drop the archive it stands for".to_string(),
            );
            let addressable = newest_addressable(&turns);
            return Err(match addressable {
                Some(addressable) if after <= addressable => {
                    refusal.fixing(json!({"turns": [after, addressable]}))
                }
                _ => refusal,
            });
        }
    }
    check_pairing(walk, &region, &turns)?;
    let changes = if text.is_empty() {
        vec![ContextChange::Drop {
            at: drop_target(walk, &region, region.start),
        }]
    } else {
        let region_tokens: u64 = walk.entries[region.start..region.end]
            .iter()
            .map(|entry| entry.tokens)
            .sum();
        let replacement_tokens = (text.chars().count() as u64).div_ceil(4);
        if replacement_tokens >= region_tokens {
            return Err(Refusal::new(
                "no-gain",
                format!(
                    "the replacement is not smaller than the region: {replacement_tokens} tokens for {region_tokens}; a rewrite must free more than it adds"
                ),
            ));
        }
        if region.start == 0 {
            let mut changes = vec![ContextChange::Replace {
                at: pin(&walk.entries[0], 0),
                text: text.to_string(),
            }];
            if region.end > 1 {
                changes.push(ContextChange::Drop {
                    at: drop_target(walk, &region, 1),
                });
            }
            changes
        } else {
            vec![
                ContextChange::Drop {
                    at: drop_target(walk, &region, region.start),
                },
                ContextChange::Insert {
                    text: text.to_string(),
                    role: ContextRole::User,
                    after: anchor(&walk.entries[region.start - 1], region.start - 1),
                },
            ]
        }
    };
    let action = if text.is_empty() {
        "dropped"
    } else {
        "replaced"
    };
    Ok(Plan {
        entry: ContextEditEntry {
            by: "agent".to_string(),
            changes,
            note: None,
        },
        action,
        selector: region.selector(),
    })
}

/// A tool call and its result must leave the view together, in either order.
fn check_pairing(walk: &HistoryWalk, region: &Region, turns: &[u32]) -> Result<(), Refusal> {
    let inside = |position: usize| (region.start..region.end).contains(&position);
    let mut calls_inside: HashSet<&str> = HashSet::new();
    let mut calls_outside: Vec<(&str, u32)> = Vec::new();
    for (position, entry) in walk.entries.iter().enumerate() {
        let Some(AgentMessage::Assistant(assistant)) = &entry.message else {
            continue;
        };
        for block in &assistant.content {
            let pa_types::ai::AssistantContentBlock::ToolCall(call) = block else {
                continue;
            };
            if inside(position) {
                calls_inside.insert(call.id.as_str());
            } else {
                calls_outside.push((call.id.as_str(), turns[position]));
            }
        }
    }
    let mut widened_end = region.turns.1;
    let mut widened_start = region.turns.0;
    for (position, entry) in walk.entries.iter().enumerate() {
        let Some(AgentMessage::ToolResult(result)) = &entry.message else {
            continue;
        };
        if !inside(position) {
            if calls_inside.contains(result.tool_call_id.as_str()) {
                widened_end = widened_end.max(turns[position]);
            }
            continue;
        }
        if let Some((_, call_turn)) = calls_outside
            .iter()
            .find(|(id, _)| *id == result.tool_call_id.as_str())
        {
            widened_start = widened_start.min(*call_turn);
        }
    }
    if widened_start == region.turns.0 && widened_end == region.turns.1 {
        return Ok(());
    }
    let refusal = Refusal::new(
        "pairing",
        "the region separates a tool call from its result; one side would survive without the other and the provider would refuse every later request".to_string(),
    );
    match newest_addressable(turns) {
        Some(addressable) if widened_end <= addressable => {
            let selector = if widened_start == widened_end {
                json!({"turn": widened_start})
            } else {
                json!({"turns": [widened_start, widened_end]})
            };
            Err(refusal.fixing(selector))
        }
        _ => Err(refusal),
    }
}

fn drop_target(walk: &HistoryWalk, region: &Region, from: usize) -> ContextTarget {
    ContextTarget::Range(ContextRange {
        start: range_end(&walk.entries[from], from),
        end: match walk.entries.get(region.end) {
            None => ContextRangeEnd::PathBound,
            Some(entry) => range_end(entry, region.end),
        },
    })
}

/// A row an earlier edit inserted has no record id, so it is named by position.
/// Such a row is never inside a retained or borrowed prefix, which is what
/// makes a view position as durable as an id for it.
fn pin(entry: &HistoryEntry, position: usize) -> ContextSelector {
    match entry.id.clone() {
        Some(id) => ContextSelector::EntryId(id),
        None => ContextSelector::Position(position as i64),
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

#[cfg(test)]
mod tests {
    use super::*;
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

    fn assistant_row(id: &str, parent: &str, content: &str) -> String {
        format!(
            r#"{{"type":"message","id":"{id}","parentId":"{parent}","timestamp":"2024-01-01T00:00:02.000Z","message":{{"role":"assistant","content":{content},"api":"test","provider":"faux","model":"m","usage":{{"input":1,"output":1,"cacheRead":0,"cacheWrite":0,"totalTokens":2,"cost":{{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}}}},"stopReason":"stop","timestamp":0}}}}"#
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

    fn compaction_row(id: &str, parent: &str) -> String {
        format!(
            r#"{{"type":"compaction","id":"{id}","parentId":"{parent}","timestamp":"2024-01-01T00:00:05.000Z","summary":"the story so far","firstKeptEntryId":"{parent}","tokensBefore":1234}}"#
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

        let unknown = refusal(plan(&walk, &entries, &json!({"span": 2})));
        assert!(
            unknown.message.contains("at_end"),
            "an edit refusal names the key it does take: {}",
            unknown.message
        );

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
    fn a_region_is_recorded_as_ids_not_positions() {
        let (entries, walk) = padded(5);
        let plan = plan(&walk, &entries, &json!({"turns": [2, 3], "text": "tiny"})).unwrap();
        assert_eq!(plan.action, "replaced");
        assert_eq!(plan.selector, json!({"turns": [2, 3]}));
        let drop = &plan.entry.changes[0];
        let insert = &plan.entry.changes[1];
        assert!(
            matches!(
                drop,
                ContextChange::Drop {
                    at: ContextTarget::Range(ContextRange {
                        start: ContextRangeEnd::EntryId(start),
                        end: ContextRangeEnd::EntryId(end),
                    })
                } if start == "u1" && end == "u3"
            ),
            "{drop:?}"
        );
        assert!(
            matches!(
                insert,
                ContextChange::Insert {
                    after: ContextAnchor::EntryId(anchor),
                    role: ContextRole::User,
                    ..
                } if anchor == "u0"
            ),
            "{insert:?}"
        );
    }

    #[test]
    fn a_drop_keeps_the_view_smaller_and_never_names_a_position() {
        let (entries, mut walk) = padded(4);
        let before = size(&walk);
        let plan = plan(&walk, &entries, &json!({"turn": 2})).unwrap();
        assert_eq!(plan.action, "dropped");
        let counts = walk.apply(&plan.entry, 0).unwrap();
        assert_eq!(counts.counts.dropped, 1);
        assert_eq!(walk.entries.len(), 3);
        let after = size(&walk);
        assert_eq!(after["entries"], 3);
        assert!(after["estimate"].as_u64() < before["estimate"].as_u64());
    }

    #[test]
    fn the_first_turn_is_replaced_so_no_rows_are_misplaced() {
        let (entries, mut walk) = padded(4);
        let plan = plan(&walk, &entries, &json!({"turn": 1, "text": "tiny"})).unwrap();
        assert_eq!(plan.action, "replaced");
        assert!(matches!(
            plan.entry.changes[0],
            ContextChange::Replace {
                at: ContextSelector::EntryId(ref id),
                ..
            } if id == "u0"
        ));
        walk.apply(&plan.entry, 0).unwrap();
        assert_eq!(walk.entries[0].text, "tiny");
        assert!(walk.entries[1].text.starts_with("m1"));
    }

    #[test]
    fn at_end_appends_a_note_the_request_never_carries() {
        let (entries, mut walk) = padded(4);
        let sent = walk.messages().len();
        let plan = plan(
            &walk,
            &entries,
            &json!({"at_end": true, "text": "STATE: x"}),
        )
        .unwrap();
        assert_eq!(plan.action, "appended");
        assert_eq!(plan.selector, json!({"at_end": true}));
        walk.apply(&plan.entry, 0).unwrap();
        assert_eq!(walk.entries.len(), 5);
        assert_eq!(walk.entries[4].role, ContextRole::Notes);
        assert_eq!(walk.messages().len(), sent, "a note is never sent");
    }

    #[test]
    fn an_empty_append_and_a_rewrite_that_adds_both_refuse() {
        let (entries, walk) = padded(4);
        let empty = refusal(plan(&walk, &entries, &json!({"at_end": true})));
        assert_eq!(empty.kind, "empty-edit");

        let text = "x".repeat(4_000);
        let gain = refusal(plan(&walk, &entries, &json!({"turn": 1, "text": text})));
        assert_eq!(gain.kind, "no-gain");
        assert!(gain.message.contains("tokens"), "{}", gain.message);
    }

    #[test]
    fn a_region_covering_the_compaction_summary_refuses_with_a_usable_fix() {
        let lines = vec![
            header(),
            user_row("u0", "", "old"),
            user_row("u1", "u0", "kept"),
            compaction_row("c0", "u1"),
            user_row("u2", "c0", "after"),
        ];
        let (entries, walk) = view(&lines);
        let covered = refusal(plan(&walk, &entries, &json!({"turns": [1, 2]})));
        assert_eq!(covered.kind, "covers-summary");
        let fix = covered.fix.expect("a fix");
        assert_eq!(fix, json!({"turns": [2, 2]}));
        let plan = plan(&walk, &entries, &json!({"turns": [2, 2]})).expect("the fix works");
        assert_eq!(plan.action, "dropped");
    }

    #[test]
    fn a_region_that_strands_a_tool_result_refuses_with_a_wider_region() {
        let call = r#"[{"type":"toolCall","id":"call-1","name":"bash","arguments":{}}]"#;
        let result = r#"{"role":"toolResult","toolCallId":"call-1","toolName":"bash","content":[{"type":"text","text":"done"}],"isError":false,"timestamp":4}"#;
        let lines = vec![
            header(),
            user_row("u0", "", "run it"),
            assistant_row("a0", "u0", call),
            user_row("u1", "a0", "next"),
            row("t0", "u1", result),
            user_row("u2", "t0", "after"),
        ];
        let (entries, walk) = view(&lines);
        let stranded = refusal(plan(&walk, &entries, &json!({"turn": 1})));
        assert_eq!(stranded.kind, "pairing");
        assert_eq!(stranded.fix, Some(json!({"turns": [1, 2]})));
        let fix = stranded.fix.unwrap();
        let plan = plan(&walk, &entries, &fix).expect("the widened region works");
        assert_eq!(plan.action, "dropped");
    }

    #[test]
    fn status_counts_sent_entries_and_reports_the_biggest_settled_ones() {
        let mut lines = vec![header()];
        lines.push(user_row("u0", "", &"x".repeat(4_000)));
        lines.push(user_row("u1", "u0", "small"));
        lines.push(user_row("u2", "u1", &"y".repeat(400)));
        let (entries, mut walk) = view(&lines);
        let plan = plan(&walk, &entries, &json!({"at_end": true, "text": "STATE"})).unwrap();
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
    fn a_refusal_leaves_the_view_untouched_and_the_next_call_works() {
        let (entries, mut walk) = padded(4);
        let texts: Vec<String> = walk
            .entries
            .iter()
            .map(|entry| entry.text.clone())
            .collect();
        let refusal = plan(
            &walk,
            &entries,
            &json!({"turn": 2, "text": "z".repeat(2_000)}),
        )
        .err()
        .expect("no gain");
        assert_eq!(refusal.kind, "no-gain");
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
    fn a_replaced_turn_is_named_by_position_and_rewritten_again() {
        let (entries, mut walk) = padded(4);
        let first = plan(
            &walk,
            &entries,
            &json!({"turn": 2, "text": "a".repeat(120)}),
        )
        .unwrap();
        walk.apply(&first.entry, 0).unwrap();
        assert!(
            walk.entries[1].id.is_none(),
            "the row is inserted, not recorded"
        );

        let again = plan(&walk, &entries, &json!({"turn": 2, "text": "b".repeat(40)})).unwrap();
        assert_eq!(again.action, "replaced");
        assert!(
            matches!(
                again.entry.changes[0],
                ContextChange::Drop {
                    at: ContextTarget::Range(ContextRange {
                        start: ContextRangeEnd::Position(1),
                        end: ContextRangeEnd::EntryId(ref id),
                    }),
                } if id == "u2"
            ),
            "{:?}",
            again.entry.changes
        );
        walk.apply(&again.entry, 0).unwrap();
        assert_eq!(walk.entries[1].text, "b".repeat(40));
        assert_eq!(walk.entries.len(), 4);
    }

    #[test]
    fn a_replaced_turn_can_be_covered_by_a_span_drop() {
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
        assert!(
            matches!(
                span.entry.changes[0],
                ContextChange::Drop {
                    at: ContextTarget::Range(ContextRange {
                        start: ContextRangeEnd::Position(1),
                        ..
                    }),
                }
            ),
            "{:?}",
            span.entry.changes
        );
        walk.apply(&span.entry, 0).unwrap();
        assert_eq!(walk.entries.len(), 2);
        assert_eq!(walk.entries[0].text, format!("m0{}", "x".repeat(200)));
        assert_eq!(walk.entries[1].text, format!("m3{}", "x".repeat(200)));
        assert_eq!(
            walk.hidden.len(),
            3,
            "the replaced row and both dropped rows"
        );
    }

    #[test]
    fn status_reports_what_the_view_does_not_send() {
        let (entries, mut walk) = padded(4);
        let plan = plan(&walk, &entries, &json!({"turn": 2})).unwrap();
        walk.apply(&plan.entry, 0).unwrap();
        let status = status(&walk, Some(1000), Some(500));
        assert_eq!(status["hidden"], 1);
        assert!(status["hidden_estimate"].as_u64().unwrap() > 0);
        assert_eq!(status["unpaired_calls"], 0);
    }
    fn lines_of(texts: &[&str]) -> Vec<String> {
        let mut lines = vec![header()];
        for (index, text) in texts.iter().enumerate() {
            let parent = if index == 0 {
                String::new()
            } else {
                format!("u{}", index - 1)
            };
            lines.push(user_row(&format!("u{index}"), &parent, text));
        }
        lines
    }

    #[test]
    fn a_query_matches_every_row_whatever_its_case() {
        let lines = lines_of(&[
            "The Llama-Swap proxy serves the fleet",
            "nothing here",
            "llama-swap again",
        ]);
        let (entries, walk) = view(&lines);
        let found = read(&walk, &entries, &json!({"query": "LLAMA-swap"})).unwrap();
        assert_eq!(found["ok"], true);
        assert_eq!(found["count"], 2);
        assert_eq!(found["truncated"], false);
        let padded = read(&walk, &entries, &json!({"query": "  LLAMA-swap  "})).unwrap();
        assert_eq!(padded["count"], 2, "padding is not part of the query");
        let matches = found["matches"].as_array().unwrap();
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0]["turn"], 1);
        assert_eq!(matches[0]["role"], "user");
        assert!(matches[0]["tokens"].as_u64().unwrap() > 0);
        assert!(
            matches[0]["preview"]
                .as_str()
                .unwrap()
                .contains("Llama-Swap"),
            "{}",
            matches[0]["preview"]
        );
        assert_eq!(matches[1]["turn"], 3);
        assert_eq!(matches[1]["preview"], "llama-swap again");

        let padded = read(&walk, &entries, &json!({"query": "  LLAMA-SWAP  "})).unwrap();
        assert_eq!(padded["count"], 2, "surrounding whitespace is ignored");
    }

    #[test]
    fn a_query_searches_only_the_rows_the_request_carries() {
        let (entries, mut walk) = view(&lines_of(&["needle in a turn", "plain", "plain again"]));
        let note = plan(
            &walk,
            &entries,
            &json!({"at_end": true, "text": "needle in a note"}),
        )
        .unwrap();
        walk.apply(&note.entry, 0).unwrap();
        let found = read(&walk, &entries, &json!({"query": "needle"})).unwrap();
        assert_eq!(found["count"], 1, "a note is never searched");

        let drop = plan(&walk, &entries, &json!({"turn": 1})).unwrap();
        walk.apply(&drop.entry, 0).unwrap();
        let gone = read(&walk, &entries, &json!({"query": "needle"})).unwrap();
        assert_eq!(gone["count"], 0, "a dropped row is not searched");
        assert_eq!(gone["matches"], json!([]));
        assert_eq!(gone["truncated"], false);
    }

    #[test]
    fn a_query_skips_an_assistant_row_the_request_does_not_send() {
        let mut lines = vec![header()];
        lines.push(user_row("u0", "", "run it"));
        lines.push(assistant_row(
            "a0",
            "u0",
            r#"[{"type":"toolCall","id":"call-1","name":"bash","arguments":{}}]"#,
        ));
        lines.push(user_row("u1", "a0", "later"));
        let (entries, walk) = view(&lines);
        let status = status(&walk, Some(1000), Some(500));
        assert_eq!(status["messages"], 2);
        assert_eq!(status["unpaired_calls"], 1);
        let found = read(&walk, &entries, &json!({"query": "tool call"})).unwrap();
        assert_eq!(
            found["count"], 0,
            "an assistant row the request drops is not searched"
        );
        assert_eq!(found["matches"], json!([]));
    }

    #[test]
    fn a_query_finds_text_an_edit_inserted() {
        let (entries, mut walk) = padded(4);
        let plan = plan(
            &walk,
            &entries,
            &json!({"turn": 2, "text": "review: 28 frames"}),
        )
        .unwrap();
        walk.apply(&plan.entry, 0).unwrap();
        let found = read(&walk, &entries, &json!({"query": "28 FRAMES"})).unwrap();
        assert_eq!(found["count"], 1);
        assert_eq!(found["matches"][0]["turn"], 2);
        assert_eq!(found["matches"][0]["role"], "user");
    }

    #[test]
    fn an_empty_query_refuses_by_name_and_an_edit_never_searches() {
        let (entries, walk) = chain(3);
        for query in ["", "   ", "\n\t"] {
            let refusal = refusal(read(&walk, &entries, &json!({"query": query})));
            assert_eq!(refusal.kind, "bad-selector");
            assert_eq!(refusal.message, "query must be a non-empty string");
        }
        let not_a_string = refusal(read(&walk, &entries, &json!({"query": 12})));
        assert_eq!(not_a_string.kind, "bad-selector");
        let two = refusal(read(&walk, &entries, &json!({"query": "x", "turn": 1})));
        assert!(two.message.contains("exactly one"), "{}", two.message);
        let edit = refusal(plan(&walk, &entries, &json!({"query": "x"})));
        assert_eq!(edit.kind, "bad-selector");
        assert!(
            edit.message.contains("query is a read selector"),
            "{}",
            edit.message
        );
    }

    #[test]
    fn a_query_caps_its_matches_and_reports_how_many_it_found() {
        let texts: Vec<String> = (0..25).map(|index| format!("match {index}")).collect();
        let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
        let (entries, walk) = view(&lines_of(&refs));
        let found = read(&walk, &entries, &json!({"query": "match"})).unwrap();
        assert_eq!(
            found["matches"].as_array().unwrap().len(),
            SEARCH_MATCH_LIMIT
        );
        assert_eq!(found["count"], 25);
        assert_eq!(found["truncated"], true);

        let texts: Vec<String> = (0..SEARCH_MATCH_LIMIT)
            .map(|index| format!("hit {index}"))
            .collect();
        let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
        let (entries, walk) = view(&lines_of(&refs));
        let exact = read(&walk, &entries, &json!({"query": "hit"})).unwrap();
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
        let (entries, walk) = view(&lines_of(&[&body, "tail"]));
        let found = read(&walk, &entries, &json!({"query": "NEEDLE"})).unwrap();
        let preview = found["matches"][0]["preview"].as_str().unwrap();
        assert!(preview.chars().count() <= PREVIEW_LIMIT, "{preview}");
        assert!(preview.contains("needle"), "{preview}");
        assert!(
            preview.starts_with('\u{2026}') && preview.ends_with('\u{2026}'),
            "both sides are cut: {preview}"
        );

        let short = view(&lines_of(&["needle only"]));
        let short = read(&short.1, &short.0, &json!({"query": "needle"})).unwrap();
        assert_eq!(short["matches"][0]["preview"], "needle only");
        assert_eq!(short["count"], 1);
    }
    #[test]
    fn a_query_skips_a_row_the_request_never_sends() {
        let call = r#"[{"type":"toolCall","id":"call-1","name":"bash","arguments":{}}]"#;
        let lines = vec![
            header(),
            user_row("u0", "", "before"),
            assistant_row("a0", "u0", call),
            user_row("u1", "a0", "after"),
        ];
        let (entries, walk) = view(&lines);
        assert_eq!(walk.unpaired_calls(), 1);
        let found = read(&walk, &entries, &json!({"query": "bash"})).unwrap();
        assert_eq!(
            found["count"], 0,
            "a row carrying only unpaired calls is not sent, so it is not searched"
        );
        assert_eq!(found["matches"], json!([]));
    }
}
