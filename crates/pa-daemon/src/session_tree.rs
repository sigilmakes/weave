//! Session-tree operations over the worker's session store: leaf moves
//! (`branch`/`resetLeaf`), the `branch_summary` and `label` entries, the flat
//! tree the `/tree` view reads, and the branched-file creation behind `fork`.
//! Typed-entry queries round-trip through `pa_types::session::FileEntry`.

use std::path::Path;

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};

use crate::session_store::{new_entry_id, session_file_name, SessionEntry, SessionFile};
use pa_types::session::FileEntry;
use pa_types::session_view::{InputRow, SessionView};

/// The full entry list as typed pa-types entries (wire-identical JSON
/// round-trip; unknown kinds degrade to `FileEntry::Unknown`).
#[must_use]
pub fn file_entries(store: &SessionFile) -> Vec<FileEntry> {
    store
        .entries()
        .iter()
        .filter_map(|entry| serde_json::to_value(entry).ok())
        .filter_map(|value| serde_json::from_value(value).ok())
        .collect()
}

/// Project the store's rows at its current leaf.
#[must_use]
pub fn session_view(store: &SessionFile) -> SessionView {
    let entries = pa_core::session::view::rows_without_header(&file_entries(store));
    let rows: Vec<InputRow> = entries.into_iter().map(InputRow::owned).collect();
    pa_core::session::view::from_log(&rows, store.leaf_id(), &[])
}

/// `get_session_tree`: every recorded row in file order with its active label
/// and its place in the composed view, the wire `flatNodes` shape, derived from
/// one [`SessionView`].
#[must_use]
pub fn flat_nodes(view: &SessionView) -> Vec<Value> {
    view.rows
        .iter()
        .map(|row| {
            let entry = serde_json::to_value(&row.entry).unwrap_or(Value::Null);
            let mut node = json!({
                "entry": entry,
                "place": serde_json::to_value(&row.place).unwrap_or(Value::Null),
            });
            if let Some(label) = &row.label {
                node["label"] = json!(label.text);
                node["labelTimestamp"] = json!(label.timestamp);
            }
            if let Some(position) = row.view_position {
                node["viewPosition"] = json!(position);
            }
            if let Some(replaced) = &row.replaced_by {
                node["replacedBy"] = json!(replaced);
            }
            node
        })
        .collect()
}

/// The flat tree for a store, from one projection.
#[must_use]
pub fn flat_tree(store: &SessionFile) -> Vec<Value> {
    flat_nodes(&session_view(store))
}

/// `get_user_messages_for_forking`: user messages with their text, in file order.
#[must_use]
pub fn user_messages_for_forking(store: &SessionFile) -> Vec<Value> {
    store
        .entries()
        .iter()
        .filter(|entry| entry.type_ == "message")
        .filter_map(|entry| entry.fields.get("message"))
        .filter(|message| message_role(message) == Some("user"))
        .filter_map(|message| {
            let text = message_text(message);
            (!text.is_empty())
                .then_some(json!({ "entryId": entry_id_of(store, message), "text": text }))
        })
        .collect()
}

/// The durable entry id of one message value: messages persist as the only
/// entry kind carrying a `message` field, so the owning entry matches by identity.
fn entry_id_of(store: &SessionFile, message: &Value) -> String {
    store
        .entries()
        .iter()
        .find(|entry| entry.fields.get("message") == Some(message))
        .map(|entry| entry.id.clone())
        .unwrap_or_default()
}

fn message_role(message: &Value) -> Option<&str> {
    message.get("role").and_then(Value::as_str)
}

/// Concatenated text of a message's string or text-block content.
fn message_text(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

impl SessionFile {
    /// `branch`: move the leaf onto an existing entry; the next append
    /// parents from there.
    ///
    /// # Errors
    ///
    /// Returns an error when the target entry does not exist; a `None` id clears the leaf.
    pub fn branch_to(&mut self, id: Option<&str>) -> Result<()> {
        if let Some(id) = id {
            if self.entry(id).is_none() {
                return Err(anyhow!("Entry {id} not found"));
            }
            if !self.path.as_os_str().is_empty() {
                self.persist_branch_selection(Some(id))?;
            }
            self.leaf_id = Some(id.to_string());
        } else {
            if !self.path.as_os_str().is_empty() {
                self.persist_branch_selection(None)?;
            }
            self.leaf_id = None;
        }
        Ok(())
    }

    /// `branchWithSummary`: move the leaf, then append the
    /// `branch_summary` entry describing the abandoned branch. Returns the
    /// summary entry id.
    ///
    /// # Errors
    ///
    /// Returns an error when the target does not exist or the summary cannot be persisted.
    pub fn append_branch_summary(
        &mut self,
        from_id: Option<&str>,
        summary: &str,
        details: Option<Value>,
        from_hook: Option<bool>,
        usage: Option<Value>,
        model: Option<(&str, &str)>,
    ) -> Result<String> {
        self.branch_to(from_id)?;
        let mut fields = json!({
            "fromId": from_id.unwrap_or("root"),
            "summary": summary,
            "details": details.unwrap_or(Value::Null),
        });
        if let Some(from_hook) = from_hook {
            fields["fromHook"] = json!(from_hook);
        }
        if let Some(usage) = usage {
            fields["usage"] = usage;
        }
        if let Some((provider, model_id)) = model {
            // The serving model of the summary call: the per-model cost fold
            // bills the row on the model that billed it.
            fields["provider"] = json!(provider);
            fields["modelId"] = json!(model_id);
        }
        self.persist_entry("branch_summary", fields)
    }

    /// `appendLabelChange`: persist the `label` entry for a target and
    /// keep the label state consistent (a null label clears it).
    ///
    /// # Errors
    ///
    /// Returns an error when the target does not exist or the label entry cannot be persisted.
    pub fn append_label_change(&mut self, target_id: &str, label: Option<&str>) -> Result<String> {
        if self.entry(target_id).is_none() {
            return Err(anyhow!("Entry {target_id} not found"));
        }
        let mut fields = json!({ "targetId": target_id });
        match label {
            Some(label) => fields["label"] = json!(label),
            None => fields["label"] = Value::Null,
        }
        self.persist_entry("label", fields)
    }

    /// The root-to-leaf path of the (new) current leaf as typed entries.
    #[must_use]
    pub fn branch_file_entries(&self) -> Vec<FileEntry> {
        self.branch()
            .iter()
            .filter_map(|entry| serde_json::to_value(*entry).ok())
            .filter_map(|value| serde_json::from_value(value).ok())
            .collect()
    }

    /// `createBranchedSession`: write a new session file holding the
    /// root-to-`leaf_id` path, with a new header whose `parentSession` is
    /// this file. The caller re-points the worker at the returned store.
    ///
    /// # Errors
    ///
    /// Returns an error when the leaf does not exist, the lease cannot be acquired, or
    /// the forked file cannot be written.
    pub fn create_branched_file(&self, leaf_id: &str, session_dir: &Path) -> Result<SessionFile> {
        pa_core::session::check_writable_header(&self.header).map_err(anyhow::Error::from)?;
        let path = self
            .branch_path_entries(leaf_id)
            .ok_or_else(|| anyhow!("Entry {leaf_id} not found"))?;
        let path_without_labels: Vec<&SessionEntry> =
            path.iter().filter(|entry| entry.type_ != "label").collect();
        let labels = session_view(self).facts.labels;
        let path_ids: Vec<&str> = path_without_labels
            .iter()
            .map(|entry| entry.id.as_str())
            .collect();

        let mut forked = SessionFile::create(
            &self.header.cwd,
            parent_session_of(self),
            self.header.rlm_depth.unwrap_or(0) as u32,
        );
        forked.header.git =
            pa_core::session::manager::capture_git_context(Path::new(&self.header.cwd));
        // Same directory as the source session, like TS `createUniqueSessionFileTarget`.
        let file = session_dir.join(session_file_name(forked.session_id()));
        forked.set_path(file);
        if let Some(lease) = &self.lease {
            forked.lease = Some(lease.acquire_target(&forked.path)?);
        }

        for entry in &path_without_labels {
            forked.adopt_entry((*entry).clone());
        }
        // Re-record the carried labels after the path (TS appends them
        // parented onto the path tail, keeping their original timestamps).
        let mut parent = path_without_labels.last().map(|entry| entry.id.clone());
        for id in &path_ids {
            if let Some(label) = labels.get(*id) {
                let entry = SessionEntry {
                    type_: "label".to_string(),
                    id: new_entry_id(&forked.by_id),
                    parent_id: parent.clone(),
                    timestamp: label.timestamp.clone(),
                    fields: json!({ "targetId": id, "label": label.text }),
                };
                parent = Some(entry.id.clone());
                forked.adopt_entry(entry);
            }
        }
        forked.hydrate_anthropic_warning_flag();
        forked.rewrite().context("write forked session file")?;
        Ok(forked)
    }

    /// The root-to-`leaf_id` entry path (None when the leaf is unknown),
    /// guarded against a corrupt parent cycle.
    fn branch_path_entries(&self, leaf_id: &str) -> Option<Vec<SessionEntry>> {
        let mut path = Vec::new();
        let mut visited = std::collections::HashSet::new();
        let mut current = self.entry(leaf_id).cloned();
        while let Some(entry) = current {
            if !visited.insert(entry.id.clone()) {
                break;
            }
            current = entry
                .parent_id
                .as_deref()
                .and_then(|id| self.entry(id).cloned());
            path.push(entry);
        }
        path.reverse();
        (!path.is_empty()).then_some(path)
    }

    /// Adopt an entry as-is (used by the in-memory fork variant).
    fn adopt_entry(&mut self, entry: SessionEntry) {
        self.by_id.insert(entry.id.clone(), self.entries.len());
        self.leaf_id = Some(entry.id.clone());
        self.entries.push(entry);
    }

    /// In-memory fork: replace this store's entries with the root-to-`leaf_id`
    /// path, carrying the labels of the kept entries.
    ///
    /// # Errors
    ///
    /// Returns an error when the leaf does not exist (a `None` id clears and never errors).
    pub fn replace_with_branch(&mut self, leaf_id: Option<&str>) -> Result<()> {
        let path: Vec<SessionEntry> = match leaf_id {
            Some(leaf_id) => self
                .branch_path_entries(leaf_id)
                .ok_or_else(|| anyhow!("Entry {leaf_id} not found"))?,
            None => Vec::new(),
        };
        let labels = session_view(self).facts.labels;
        let path_without_labels: Vec<SessionEntry> = path
            .into_iter()
            .filter(|entry| entry.type_ != "label")
            .collect();
        let path_ids: Vec<String> = path_without_labels
            .iter()
            .map(|entry| entry.id.clone())
            .collect();
        self.entries.clear();
        self.by_id.clear();
        self.leaf_id = None;
        for entry in path_without_labels {
            self.adopt_entry(entry);
        }
        let mut parent = self.leaf_id.clone();
        for id in &path_ids {
            if let Some(label) = labels.get(id) {
                let entry = SessionEntry {
                    type_: "label".to_string(),
                    id: new_entry_id(&self.by_id),
                    parent_id: parent.clone(),
                    timestamp: label.timestamp.clone(),
                    fields: json!({ "targetId": id, "label": label.text }),
                };
                parent = Some(entry.id.clone());
                self.adopt_entry(entry);
            }
        }
        // The kept path decides the gate from here on (the in-memory fork
        // IS the new session; its entries are the new session's rows).
        self.hydrate_anthropic_warning_flag();
        Ok(())
    }
}

/// The `parentSession` of a forked header: the source file's path; empty
/// for an in-memory session.
fn parent_session_of(store: &SessionFile) -> Option<&str> {
    (!store.path.as_os_str().is_empty())
        .then(|| store.path.to_str())
        .flatten()
}

/// Extract the plain text of a user-message entry (string or text-block content).
#[must_use]
pub fn user_entry_text(entry: &SessionEntry) -> Option<String> {
    if entry.type_ != "message" {
        return None;
    }
    let message = entry.fields.get("message")?;
    if message_role(message) != Some("user") {
        return None;
    }
    Some(message_text(message))
}

/// The typed-entry form of one store entry (None when it does not
/// round-trip; unknown kinds still parse as `FileEntry::Unknown`).
#[must_use]
pub fn entry_as_file_entry(entry: &SessionEntry) -> Option<FileEntry> {
    serde_json::to_value(entry)
        .ok()
        .and_then(|value| serde_json::from_value(value).ok())
}

/// The serialized wire form of one store entry (`set_session_entry_label`
/// responses and the flat-tree node `entry` field).
#[must_use]
pub fn entry_json(entry: &SessionEntry) -> Value {
    serde_json::to_value(entry).unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message_entry(store: &mut SessionFile, role: &str, text: &str) -> String {
        store.append_message(&json!({
            "role": role,
            "content": text,
            "timestamp": 0,
        }))
    }

    fn temp_store() -> (tempfile::TempDir, SessionFile) {
        let dir = tempfile::tempdir().unwrap();
        let mut store = SessionFile::create("/w", None, 0);
        store.set_path(dir.path().join("s.jsonl"));
        (dir, store)
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn flat_tree_carries_labels() {
        let (_dir, mut store) = temp_store();
        let a = message_entry(&mut store, "user", "first");
        message_entry(&mut store, "assistant", "answer");
        store.append_label_change(&a, Some("checkpoint")).unwrap();
        let flat = flat_tree(&store);
        assert_eq!(flat.len(), store.entries().len());
        let labeled = flat
            .iter()
            .find(|node| node.get("label").is_some())
            .expect("labeled node");
        assert_eq!(labeled["label"], json!("checkpoint"));
        assert_eq!(labeled["entry"]["id"], json!(a));
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn labels_last_write_wins_and_clears() {
        let (_dir, mut store) = temp_store();
        let a = message_entry(&mut store, "user", "first");
        store.append_label_change(&a, Some("one")).unwrap();
        store.append_label_change(&a, Some("two")).unwrap();
        store.append_label_change(&a, None).unwrap();
        let view = session_view(&store);
        assert_eq!(view.facts.labels.get(&a), None);
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn user_messages_for_forking_lists_texted_user_messages() {
        let (_dir, mut store) = temp_store();
        let first = message_entry(&mut store, "user", "first prompt");
        message_entry(&mut store, "assistant", "answer");
        let second = message_entry(&mut store, "user", "second prompt");
        let messages = user_messages_for_forking(&store);
        let ids: Vec<&str> = messages
            .iter()
            .filter_map(|m| m.get("entryId").and_then(Value::as_str))
            .collect();
        assert_eq!(ids, vec![first.as_str(), second.as_str()]);
        assert_eq!(messages[0]["text"], json!("first prompt"));
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn branch_to_moves_leaf_and_validates() {
        let (_dir, mut store) = temp_store();
        let a = message_entry(&mut store, "user", "first");
        let b = message_entry(&mut store, "assistant", "answer");
        assert_eq!(store.leaf_id(), Some(b.as_str()));
        store.branch_to(Some(&a)).unwrap();
        assert_eq!(store.leaf_id(), Some(a.as_str()));
        let c = message_entry(&mut store, "user", "second");
        let c_entry = store.entry(&c).unwrap();
        assert_eq!(c_entry.parent_id.as_deref(), Some(a.as_str()));
        assert!(store.branch_to(Some("missing")).is_err());
        store.branch_to(None).unwrap();
        assert_eq!(store.leaf_id(), None);
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn branch_summary_preserves_paid_output_and_unknown_details() {
        let (_dir, mut store) = temp_store();
        let parent = message_entry(&mut store, "user", "selected parent");
        let id = store
            .append_branch_summary(
                Some(&parent),
                "retained paid summary",
                Some(json!({"readFiles":["one"],"native":{"bytes":"AA=="}})),
                None,
                None,
                Some(("actual-provider", "actual-aux-model")),
            )
            .unwrap();
        let reopened = SessionFile::open(&store.path).unwrap();
        let entry = reopened.entry(&id).unwrap();
        assert_eq!(entry.fields["summary"], "retained paid summary");
        assert_eq!(
            entry.fields["details"],
            json!({"readFiles":["one"],"native":{"bytes":"AA=="}})
        );
        assert_eq!(entry.fields["provider"], "actual-provider");
        assert_eq!(entry.fields["modelId"], "actual-aux-model");
        assert_eq!(entry.parent_id.as_deref(), Some(parent.as_str()));
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn branch_summary_entry_shape() {
        let (_dir, mut store) = temp_store();
        let a = message_entry(&mut store, "user", "first");
        let summary = store
            .append_branch_summary(
                Some(&a),
                "explored",
                Some(json!({"readFiles": []})),
                None,
                None,
                None,
            )
            .unwrap();
        let entry = store.entry(&summary).unwrap();
        assert_eq!(entry.type_, "branch_summary");
        assert_eq!(entry.parent_id.as_deref(), Some(a.as_str()));
        assert_eq!(entry.fields["fromId"], json!(a));
        assert_eq!(entry.fields["summary"], json!("explored"));
        // The summary is the new leaf.
        assert_eq!(store.leaf_id(), Some(summary.as_str()));
    }

    /// A summary served by an auxiliary model persists its serving identity on
    /// the entry: the per-model cost fold bills the row on the model that billed it.
    #[pa_test_scratch::pa_test]
    #[test]
    fn branch_summary_entry_records_the_serving_model() {
        let (_dir, mut store) = temp_store();
        let a = message_entry(&mut store, "user", "first");
        let summary = store
            .append_branch_summary(
                Some(&a),
                "aux summary",
                None,
                None,
                Some(json!({
                    "input": 50, "output": 5, "cacheRead": 0, "cacheWrite": 0,
                    "totalTokens": 55,
                    "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0},
                })),
                Some(("anthropic", "aux-opus-4")),
            )
            .unwrap();
        let entry = store.entry(&summary).unwrap();
        assert_eq!(entry.fields["provider"], json!("anthropic"));
        assert_eq!(entry.fields["modelId"], json!("aux-opus-4"));
        assert_eq!(entry.fields["usage"]["totalTokens"], json!(55));
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn fork_file_keeps_path_and_carries_labels() {
        let (dir, mut store) = temp_store();
        let a = message_entry(&mut store, "user", "first");
        let _b = message_entry(&mut store, "assistant", "answer");
        let c = message_entry(&mut store, "user", "second");
        store.append_label_change(&a, Some("mark")).unwrap();
        // Fork from b: the file keeps [a, b] plus the carried label.
        let b = store.branch()[1].id.clone();
        let forked = store.create_branched_file(&b, dir.path()).unwrap();
        assert_ne!(forked.session_id(), store.session_id());
        assert_eq!(
            forked.header.parent_session.as_deref(),
            Some(store.path.to_str().unwrap())
        );
        let types: Vec<&str> = forked.entries().iter().map(|e| e.type_.as_str()).collect();
        assert_eq!(types, vec!["message", "message", "label"]);
        assert_eq!(forked.entries()[2].fields["targetId"], json!(a));
        // Like the TS `_buildIndex`, the leaf is the last entry, including
        // the carried label entry.
        assert_eq!(forked.leaf_id(), Some(forked.entries()[2].id.as_str()));
        assert!(forked.path.exists());
        let _ = c;
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn replace_with_branch_swaps_in_memory_entries() {
        let (_dir, mut store) = temp_store();
        let a = message_entry(&mut store, "user", "first");
        let b = message_entry(&mut store, "assistant", "answer");
        let _c = message_entry(&mut store, "user", "second");
        store.replace_with_branch(Some(&b)).unwrap();
        assert_eq!(store.entries().len(), 2);
        assert_eq!(store.leaf_id(), Some(b.as_str()));
        let _ = a;
    }

    /// The Anthropic subscription warning's gate on the fork arms
    /// (operator directive 2026-09-29): a fork builds its store by
    /// ADOPTING the copied rows, so its live gate must agree with its own
    /// file — a fork whose kept path carries the marker answers open (its
    /// first open draws no second warning), and a fork cut ABOVE the
    /// marker (the genuinely-new-session case) answers closed.
    #[pa_test_scratch::pa_test]
    #[test]
    fn forked_stores_hydrate_the_warning_gate_from_their_own_rows() {
        let (dir, mut store) = temp_store();
        let a = message_entry(&mut store, "user", "first");
        let _ = a;
        // The marker row, on the session's chain.
        store.mark_anthropic_warning_shown().expect("mark the gate");
        let b = message_entry(&mut store, "assistant", "after the marker");
        assert!(
            store.anthropic_warning_shown(),
            "the live store serves its marked gate"
        );

        // The file-backed fork BELOW the marker: the marker rides the kept
        // path, so the fork's own file answers open.
        let forked = store.create_branched_file(&b, dir.path()).unwrap();
        assert!(
            forked.anthropic_warning_shown(),
            "the fork of a marked path serves the gate its rows carry"
        );
        let text = std::fs::read_to_string(&forked.path).unwrap();
        assert!(
            text.contains("anthropic_subscription_warning_shown"),
            "the forked file carries the marker row: {text}"
        );

        // The in-memory fork below the marker serves the same answer.
        let mut in_memory = store.clone();
        in_memory.replace_with_branch(Some(&b)).unwrap();
        assert!(in_memory.anthropic_warning_shown());

        // The fork cut ABOVE the marker is a genuinely new session: the
        // kept path carries no marker row, and the gate closes.
        let a = store.entries()[0].id.clone();
        let forked_above = store.create_branched_file(&a, dir.path()).unwrap();
        assert!(
            !forked_above.anthropic_warning_shown(),
            "a fork cut above the marker answers closed"
        );
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn file_entries_round_trip() {
        let (_dir, mut store) = temp_store();
        let a = message_entry(&mut store, "user", "first");
        let entries = file_entries(&store);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id().unwrap(), a);
    }
    #[pa_test_scratch::pa_test]
    #[test]
    fn selection_survives_reopen_without_a_following_message() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("selection.jsonl");
        let mut store = SessionFile::create("/fixture", None, 0);
        store.set_path(path.clone());
        let first = store
            .persist_entry(
                "message",
                json!({"message": {"role": "user", "content": "first", "timestamp": 1}}),
            )
            .unwrap();
        store
            .persist_entry(
                "message",
                json!({"message": {"role": "assistant", "content": [], "timestamp": 2}}),
            )
            .unwrap();
        store.branch_to(Some(&first)).unwrap();
        let reopened = SessionFile::open(&path).unwrap();
        assert_eq!(reopened.leaf_id(), Some(first.as_str()));
        assert_eq!(reopened.entries().len(), 2);
        store.branch_to(None).unwrap();
        assert_eq!(SessionFile::open(&path).unwrap().leaf_id(), None);
    }
    #[pa_test_scratch::pa_test]
    #[test]
    fn legacy_open_never_repairs_or_rewrites_the_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.jsonl");
        for bytes in [
            b"{\"type\":\"session\",\"id\":\"legacy\"}\n".as_slice(),
            b"{\"seq\":1,\"row\":",
            b"",
        ] {
            std::fs::write(&path, bytes).unwrap();
            assert!(SessionFile::open(&path).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn the_flat_tree_carries_place_and_view_position() {
        use pa_types::session::{
            AgentMessage, ContextEditEntry, ContextEditPatch, ContextPlacement, EntryBase,
            FileEntry,
        };
        use pa_types::session_view::InputRow;

        let base = |id: &str, parent: Option<&str>| EntryBase {
            id: Some(id.to_string()),
            parent_id: parent.map(str::to_string),
            timestamp: Some("2026-01-01T00:00:00Z".to_string()),
            rest: serde_json::Map::new(),
        };
        let user = |id: &str, parent: Option<&str>, text: &str| FileEntry::Message {
            message: AgentMessage::User(pa_types::ai::UserMessage {
                content: pa_types::ai::UserContent::Text(text.to_string()),
                timestamp: 0,
                rest: serde_json::Map::new(),
            }),
            base: base(id, parent),
        };
        let entries = vec![
            user("u0", None, "one"),
            user("u1", Some("u0"), "two"),
            user("summary", Some("u0"), "condensed two"),
            FileEntry::ContextEdit {
                payload: ContextEditEntry {
                    by: "agent".to_string(),
                    changes: Vec::new(),
                    patch: Some(ContextEditPatch {
                        hide: vec!["u1".to_string()],
                        place: vec![ContextPlacement {
                            id: "summary".to_string(),
                            after: Some("u0".to_string()),
                        }],
                        notes: Vec::new(),
                    }),
                    note: None,
                    effect: None,
                },
                base: base("e1", Some("u1")),
            },
        ];
        let rows: Vec<InputRow> = entries.into_iter().map(InputRow::owned).collect();
        let view = pa_core::session::view::from_log(&rows, Some("e1"), &[]);
        let flat = flat_nodes(&view);
        assert_eq!(flat.len(), 4);
        assert_eq!(flat[0]["viewPosition"], json!(0));
        assert_eq!(flat[1]["place"]["kind"], json!("dropped"));
        assert_eq!(
            flat[2]["viewPosition"],
            json!(1),
            "the imported row is on the spine"
        );
        assert_eq!(flat[2]["place"]["kind"], json!("inView"));
        assert_eq!(flat[3]["place"]["kind"], json!("applied"));
        assert_eq!(
            flat[3]["viewPosition"],
            json!(2),
            "a commit sits at the seam it changed"
        );
        assert_eq!(flat[1]["place"]["by"], json!("e1"));
    }
}
