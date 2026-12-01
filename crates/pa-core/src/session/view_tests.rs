use serde_json::{json, Map};

use pa_types::session::{
    ContextChange, ContextEditEntry, ContextEditPatch, ContextPlacement, ContextSelector,
    ContextTarget, CustomEntry, EntryBase, FileEntry,
};
use pa_types::session_view::{EntryRef, InputRow, Place, TouchKind};

use super::super::history::walk_history;
use super::{from_log, rows_without_header};

const TS: &str = "2024-01-01T00:00:00.000Z";

fn base(id: &str, parent: Option<&str>) -> EntryBase {
    EntryBase {
        id: Some(id.to_string()),
        parent_id: parent.map(str::to_string),
        timestamp: Some(TS.to_string()),
        rest: Map::new(),
    }
}

fn user(id: &str, parent: Option<&str>, text: &str) -> FileEntry {
    FileEntry::Message {
        message: pa_types::session::AgentMessage::User(pa_types::ai::UserMessage {
            content: pa_types::ai::UserContent::Text(text.to_string()),
            timestamp: 0,
            rest: Map::new(),
        }),
        base: base(id, parent),
    }
}

fn assistant(id: &str, parent: Option<&str>, text: &str) -> FileEntry {
    let usage = json!({
        "input": 10, "output": 5, "cacheRead": 0, "cacheWrite": 0,
        "totalTokens": 15,
        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}
    });
    FileEntry::Message {
        message: serde_json::from_value(json!({
            "role": "assistant",
            "content": [{"type": "text", "text": text}],
            "api": "test",
            "provider": "test",
            "model": "test",
            "usage": usage,
            "stopReason": "stop",
            "timestamp": 0
        }))
        .expect("assistant message"),
        base: base(id, parent),
    }
}

fn custom(id: &str, parent: Option<&str>) -> FileEntry {
    FileEntry::Custom {
        payload: CustomEntry {
            custom_type: "x".to_string(),
            data: None,
            rest: Map::new(),
        },
        base: base(id, parent),
    }
}

fn edit(id: &str, parent: &str, changes: Vec<ContextChange>) -> FileEntry {
    FileEntry::ContextEdit {
        payload: ContextEditEntry {
            by: "agent".to_string(),
            changes,
            patch: None,
            note: None,
            effect: None,
        },
        base: base(id, Some(parent)),
    }
}

fn commit(id: &str, parent: &str, patch: ContextEditPatch) -> FileEntry {
    FileEntry::ContextEdit {
        payload: ContextEditEntry {
            by: "agent".to_string(),
            changes: Vec::new(),
            patch: Some(patch),
            note: None,
            effect: None,
        },
        base: base(id, Some(parent)),
    }
}

fn drop_id(id: &str) -> ContextChange {
    ContextChange::Drop {
        at: ContextTarget::Point(ContextSelector::EntryId(id.to_string())),
    }
}

fn rows(entries: Vec<FileEntry>) -> Vec<InputRow> {
    entries.into_iter().map(InputRow::owned).collect()
}

fn project(entries: Vec<FileEntry>) -> pa_types::session_view::SessionView {
    from_log(&rows(entries), None, &[])
}

fn ids(view: &pa_types::session_view::SessionView) -> Vec<&str> {
    view.live
        .entries
        .iter()
        .filter_map(|entry| entry.id.as_deref())
        .collect()
}

#[test]
fn rows_are_one_per_input_row_in_file_order() {
    let entries = vec![
        user("u1", None, "one"),
        assistant("a1", Some("u1"), "two"),
        user("u2", Some("a1"), "three"),
    ];
    let view = project(entries);
    assert_eq!(view.rows.len(), 3);
    for (index, row) in view.rows.iter().enumerate() {
        assert_eq!(row.index, index);
    }
    assert_eq!(ids(&view), vec!["u1", "a1", "u2"]);
    for row in &view.rows {
        let Place::InView { position } = row.place else {
            panic!("row {} is not in view: {:?}", row.index, row.place);
        };
        let live = &view.live.entries[position as usize];
        assert_eq!(live.id.as_deref(), row.entry.id());
        assert_eq!(live.source, Some(row.index as u32));
    }
    assert_eq!(
        view.live.estimate,
        view.live
            .entries
            .iter()
            .map(|entry| entry.tokens)
            .sum::<u64>()
    );
    assert_eq!(
        view.live
            .entries
            .iter()
            .map(|entry| entry.turn)
            .collect::<Vec<_>>(),
        vec![1, 1, 2]
    );
}

#[test]
fn an_edit_reports_what_it_removed_and_what_the_view_became() {
    let entries = vec![
        user("u1", None, "one"),
        assistant("a1", Some("u1"), &"answer ".repeat(40)),
        user("u2", Some("a1"), "two"),
        edit("e1", "u2", vec![drop_id("a1")]),
    ];
    let view = project(entries);
    assert_eq!(view.rows[3].place, Place::Applied);
    assert_eq!(
        view.rows[1].place,
        Place::Dropped {
            by: "e1".to_string()
        }
    );
    let effect = view.rows[3].effect.as_ref().expect("effect");
    assert_eq!(effect.before.entries, 3);
    assert_eq!(effect.after.entries, 2);
    assert!(effect.after.estimate < effect.before.estimate);
    assert_eq!(effect.touched.len(), 1);
    let touch = &effect.touched[0];
    assert_eq!(touch.kind, TouchKind::Drop);
    assert_eq!(touch.reference, EntryRef::Record("a1".to_string()));
    assert_eq!(touch.turn, 1);
    assert_eq!(touch.tokens_after, 0);
    assert_eq!(ids(&view), vec!["u1", "u2"]);
    assert_eq!(
        view.live
            .entries
            .iter()
            .map(|entry| entry.turn)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
}

#[test]
fn a_replace_keeps_the_row_and_names_the_edit() {
    let entries = vec![
        user("u1", None, "one"),
        user("u2", Some("u1"), &"long text ".repeat(40)),
        edit(
            "e1",
            "u2",
            vec![ContextChange::Replace {
                at: ContextSelector::EntryId("u2".to_string()),
                text: "short".to_string(),
            }],
        ),
    ];
    let view = project(entries);
    let row = &view.rows[1];
    let Place::InView { position } = row.place else {
        panic!("replaced row left the view");
    };
    assert_eq!(position, 1);
    assert_eq!(row.replaced_by.as_deref(), Some("e1"));
    assert_eq!(view.live.entries[1].text, "short");
    let touch = &view.rows[2].effect.as_ref().unwrap().touched[0];
    assert_eq!(touch.kind, TouchKind::Replace);
    assert_eq!(
        touch.tokens_before,
        view.live.entries[1].tokens.max(touch.tokens_before)
    );
    assert!(touch.tokens_after < touch.tokens_before);
}

#[test]
fn a_stale_edit_carries_the_walks_message_and_later_edits_still_apply() {
    let entries = vec![
        user("u1", None, "one"),
        user("u2", Some("u1"), "two"),
        edit("e1", "u2", vec![drop_id("nope")]),
        edit("e2", "e1", vec![drop_id("u2")]),
    ];
    let edit_entry = match &entries[2] {
        FileEntry::ContextEdit { payload, .. } => payload.clone(),
        _ => unreachable!(),
    };
    let mut reference = walk_history(&entries, None);
    let error = reference.apply(&edit_entry, 0).unwrap_err();
    let view = project(entries);
    assert_eq!(view.rows[2].place, Place::Stale { error });
    assert_eq!(view.live.skipped_edits, 1);
    assert_eq!(view.rows[3].place, Place::Applied);
    assert_eq!(
        view.rows[1].place,
        Place::Dropped {
            by: "e2".to_string()
        }
    );
    assert_eq!(ids(&view), vec!["u1"]);
    assert_eq!(view.live.entries[0].turn, 1);
}

#[test]
fn an_uninterpretable_row_degrades_without_shifting_indices() {
    let unknown: FileEntry = serde_json::from_value(json!({
        "type": "future_edit",
        "id": "z1",
        "parentId": "u1",
        "timestamp": TS
    }))
    .expect("unknown row");
    let entries = vec![
        user("u1", None, "one"),
        unknown,
        user("u2", Some("z1"), "two"),
        edit("e1", "u2", vec![drop_id("u2")]),
    ];
    let view = project(entries);
    assert_eq!(view.rows.len(), 4);
    assert_eq!(view.rows[1].place, Place::NotSent);
    assert_eq!(ids(&view), vec!["u1"]);
    assert_eq!(view.rows[3].place, Place::Applied);
    assert_eq!(
        view.rows[2].place,
        Place::Dropped {
            by: "e1".to_string()
        }
    );
    assert_eq!(view.live.skipped_edits, 0);
}

#[test]
fn labels_last_write_wins_and_a_null_clears() {
    let label = |id: &str, parent: &str, target: &str, text: Option<&str>| FileEntry::Label {
        payload: pa_types::session::LabelEntry {
            target_id: target.to_string(),
            label: text.map(str::to_string),
        },
        base: base(id, Some(parent)),
    };
    let entries = vec![
        user("u1", None, "one"),
        assistant("a1", Some("u1"), "answer"),
        label("l1", "a1", "u1", Some("one")),
        label("l2", "l1", "u1", Some("two")),
    ];
    let view = project(entries);
    let active = view.facts.labels.get("u1").expect("label");
    assert_eq!(active.text, "two");
    assert_eq!(active.by, "l2");
    assert_eq!(view.rows[0].label.as_ref().unwrap().text, "two");
    assert_eq!(view.rows[2].place, Place::NotSent);

    let entries = vec![
        user("u1", None, "one"),
        assistant("a1", Some("u1"), "answer"),
        label("l1", "a1", "u1", Some("one")),
        label("l2", "l1", "u1", Some("two")),
        label("l3", "l2", "u1", None),
    ];
    let view = project(entries);
    assert!(!view.facts.labels.contains_key("u1"));
    assert!(view.rows[0].label.is_none());
}

#[test]
fn depth_children_orphans_self_parents_and_cycles_terminate() {
    let entries = vec![
        custom("a", None),
        custom("b", Some("a")),
        custom("c", Some("a")),
        custom("orphan", Some("missing")),
        custom("self", Some("self")),
    ];
    let view = project(entries);
    assert_eq!(
        view.rows.iter().map(|row| row.depth).collect::<Vec<_>>(),
        vec![0, 1, 1, 0, 0]
    );
    assert_eq!(view.rows[0].children, 2);
    assert_eq!(view.rows[4].children, 0);

    let entries = vec![
        custom("a", Some("b")),
        custom("b", Some("a")),
        custom("r", None),
    ];
    let view = project(entries);
    assert_eq!(
        view.rows.iter().map(|row| row.depth).collect::<Vec<_>>(),
        vec![0, 0, 0]
    );
    assert_eq!(view.rows[2].children, 0);
}

#[test]
fn duplicate_ids_attach_to_the_last_occurrence() {
    let entries = vec![custom("x", None), custom("x", None), custom("y", Some("x"))];
    let view = project(entries);
    assert_eq!(view.rows[0].children, 0);
    assert_eq!(view.rows[1].children, 1);
    assert_eq!(view.rows[2].depth, 1);
}

#[test]
fn a_twenty_thousand_row_chain_projects_without_recursion() {
    let depth = 20_000;
    let mut entries = Vec::with_capacity(depth);
    let mut parent: Option<String> = None;
    for step in 0..depth {
        let id = format!("n{step}");
        entries.push(custom(&id, parent.as_deref()));
        parent = Some(id);
    }
    let view = project(entries);
    assert_eq!(view.rows.len(), depth);
    assert_eq!(view.rows[depth - 1].depth as usize, depth - 1);
    assert_eq!(view.rows[depth - 1].children, 0);
}

#[test]
fn drift_delta_is_negative_above_the_anchor_and_anchor_loss_is_reported() {
    let entries = vec![
        user("u1", None, &"first ".repeat(20)),
        assistant("a1", Some("u1"), "answer"),
        user("u2", Some("a1"), "two"),
        assistant("a2", Some("u2"), "answer"),
        edit("e1", "a2", vec![drop_id("u1")]),
        edit("e2", "e1", vec![drop_id("a2")]),
    ];
    let without_anchor_drop = project(entries[..5].to_vec());
    assert!(without_anchor_drop.live.drift.tokens < 0);
    let view = project(entries);
    let first = view.rows[4].effect.as_ref().expect("first effect");
    assert!(first.drift_delta < 0, "drop above the anchor reduces drift");
    assert!(!first.anchor_lost);
    let second = view.rows[5].effect.as_ref().expect("second effect");
    assert!(second.anchor_lost);
    assert!(view.live.anchor_lost);
    assert_eq!(second.after.entries, 2);
}

#[test]
fn a_compaction_attributes_covered_rows_and_exposes_the_archive_row() {
    let compaction: FileEntry = serde_json::from_value(json!({
        "type": "compaction",
        "id": "c1",
        "parentId": "u2",
        "timestamp": TS,
        "summary": "summarized prefix",
        "firstKeptEntryId": "u2",
        "tokensBefore": 100
    }))
    .expect("compaction");
    let entries = vec![
        user("u1", None, "one"),
        assistant("a1", Some("u1"), "answer"),
        user("u2", Some("a1"), "two"),
        compaction,
    ];
    let view = project(entries);
    assert_eq!(
        view.rows[0].place,
        Place::Covered {
            by: "c1".to_string()
        }
    );
    assert_eq!(
        view.rows[1].place,
        Place::Covered {
            by: "c1".to_string()
        }
    );
    assert_eq!(view.rows[2].place, Place::InView { position: 1 });
    let Place::InView { position } = view.rows[3].place else {
        panic!("compaction row left the view");
    };
    assert_eq!(position, 0);
    assert_eq!(view.live.archive_row, Some(0));
    assert_eq!(
        view.live.archive,
        Some(pa_types::session_view::ArchiveKind::Portable)
    );
    assert_eq!(view.live.entries[0].id.as_deref(), Some("c1"));
}

#[test]
fn an_unknown_leaf_falls_back_to_the_last_row() {
    let entries = vec![user("u1", None, "one"), user("u2", Some("u1"), "two")];
    let view = from_log(&rows(entries), Some("missing"), &[]);
    assert_eq!(ids(&view), vec!["u1", "u2"]);
    assert_eq!(view.live.active_leaf.as_deref(), Some("u2"));
}

#[test]
fn a_malformed_context_edit_degrades_and_later_edits_still_write() {
    let malformed: FileEntry = serde_json::from_value(json!({
        "type": "context_edit",
        "id": "e1",
        "parentId": "u1",
        "timestamp": TS,
        "by": "agent",
        "changes": [{"op": "not-an-op"}]
    }))
    .expect("bad payload");
    assert!(matches!(malformed, FileEntry::Unknown { .. }));
    let entries = vec![
        user("u1", None, "one"),
        malformed,
        user("u2", Some("e1"), "two"),
        edit("e2", "u2", vec![drop_id("u2")]),
    ];
    let view = project(entries);
    assert_eq!(view.rows.len(), 4);
    assert_eq!(view.rows[1].place, Place::NotSent);
    assert_eq!(view.rows[3].place, Place::Applied);
    assert_eq!(ids(&view), vec!["u1"]);
    assert_eq!(view.live.skipped_edits, 0);
}

#[test]
fn the_active_leaf_round_trips_through_a_reprojection() {
    let entries = vec![
        user("u1", None, "one"),
        assistant("a1", Some("u1"), "answer"),
        user("u2", Some("a1"), "two"),
        edit("e1", "u2", vec![drop_id("a1")]),
    ];
    let view = project(entries.clone());
    assert_eq!(view.live.active_leaf.as_deref(), Some("e1"));
    let again = from_log(&rows(entries), Some("e1"), &[]);
    assert_eq!(again.live.active_leaf, view.live.active_leaf);
    assert_eq!(ids(&again), ids(&view));
    assert_eq!(again.rows[1].place, view.rows[1].place);
}

#[test]
fn the_live_estimate_counts_only_sent_entries() {
    let entries = vec![
        user("u1", None, "one"),
        assistant("a1", Some("u1"), "answer"),
        edit(
            "e1",
            "a1",
            vec![ContextChange::Insert {
                text: "STATE ".repeat(40),
                role: pa_types::session::ContextRole::Notes,
                after: pa_types::session::ContextAnchor::EntryId("u1".to_string()),
            }],
        ),
    ];
    let view = project(entries);
    let all: u64 = view.live.entries.iter().map(|entry| entry.tokens).sum();
    assert!(all > view.live.estimate);
    assert_eq!(
        view.live.estimate,
        view.live
            .entries
            .iter()
            .filter(|entry| entry.id.is_some())
            .map(|entry| entry.tokens)
            .sum::<u64>()
    );
}

#[test]
fn touch_turns_use_the_pre_edit_numbering() {
    let entries = vec![
        user("u1", None, "one"),
        assistant("a1", Some("u1"), "answer"),
        user("u2", Some("a1"), "two"),
        edit(
            "e1",
            "u2",
            vec![
                drop_id("a1"),
                ContextChange::Insert {
                    text: "note".to_string(),
                    role: pa_types::session::ContextRole::Notes,
                    after: pa_types::session::ContextAnchor::EntryId("u2".to_string()),
                },
            ],
        ),
    ];
    let view = project(entries);
    let touched = &view.rows[3].effect.as_ref().expect("effect").touched;
    assert_eq!(touched.len(), 2);
    assert_eq!(touched[0].kind, TouchKind::Drop);
    assert_eq!(touched[0].turn, 1);
    assert_eq!(touched[1].kind, TouchKind::Insert);
    assert_eq!(touched[1].turn, 2);
}

#[test]
fn a_header_row_is_stripped_before_projection() {
    let header: FileEntry = serde_json::from_value(json!({
        "type": "session",
        "id": "s1",
        "version": 3,
        "cwd": "/w",
        "timestamp": TS
    }))
    .expect("header");
    let entries = vec![
        header,
        user("u1", None, "one"),
        assistant("a1", Some("u1"), "answer"),
    ];
    assert_eq!(rows_without_header(&entries).len(), 2);
    let view = from_log(&rows(entries), None, &[]);
    assert_eq!(view.rows.len(), 2);
    for (index, row) in view.rows.iter().enumerate() {
        assert_eq!(row.index, index);
    }
    assert_eq!(ids(&view), vec!["u1", "a1"]);
    assert_eq!(view.rows[0].place, Place::InView { position: 0 });
}

fn tool_row(id: &str, parent: Option<&str>, call: &str, text: &str) -> FileEntry {
    FileEntry::Message {
        message: serde_json::from_value(json!({
            "role": "toolResult",
            "toolCallId": call,
            "toolName": "bash",
            "content": [{"type": "text", "text": text}],
            "isError": false,
            "timestamp": 0
        }))
        .expect("tool result message"),
        base: base(id, parent),
    }
}

fn calling_assistant(id: &str, parent: Option<&str>, text: &str, call: &str) -> FileEntry {
    let usage = json!({
        "input": 10, "output": 5, "cacheRead": 0, "cacheWrite": 0,
        "totalTokens": 15,
        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}
    });
    FileEntry::Message {
        message: serde_json::from_value(json!({
            "role": "assistant",
            "content": [
                {"type": "text", "text": text},
                {"type": "toolCall", "id": call, "name": "bash", "arguments": {}}
            ],
            "api": "test",
            "provider": "test",
            "model": "test",
            "usage": usage,
            "stopReason": "toolUse",
            "timestamp": 0
        }))
        .expect("assistant message"),
        base: base(id, parent),
    }
}

#[test]
fn the_live_estimate_agrees_with_the_request_after_a_tool_pair_repair() {
    let entries = vec![
        user("u1", None, "one"),
        // A call whose result is gone: the request leaves the block out.
        calling_assistant("a1", Some("u1"), "calling", "call-1"),
        // A result whose call is gone: the view leaves the row out.
        tool_row("t1", Some("a1"), "call-9", "orphan"),
        user("u2", Some("t1"), "two"),
    ];
    let walk = crate::session::walk_history(&entries, None);
    let view = project(entries);
    assert_eq!(walk.unpaired_calls(), 1);
    assert_eq!(walk.hidden.len(), 1, "the orphan result is not in the view");
    assert_eq!(view.live.estimate, walk.sent_estimate());
    assert_eq!(view.live.hidden, walk.hidden.len() as u32);
    assert_eq!(view.live.unpaired_calls, 1);
    let places: Vec<&Place> = view.rows.iter().map(|row| &row.place).collect();
    assert_eq!(
        places,
        vec![
            &Place::InView { position: 0 },
            &Place::InView { position: 1 },
            &Place::Unpaired,
            &Place::InView { position: 2 },
        ],
        "the orphan is named for what it is, not lumped in with bookkeeping"
    );
    assert!(
        view.live.estimate
            < view
                .live
                .entries
                .iter()
                .map(|entry| entry.tokens)
                .sum::<u64>(),
        "the reply's own text stays; the call block does not"
    );
}

/// An edit writes the row it imports before the commit that names it. A log
/// that stopped between the two still opens on the whole pre-edit context: the
/// imported row hangs off the leaf the edit started from, so its derivation
/// path is the record's own order plus that row, never a branch cut at the
/// anchor the patch composes it after.
#[test]
fn a_tail_that_lost_its_commit_keeps_the_pre_edit_context() {
    let entries = vec![
        user("u0", None, "m0"),
        user("u1", Some("u0"), "m1"),
        user("u2", Some("u1"), "m2"),
        user("c8", Some("u2"), "summary"),
    ];
    let walk = crate::session::walk_history(&entries, Some("c8"));
    assert_eq!(
        walk.entries
            .iter()
            .map(|entry| entry.id.as_deref().unwrap())
            .collect::<Vec<_>>(),
        vec!["u0", "u1", "u2", "c8"],
        "the reopen reads the record's path, not the anchor"
    );

    let mut committed = entries;
    committed.push(commit(
        "e1",
        "u2",
        ContextEditPatch {
            hide: vec!["u1".to_string()],
            place: vec![ContextPlacement {
                id: "c8".to_string(),
                after: Some("u0".to_string()),
            }],
            notes: Vec::new(),
        },
    ));
    let view = from_log(&rows(committed), Some("e1"), &[]);
    assert_eq!(
        ids(&view),
        vec!["u0", "c8", "u2"],
        "the commit's composition wins once it lands"
    );
}

/// A commit's imported row is in the view at its composed position, and the
/// rows it hides are recorded as dropped by the commit that hid them.
#[test]
fn a_commit_projects_the_imported_row_in_view_and_the_hidden_rows_by_its_id() {
    let entries = vec![
        user("u0", None, "m0"),
        user("u1", Some("u0"), "m1"),
        user("u2", Some("u1"), "m2"),
        user("c8", Some("u0"), "summary"),
        commit(
            "e1",
            "u2",
            ContextEditPatch {
                hide: vec!["u1".to_string()],
                place: vec![ContextPlacement {
                    id: "c8".to_string(),
                    after: Some("u0".to_string()),
                }],
                notes: Vec::new(),
            },
        ),
    ];
    let view = from_log(&rows(entries), Some("e1"), &[]);
    assert_eq!(ids(&view), vec!["u0", "c8", "u2"]);
    let imported = view
        .rows
        .iter()
        .find(|row| row.entry.id() == Some("c8"))
        .unwrap();
    assert_eq!(imported.place, Place::InView { position: 1 });
    assert_eq!(
        imported.view_position,
        Some(1),
        "the imported row is on the spine"
    );
    let hidden = view
        .rows
        .iter()
        .find(|row| row.entry.id() == Some("u1"))
        .unwrap();
    assert_eq!(
        hidden.place,
        Place::Dropped {
            by: "e1".to_string()
        }
    );
    let commit_row = view
        .rows
        .iter()
        .find(|row| row.entry.id() == Some("e1"))
        .unwrap();
    assert_eq!(commit_row.place, Place::Applied);
    assert_eq!(
        commit_row.view_position,
        Some(2),
        "a commit sits after the entry it imported: the placed row precedes it"
    );
    let effect = commit_row.effect.as_ref().expect("the effect it measured");
    assert_eq!(
        effect
            .touched
            .iter()
            .map(|touch| touch.kind)
            .collect::<Vec<_>>(),
        vec![TouchKind::Drop, TouchKind::Insert]
    );
}
