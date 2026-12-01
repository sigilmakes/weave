//! Session-tree node model: the flat `get_session_tree` wire nodes parsed
//! into typed entries, and the parent/child tree the `/tree` view
//! navigates.

use std::collections::HashMap;

use pa_types::session::FileEntry;
use serde_json::Value;

/// What the daemon's projection says one row contributes to the request. The
/// wire shape is the session view's own `Place`: a kind tag plus, for a row in
/// the view, its position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreePlace {
    pub kind: String,
    pub position: Option<u32>,
}

impl TreePlace {
    fn from_wire(value: &Value) -> Option<Self> {
        let kind = value.get("kind")?.as_str()?.to_string();
        let position = value
            .get("position")
            .and_then(Value::as_u64)
            .and_then(|position| u32::try_from(position).ok());
        Some(Self { kind, position })
    }
}

/// One wire flat node: the full entry, its active label, and its place on the
/// composed spine.
#[derive(Debug, Clone, PartialEq)]
pub struct TreeNodeData {
    pub entry: FileEntry,
    pub label: Option<String>,
    pub label_timestamp: Option<String>,
    /// Position in the composed view, or the seam an applied edit occupies.
    /// `None` when the view does not reach the row.
    pub view_position: Option<u32>,
    /// The projection's place for this row; `None` from a daemon that predates
    /// the composition fields.
    pub place: Option<TreePlace>,
}

impl TreeNodeData {
    /// Whether the request no longer carries this row: a commit hid it, a
    /// compaction covered it, its tool call left the view, the edit that
    /// recorded it no longer resolves, or it sits on another branch. An older
    /// daemon sends no place, and then nothing is dimmed.
    #[must_use]
    pub fn superseded(&self) -> bool {
        if self.view_position.is_some() {
            return false;
        }
        matches!(
            self.place.as_ref().map(|place| place.kind.as_str()),
            Some("dropped" | "covered" | "unpaired" | "stale" | "notSent" | "offPath")
        )
    }
}

/// Parse the `get_session_tree` response data into flat nodes.
pub fn parse_flat_nodes(data: &Value) -> Vec<TreeNodeData> {
    data.get("flatNodes")
        .and_then(Value::as_array)
        .map(|nodes| {
            nodes
                .iter()
                .filter_map(|node| {
                    let entry = node.get("entry")?;
                    Some(TreeNodeData {
                        entry: serde_json::from_value(entry.clone()).ok()?,
                        label: node
                            .get("label")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        label_timestamp: node
                            .get("labelTimestamp")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        view_position: node
                            .get("viewPosition")
                            .and_then(Value::as_u64)
                            .and_then(|position| u32::try_from(position).ok()),
                        place: node.get("place").and_then(TreePlace::from_wire),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The display parent of every flat node: `None` for a root, else the index of
/// the node it hangs under.
///
/// The composed view is the spine. Rows the view carries — and the commits that
/// changed it — chain in view order, so a row imported mid-view hangs under the
/// row it follows, not under the row it derives from. Every other row keeps its
/// derivation parent, which is what makes the history an edit superseded a
/// branch hanging below the spine rather than a step along it. Without view
/// positions the whole map is the `parentId` graph, exactly as before.
#[must_use]
pub fn display_parents(flat: &[TreeNodeData]) -> Vec<Option<usize>> {
    let by_id: HashMap<&str, usize> = flat
        .iter()
        .enumerate()
        .filter_map(|(index, node)| node.entry.id().map(|id| (id, index)))
        .collect();
    let mut parents: Vec<Option<usize>> = flat
        .iter()
        .enumerate()
        .map(|(index, node)| {
            node.entry
                .parent_id()
                .and_then(|id| by_id.get(id))
                .copied()
                .filter(|&parent| parent != index)
        })
        .collect();
    let mut spine: Vec<usize> = (0..flat.len())
        .filter(|index| flat[*index].view_position.is_some())
        .collect();
    spine.sort_by_key(|index| (flat[*index].view_position, *index));
    for pair in spine.windows(2) {
        parents[pair[1]] = Some(pair[0]);
    }
    if let Some(&first) = spine.first() {
        parents[first] = None;
    }
    parents
}

/// A tree node: its data plus its children (siblings sorted by timestamp,
/// oldest first). Deliberately carries no `Clone`/`Debug`: their generated
/// per-level recursion overflows the stack on a linear session tens of
/// thousands deep.
pub struct TreeNode {
    pub data: TreeNodeData,
    pub children: Vec<TreeNode>,
}

impl Drop for TreeNode {
    fn drop(&mut self) {
        // Teardown drains descendants through a worklist, never the call
        // stack: dropping a deep chain must not recurse per level.
        let mut rest: Vec<TreeNode> = std::mem::take(&mut self.children);
        while let Some(mut node) = rest.pop() {
            rest.append(&mut node.children);
        }
    }
}

impl TreeNode {
    #[must_use]
    pub fn id(&self) -> Option<&str> {
        self.data.entry.id()
    }

    #[must_use]
    pub fn parent_id(&self) -> Option<&str> {
        self.data.entry.parent_id()
    }

    #[must_use]
    pub fn timestamp(&self) -> &str {
        self.data.entry.timestamp()
    }
}

/// One worklist step of [`build_tree`]'s post-order walk: `Enter` pushes
/// the node's `Leave` step plus its children; `Leave` assembles the node
/// from its slot and the children built below it.
enum BuildStep {
    Enter(usize),
    Leave(usize),
}

/// Build the nested tree from flat nodes: parentless entries (or
/// entries whose parent is missing) become roots; sibling order is by
/// timestamp, oldest first. The construction walks an explicit
/// worklist, never the call stack.
pub fn build_tree(flat: Vec<TreeNodeData>) -> Vec<TreeNode> {
    let parents = display_parents(&flat);
    let mut slots: Vec<Option<TreeNode>> = flat
        .into_iter()
        .map(|data| {
            Some(TreeNode {
                data,
                children: Vec::new(),
            })
        })
        .collect();
    // One child-index list per node, resolved before any node leaves its slot.
    let child_indices: Vec<Vec<usize>> = {
        let mut lists = vec![Vec::new(); slots.len()];
        for (index, parent) in parents.iter().enumerate() {
            if let Some(parent) = parent {
                lists[*parent].push(index);
            }
        }
        lists
    };
    let roots: Vec<usize> = (0..slots.len())
        .filter(|&index| parents[index].is_none())
        .collect();
    // A node enters the worklist once, so the walk terminates on any
    // input, parent cycles included (cycle members are never roots).
    let mut built: Vec<Option<TreeNode>> = (0..slots.len()).map(|_| None).collect();
    let mut work: Vec<BuildStep> = roots.iter().rev().copied().map(BuildStep::Enter).collect();
    while let Some(step) = work.pop() {
        match step {
            BuildStep::Enter(index) => {
                work.push(BuildStep::Leave(index));
                work.extend(
                    child_indices[index]
                        .iter()
                        .rev()
                        .copied()
                        .map(BuildStep::Enter),
                );
            }
            BuildStep::Leave(index) => {
                let Some(mut node) = slots[index].take() else {
                    continue;
                };
                let mut children: Vec<TreeNode> = child_indices[index]
                    .iter()
                    .filter_map(|child| built[*child].take())
                    .collect();
                // The spine first, in view order; everything else in the order
                // the record wrote it.
                children.sort_by(|a, b| {
                    a.data
                        .view_position
                        .is_none()
                        .cmp(&b.data.view_position.is_none())
                        .then(
                            a.data
                                .view_position
                                .unwrap_or_default()
                                .cmp(&b.data.view_position.unwrap_or_default()),
                        )
                        .then_with(|| a.timestamp().cmp(b.timestamp()))
                });
                node.children = children;
                built[index] = Some(node);
            }
        }
    }
    roots
        .into_iter()
        .filter_map(|index| built[index].take())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Map;

    fn placed(
        id: &str,
        parent: Option<&str>,
        timestamp: &str,
        view_position: Option<u32>,
        kind: &str,
    ) -> TreeNodeData {
        let mut node = node(id, parent, timestamp);
        node.view_position = view_position;
        node.place = Some(TreePlace {
            kind: kind.to_string(),
            position: view_position,
        });
        node
    }

    fn node(id: &str, parent: Option<&str>, timestamp: &str) -> TreeNodeData {
        TreeNodeData {
            entry: FileEntry::Custom {
                payload: pa_types::session::CustomEntry {
                    custom_type: "x".to_string(),
                    data: None,
                    rest: Map::default(),
                },
                base: pa_types::session::EntryBase {
                    id: Some(id.to_string()),
                    parent_id: parent.map(str::to_string),
                    timestamp: Some(timestamp.to_string()),
                    rest: Map::default(),
                },
            },
            label: None,
            label_timestamp: None,
            view_position: None,
            place: None,
        }
    }

    #[test]
    fn builds_tree_with_timestamp_sorted_siblings() {
        let flat = vec![
            node("root", None, "2024-01-01T00:00:01.000Z"),
            node("b", Some("root"), "2024-01-01T00:00:03.000Z"),
            node("a", Some("root"), "2024-01-01T00:00:02.000Z"),
            node("orphan", Some("missing"), "2024-01-01T00:00:04.000Z"),
        ];
        let tree = build_tree(flat);
        let root_ids: Vec<&str> = tree.iter().map(|n| n.id().unwrap()).collect();
        assert_eq!(root_ids, vec!["root", "orphan"]);
        let children: Vec<&str> = tree[0].children.iter().map(|n| n.id().unwrap()).collect();
        assert_eq!(children, vec!["a", "b"], "oldest sibling first");
    }

    #[test]
    fn deep_chain_builds_and_tears_down_iteratively() {
        // The operator's tree ran tens of thousands deep; a per-level
        // build (or teardown) overflows the stack, so a size far past
        // any thread stack makes the regression deterministic.
        let depth = 50_000;
        let mut flat: Vec<TreeNodeData> = Vec::with_capacity(depth);
        let mut parent: Option<String> = None;
        for step in 0..depth {
            let id = format!("n{step}");
            flat.push(node(&id, parent.as_deref(), "2024-01-01T00:00:00.000Z"));
            parent = Some(id);
        }
        let tree = build_tree(flat);
        assert_eq!(tree.len(), 1);
        // The count walks a worklist: the test must not recurse per
        // level either.
        let mut seen = 0usize;
        let mut rest: Vec<&TreeNode> = tree.iter().collect();
        while let Some(current) = rest.pop() {
            seen += 1;
            rest.extend(current.children.iter());
        }
        assert_eq!(seen, depth);
        drop(tree);
    }

    #[test]
    fn parent_cycle_never_reaches_the_tree() {
        let flat = vec![
            node("a", Some("b"), "2024-01-01T00:00:00.000Z"),
            node("b", Some("a"), "2024-01-01T00:00:01.000Z"),
            node("r", None, "2024-01-01T00:00:02.000Z"),
        ];
        let tree = build_tree(flat);
        let root_ids: Vec<Option<&str>> = tree.iter().map(|n| n.id()).collect();
        assert_eq!(root_ids, vec![Some("r")]);
    }

    #[test]
    fn self_parent_entry_is_a_root() {
        // TS treats `parentId === entry.id` as no parent.
        let flat = vec![
            node("s", Some("s"), "2024-01-01T00:00:00.000Z"),
            node("c", Some("s"), "2024-01-01T00:00:01.000Z"),
        ];
        let tree = build_tree(flat);
        let root_ids: Vec<Option<&str>> = tree.iter().map(|n| n.id()).collect();
        assert_eq!(root_ids, vec![Some("s")]);
        let child_ids: Vec<Option<&str>> = tree[0].children.iter().map(|n| n.id()).collect();
        assert_eq!(child_ids, vec![Some("c")]);
    }

    #[test]
    fn parses_wire_flat_nodes() {
        let data = serde_json::json!({
            "flatNodes": [{
                "entry": {
                    "type": "custom",
                    "id": "c1",
                    "parentId": null,
                    "timestamp": "2024-01-01T00:00:00.000Z",
                    "customType": "x"
                },
                "label": "mark",
                "labelTimestamp": "2024-01-02T00:00:00.000Z"
            }],
            "leafId": "c1"
        });
        let flat = parse_flat_nodes(&data);
        assert_eq!(flat.len(), 1);
        assert_eq!(flat[0].entry.id(), Some("c1"));
        assert_eq!(flat[0].label.as_deref(), Some("mark"));
    }

    #[test]
    fn the_composed_view_is_the_spine_and_superseded_rows_hang_below_it() {
        // setup → hello → greeting was the derivation chain; the view composes
        // setup → fish → request → tool call → [edit] → tool result, so the two
        // superseded rows hang under the row they derive from.
        let flat = vec![
            placed("setup", None, "2024-01-01T00:00:00.000Z", Some(0), "inView"),
            placed(
                "hello",
                Some("setup"),
                "2024-01-01T00:00:01.000Z",
                None,
                "dropped",
            ),
            placed(
                "greeting",
                Some("hello"),
                "2024-01-01T00:00:02.000Z",
                None,
                "dropped",
            ),
            placed(
                "fish",
                Some("setup"),
                "2024-01-01T00:00:03.000Z",
                Some(1),
                "inView",
            ),
            placed(
                "request",
                Some("greeting"),
                "2024-01-01T00:00:04.000Z",
                Some(2),
                "inView",
            ),
            placed(
                "call",
                Some("request"),
                "2024-01-01T00:00:05.000Z",
                Some(3),
                "inView",
            ),
            placed(
                "edit",
                Some("call"),
                "2024-01-01T00:00:06.000Z",
                Some(4),
                "applied",
            ),
            placed(
                "result",
                Some("edit"),
                "2024-01-01T00:00:07.000Z",
                Some(5),
                "inView",
            ),
        ];
        let tree = build_tree(flat);
        assert_eq!(tree.len(), 1);
        assert_eq!(tree[0].id(), Some("setup"));
        let roots: Vec<Option<&str>> = tree[0].children.iter().map(TreeNode::id).collect();
        assert_eq!(
            roots,
            vec![Some("fish"), Some("hello")],
            "the spine child sorts before the superseded branch"
        );
        let spine: Vec<Option<&str>> = {
            let mut out = Vec::new();
            let mut current = Some(&tree[0].children[0]);
            while let Some(node) = current {
                out.push(node.id());
                current = node.children.first();
            }
            out
        };
        assert_eq!(
            spine,
            vec![
                Some("fish"),
                Some("request"),
                Some("call"),
                Some("edit"),
                Some("result")
            ],
            "request is composed under fish even though it derives from greeting"
        );
        let superseded = &tree[0].children[1];
        assert_eq!(superseded.children[0].id(), Some("greeting"));
        assert!(superseded.data.superseded());
        assert!(!tree[0].children[0].data.superseded());
    }

    #[test]
    fn a_row_a_commit_imports_keeps_its_derivation_parent_when_the_view_is_absent() {
        let flat = vec![
            node("setup", None, "2024-01-01T00:00:00.000Z"),
            node("a", Some("setup"), "2024-01-01T00:00:01.000Z"),
        ];
        let tree = build_tree(flat);
        assert_eq!(tree[0].children[0].id(), Some("a"));
    }

    #[test]
    fn a_row_the_view_does_not_reach_is_not_superseded_by_default() {
        let mut plain = node("a", None, "2024-01-01T00:00:00.000Z");
        assert!(!plain.superseded(), "no projection means nothing to dim");
        plain.place = Some(TreePlace {
            kind: "offPath".to_string(),
            position: None,
        });
        assert!(plain.superseded());
        plain.place = Some(TreePlace {
            kind: "applied".to_string(),
            position: None,
        });
        assert!(!plain.superseded());
    }
}
