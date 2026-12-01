//! Context forks: the pure plan for a borrowed prefix and its composition.
//!
//! A fork row pins one parent entry id; because the record is append-only, that
//! pin freezes the parent path by construction. Planning is strict and never
//! touches the child's log. Composition is tolerant: a missing hop becomes an
//! [`UnresolvedFork`] and the session still opens with the rows it has.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pa_types::session::{
    AgentMessage, ContextForkEntry, EntryBase, FileEntry, ForkAuthor, ForkRetention,
};

/// The deepest borrow chain composition follows before it reports a refusal.
pub const MAX_FORK_DEPTH: usize = 16;

/// The oldest parent format whose entry semantics a borrow can trust: v1/v2
/// have no stable ids and a positional retained boundary.
pub const MIN_FORK_PARENT_VERSION: u32 = 3;

/// The parent session a fork names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRef {
    pub session_id: String,
    pub path: Option<PathBuf>,
}

impl SessionRef {
    #[must_use]
    pub fn new(session_id: impl Into<String>, path: Option<PathBuf>) -> Self {
        Self {
            session_id: session_id.into(),
            path,
        }
    }
}

/// Where on the parent the child's window ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForkPoint {
    /// The parent's selected leaf at plan time.
    Leaf,
    /// One entry on the parent's path to its leaf.
    Entry(String),
}

/// How much of the parent path the child keeps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForkSpan {
    Whole,
    TailEntries(u64),
    TailTurns(u64),
    TailMessages(u64),
    /// Start at one entry on the parent path and keep through the leaf.
    FromEntry(String),
}

/// A requested context fork. Phase 2 supports [`ForkRetention::Shared`] only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextFork {
    pub parent: SessionRef,
    pub at: ForkPoint,
    pub span: ForkSpan,
    pub retention: ForkRetention,
    pub by: ForkAuthor,
}

impl ContextFork {
    /// `Shared(Leaf, Whole)`: the common "parent context" shorthand.
    #[must_use]
    pub fn shared_at_leaf(parent: SessionRef) -> Self {
        Self {
            parent,
            at: ForkPoint::Leaf,
            span: ForkSpan::Whole,
            retention: ForkRetention::Shared,
            by: ForkAuthor::Agent,
        }
    }

    /// `Shared(Leaf, Tail(Turns(2)))`: the `recent` shorthand.
    #[must_use]
    pub fn shared_recent(parent: SessionRef, turns: u64) -> Self {
        Self {
            parent,
            at: ForkPoint::Leaf,
            span: ForkSpan::TailTurns(turns),
            retention: ForkRetention::Shared,
            by: ForkAuthor::Agent,
        }
    }

    /// Resolve the window against the parent's composed view. Pure: no
    /// filesystem.
    ///
    /// The borrow is the view the parent's model saw at the pin, not its
    /// derivation path: a row the parent's commit hid is not borrowed, and a
    /// row its commit imported is. The prefix is chained in view order, so the
    /// child's walk reads it as one request.
    ///
    /// # Errors
    ///
    /// Refuses a leaf point on an empty parent, a point off the composed view,
    /// and a parent path that contains a cycle.
    pub fn plan(
        &self,
        parent_rows: &[FileEntry],
        parent_leaf: Option<&str>,
    ) -> Result<ForkPlan, ForkError> {
        if !valid_session_id(&self.parent.session_id) {
            return Err(ForkError::ParentUnreadable {
                session: self.parent.session_id.clone(),
                cause: "invalid parent session id".to_string(),
            });
        }
        if let Some(path) = &self.parent.path {
            if !valid_parent_path(&path.to_string_lossy()) {
                return Err(ForkError::ParentUnreadable {
                    session: self.parent.session_id.clone(),
                    cause: "invalid parent session path".to_string(),
                });
            }
        }
        require_borrowable_header(parent_rows, &self.parent.session_id)?;
        let pin = match &self.at {
            ForkPoint::Leaf => parent_leaf
                .map(str::to_owned)
                .or_else(|| last_entry_id(parent_rows))
                .ok_or_else(|| ForkError::NoLeaf {
                    session: self.parent.session_id.clone(),
                })?,
            ForkPoint::Entry(id) => id.clone(),
        };
        let view = view_entries(parent_rows, &pin).ok_or_else(|| ForkError::PointNotOnPath {
            entry: pin.clone(),
            leaf: parent_leaf.map(str::to_owned),
        })?;
        if let ForkSpan::FromEntry(id) = &self.span {
            if !view.iter().any(|entry| entry.id() == Some(id.as_str())) {
                return Err(ForkError::PointNotOnPath {
                    entry: id.clone(),
                    leaf: parent_leaf.map(str::to_owned),
                });
            }
        }
        let (kept, clamp) = self.window(&view);
        let prefix = chain(&kept, None);
        let first_kept_entry_id = prefix
            .first()
            .and_then(|entry| entry.id())
            .map(str::to_owned);
        let mut reserved_ids: Vec<String> = prefix
            .iter()
            .filter_map(|entry| entry.id())
            .map(str::to_owned)
            .collect();
        reserved_ids.sort();
        reserved_ids.dedup();
        let payload = ContextForkEntry {
            parent_session_id: self.parent.session_id.clone(),
            parent_session_path: self
                .parent
                .path
                .as_ref()
                .map(|path| path.to_string_lossy().to_string()),
            parent_entry_id: pin.clone(),
            first_kept_entry_id: first_kept_entry_id.clone(),
            retention: self.retention,
            by: self.by,
        };
        Ok(ForkPlan {
            payload,
            prefix,
            reserved_ids,
            parent_entry_id: pin,
            first_kept_entry_id,
            clamp,
        })
    }

    fn window(&self, view: &[FileEntry]) -> (Vec<FileEntry>, Option<String>) {
        let (start, clamp) = match &self.span {
            ForkSpan::Whole => (0, None),
            ForkSpan::TailEntries(count) => {
                let count = usize::try_from(*count).unwrap_or(usize::MAX);
                let start = view.len().saturating_sub(count);
                let clamp = (count > view.len()).then(|| {
                    format!(
                        "tail of {count} entries clamped to the parent's {}",
                        view.len()
                    )
                });
                (start, clamp)
            }
            ForkSpan::FromEntry(id) => {
                let start = view
                    .iter()
                    .position(|entry| entry.id() == Some(id.as_str()))
                    .unwrap_or(0);
                (start, None)
            }
            ForkSpan::TailMessages(count) => {
                let target = usize::try_from(*count).unwrap_or(usize::MAX);
                if target == 0 {
                    (
                        view.len(),
                        Some("tail of 0 messages keeps no rows".to_string()),
                    )
                } else {
                    let visible = view
                        .iter()
                        .filter(|entry| is_request_visible_message(entry))
                        .count();
                    let mut seen = 0usize;
                    let mut start = 0usize;
                    for (position, entry) in view.iter().enumerate().rev() {
                        if !is_request_visible_message(entry) {
                            continue;
                        }
                        seen += 1;
                        if seen >= target {
                            start = position;
                            break;
                        }
                    }
                    let clamp = (target > visible).then(|| {
                        format!("tail of {target} messages clamped to the parent's {visible}")
                    });
                    (start, clamp)
                }
            }
            ForkSpan::TailTurns(count) => {
                let target = usize::try_from(*count).unwrap_or(usize::MAX);
                if target == 0 {
                    (
                        view.len(),
                        Some("tail of 0 turns keeps no rows".to_string()),
                    )
                } else {
                    let turns = view
                        .iter()
                        .filter(|entry| is_user_turn_entry(entry))
                        .count();
                    let mut seen = 0usize;
                    let mut start = 0usize;
                    for (position, entry) in view.iter().enumerate().rev() {
                        if !is_user_turn_entry(entry) {
                            continue;
                        }
                        seen += 1;
                        if seen >= target {
                            start = position;
                            break;
                        }
                    }
                    let clamp = (target > turns)
                        .then(|| format!("tail of {target} turns clamped to the parent's {turns}"));
                    (start, clamp)
                }
            }
        };
        (
            view[start..]
                .iter()
                .filter(|entry| !borrow_excluded(entry))
                .cloned()
                .collect(),
            clamp,
        )
    }
}

/// One resolved fork, as written by the child and read back at load.
#[derive(Debug, Clone, PartialEq)]
pub struct ForkPlan {
    pub payload: ContextForkEntry,
    pub prefix: Vec<FileEntry>,
    pub reserved_ids: Vec<String>,
    pub parent_entry_id: String,
    pub first_kept_entry_id: Option<String>,
    /// Set when the requested span was longer than the parent path.
    pub clamp: Option<String>,
}

impl ForkPlan {
    /// The single row the shared child's file gains. The caller supplies the
    /// entry base the writer already minted; a bare row is not appendable.
    #[must_use]
    pub fn row(&self, base: EntryBase) -> FileEntry {
        debug_assert!(
            base.id.as_deref().is_some_and(|id| !id.is_empty())
                && base.timestamp.as_deref().is_some_and(|ts| !ts.is_empty()),
            "a fork row needs a minted id and a timestamp"
        );
        FileEntry::ContextFork {
            payload: self.payload.clone(),
            base,
        }
    }
}

/// Why a plan was refused. Plan-time rejection is the only strict arm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForkError {
    ParentUnreadable {
        session: String,
        cause: String,
    },
    PointNotOnPath {
        entry: String,
        leaf: Option<String>,
    },
    NoLeaf {
        session: String,
    },
    UnsupportedParentVersion {
        session: String,
        version: u32,
    },
    ParentPathCycle {
        session: String,
    },
    MalformedForkRow {
        row_id: Option<String>,
        reason: String,
    },
    ChainTooDeep {
        depth: usize,
    },
    BorrowCycle {
        chain: Vec<String>,
    },
}

impl fmt::Display for ForkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ParentUnreadable { session, cause } => {
                write!(f, "cannot read parent session {session}: {cause}")
            }
            Self::PointNotOnPath { entry, leaf } => write!(
                f,
                "fork point {entry} is not on the parent path to {}",
                leaf.as_deref().unwrap_or("<no leaf>")
            ),
            Self::NoLeaf { session } => {
                write!(f, "parent session {session} has no leaf to fork at")
            }
            Self::UnsupportedParentVersion { session, version } => write!(
                f,
                "parent session {session} is format v{version}; borrowing needs v{MIN_FORK_PARENT_VERSION} or newer"
            ),
            Self::ParentPathCycle { session } => {
                write!(f, "parent session {session} has a cyclic entry path")
            }
            Self::MalformedForkRow { row_id, reason } => write!(
                f,
                "malformed context_fork row {}: {reason}",
                row_id.as_deref().unwrap_or("<no id>")
            ),
            Self::ChainTooDeep { depth } => {
                write!(f, "context fork chain exceeds {depth} hops")
            }
            Self::BorrowCycle { chain } => {
                write!(f, "context fork cycle: {}", chain.join(" -> "))
            }
        }
    }
}

impl std::error::Error for ForkError {}

/// One session's own rows, read without composing.
pub trait ForkSource: Send + Sync {
    /// # Errors
    ///
    /// Returns [`ForkError::ParentUnreadable`] when the session's rows cannot
    /// be located or read.
    fn rows(&self, session: &SessionRef) -> Result<Vec<FileEntry>, ForkError>;
}

/// The filesystem source used by managers and the daemon.
pub struct FileForkSource {
    sessions_dir: PathBuf,
}

impl FileForkSource {
    #[must_use]
    pub fn new(sessions_dir: impl Into<PathBuf>) -> Self {
        Self {
            sessions_dir: sessions_dir.into(),
        }
    }

    #[must_use]
    pub fn with_arc(sessions_dir: impl Into<PathBuf>) -> Arc<dyn ForkSource> {
        Arc::new(Self::new(sessions_dir))
    }
}

impl ForkSource for FileForkSource {
    fn rows(&self, session: &SessionRef) -> Result<Vec<FileEntry>, ForkError> {
        let path = session.path.clone().unwrap_or_else(|| {
            self.sessions_dir
                .join(format!("{}.jsonl", session.session_id))
        });
        super::read::read_entries(&path).map_err(|error| ForkError::ParentUnreadable {
            session: session.session_id.clone(),
            cause: format!("{}: {error}", path.display()),
        })
    }
}

/// One borrowed row and the session it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct BorrowedEntry {
    pub session: String,
    pub entry: FileEntry,
}

/// A hop whose rows could not be resolved. The child still opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnresolvedFork {
    pub session: String,
    pub missing: String,
    pub reason: String,
}

/// One id addressable from both an origin and the child.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForkCollision {
    pub id: String,
    pub detail: String,
}

/// The borrowed prefix plus what composition could not resolve.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Composed {
    pub prefix: Vec<BorrowedEntry>,
    pub unresolved: Vec<UnresolvedFork>,
    pub collisions: Vec<ForkCollision>,
    pub hops: usize,
    /// The fork payload this composition resolved from the child's own rows.
    pub fork: Option<ContextForkEntry>,
}

impl Composed {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.prefix.is_empty()
    }

    /// Every borrowed id, deduplicated: the child's generator must never mint one.
    #[must_use]
    pub fn reserved_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .prefix
            .iter()
            .filter_map(|borrowed| borrowed.entry.id().map(str::to_owned))
            .collect();
        ids.sort();
        ids.dedup();
        ids
    }
}

/// What composition could not resolve, for the tree and history surfaces.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForkStatus {
    pub unresolved: Vec<UnresolvedFork>,
    pub collisions: Vec<ForkCollision>,
    pub hops: usize,
    pub parent: Option<String>,
}

impl Composed {
    /// `None` only when there is no fork; a clean fork still reports its
    /// parent and hop count, and unresolved/collision lists are empty.
    #[must_use]
    pub fn status(&self) -> Option<ForkStatus> {
        self.fork.as_ref().map(|fork| ForkStatus {
            unresolved: self.unresolved.clone(),
            collisions: self.collisions.clone(),
            hops: self.hops,
            parent: Some(fork.parent_session_id.clone()),
        })
    }
}

/// Resolve the newest fork on this session's active branch, recursively.
///
/// Composition never fails: a missing hop, a stale pin, or a malformed row is
/// reported in [`Composed::unresolved`] and the rows that do resolve are kept.
#[must_use]
pub fn compose(own: &[FileEntry], source: &dyn ForkSource) -> Composed {
    let Some(fork) = fork_row_on_branch(own) else {
        return Composed::default();
    };
    let mut visited = HashSet::new();
    if let Some(header) = own.iter().find_map(|entry| match entry {
        FileEntry::Header { header } => Some(header),
        _ => None,
    }) {
        visited.insert(header.id.clone());
    }
    let mut composed = Composed::default();
    compose_hop(
        fork,
        source,
        &mut visited,
        1,
        &mut composed,
        &own_id_set(own),
    );
    composed
}

fn compose_hop(
    fork: ForkRow,
    source: &dyn ForkSource,
    visited: &mut HashSet<String>,
    depth: usize,
    composed: &mut Composed,
    own_ids: &HashSet<String>,
) {
    let payload = match fork {
        ForkRow::Malformed { id, reason } => {
            composed.unresolved.push(UnresolvedFork {
                session: "<unknown>".to_string(),
                missing: id.unwrap_or_else(|| "context_fork".to_string()),
                reason,
            });
            return;
        }
        ForkRow::Typed(payload) => {
            if composed.fork.is_none() {
                composed.fork = Some(payload.clone());
            }
            payload
        }
    };
    if depth > MAX_FORK_DEPTH {
        composed.unresolved.push(UnresolvedFork {
            session: payload.parent_session_id.clone(),
            missing: payload.parent_entry_id,
            reason: format!("context fork chain exceeds {MAX_FORK_DEPTH} hops"),
        });
        return;
    }
    if !valid_session_id(&payload.parent_session_id)
        || payload
            .parent_session_path
            .as_deref()
            .is_some_and(|path| !valid_parent_path(path))
    {
        composed.unresolved.push(UnresolvedFork {
            session: payload.parent_session_id.clone(),
            missing: payload.parent_entry_id,
            reason: "context fork names an invalid parent session".to_string(),
        });
        return;
    }
    let session = SessionRef::new(
        payload.parent_session_id.clone(),
        payload.parent_session_path.as_ref().map(PathBuf::from),
    );
    let identity = session.path.as_ref().map_or_else(
        || session.session_id.clone(),
        |path| path.to_string_lossy().to_string(),
    );
    if !visited.insert(identity) {
        composed.unresolved.push(UnresolvedFork {
            session: session.session_id,
            missing: payload.parent_entry_id,
            reason: "context fork cycle".to_string(),
        });
        return;
    }
    let rows = match source.rows(&session) {
        Ok(rows) => rows,
        Err(error) => {
            composed.unresolved.push(UnresolvedFork {
                session: session.session_id.clone(),
                missing: session.path.as_ref().map_or_else(
                    || payload.parent_session_path.clone().unwrap_or_default(),
                    |path| path.to_string_lossy().to_string(),
                ),
                reason: error.to_string(),
            });
            return;
        }
    };
    let version = header_version(&rows);
    if version.is_none_or(|version| version < MIN_FORK_PARENT_VERSION) {
        composed.unresolved.push(UnresolvedFork {
            session: session.session_id,
            missing: payload.parent_entry_id,
            reason: format!(
                "parent format v{} cannot be borrowed (needs v{MIN_FORK_PARENT_VERSION}+)",
                version.map_or_else(|| "?".to_string(), |version| version.to_string())
            ),
        });
        return;
    }
    // Compose the parent's own inherited prefix first: the window below is
    // taken from the view that prefix completes.
    let parent_fork = fork_row_on_branch(&rows);
    let parent_pin = match &parent_fork {
        Some(ForkRow::Typed(payload)) => Some(payload.parent_entry_id.clone()),
        _ => None,
    };
    if let Some(parent_fork) = parent_fork {
        compose_hop(parent_fork, source, visited, depth + 1, composed, own_ids);
    }
    let connect_to = composed
        .prefix
        .last()
        .and_then(|borrowed| borrowed.entry.id())
        .map(str::to_owned);
    let mut parent_rows: Vec<FileEntry> = composed
        .prefix
        .iter()
        .map(|borrowed| borrowed.entry.clone())
        .collect();
    parent_rows.extend(match &parent_pin {
        Some(pin) => attach(rows.clone(), connect_to.as_deref(), pin),
        None => rows.clone(),
    });
    let Some(view) = view_entries(&parent_rows, &payload.parent_entry_id) else {
        let leaf = active_leaf(&rows);
        composed.prefix.clear();
        composed.unresolved.push(UnresolvedFork {
            session: session.session_id,
            missing: payload.parent_entry_id,
            reason: format!(
                "pinned entry is not in the parent's view at {}",
                leaf.as_deref().unwrap_or("<no leaf>")
            ),
        });
        return;
    };
    let start = payload
        .first_kept_entry_id
        .as_deref()
        .and_then(|id| view.iter().position(|entry| entry.id() == Some(id)))
        .unwrap_or(0);
    let kept = chain(&view[start..], None);
    for entry in &kept {
        if let Some(id) = entry.id() {
            if own_ids.contains(id) {
                composed.collisions.push(ForkCollision {
                    id: id.to_string(),
                    detail: "borrowed id is also an own id; owned rows win the lookup".to_string(),
                });
            }
        }
    }
    let inherited: HashMap<String, String> = composed
        .prefix
        .iter()
        .filter_map(|borrowed| {
            borrowed
                .entry
                .id()
                .map(|id| (id.to_string(), borrowed.session.clone()))
        })
        .collect();
    composed.prefix = kept
        .into_iter()
        .map(|entry| {
            let origin = entry
                .id()
                .and_then(|id| inherited.get(id).cloned())
                .unwrap_or_else(|| session.session_id.clone());
            BorrowedEntry {
                session: origin,
                entry,
            }
        })
        .collect();
    composed.hops = composed.hops.max(depth);
}

/// The parent's composed view at `pin`, as the record rows to borrow.
///
/// Walks the parent's own composition (its patches and its inherited prefix
/// included) and returns the rows the request carried, in request order: the
/// messages the walk kept, with the settings rows that stood beside them. A
/// `changes`-styled row keeps its record row, which is what the parent's walk
/// sent before the change existed.
fn view_entries(rows: &[FileEntry], pin: &str) -> Option<Vec<FileEntry>> {
    let records = crate::session::view::rows_without_header(rows);
    let inputs: Vec<pa_types::session_view::InputRow> = records
        .iter()
        .cloned()
        .map(pa_types::session_view::InputRow::owned)
        .collect();
    let view = crate::session::view::from_log(&inputs, Some(pin), &[]);
    let reached = view.rows.iter().any(|row| {
        row.entry.id() == Some(pin)
            && matches!(
                row.place,
                pa_types::session_view::Place::InView { .. }
                    | pa_types::session_view::Place::NotSent
                    | pa_types::session_view::Place::Applied
            )
    });
    if !reached {
        return None;
    }
    let live: Vec<(u32, usize)> = view
        .rows
        .iter()
        .filter_map(|row| match row.place {
            pa_types::session_view::Place::InView { position } => Some((position, row.index)),
            _ => None,
        })
        .collect();
    let mut ordered: Vec<(u32, usize, &FileEntry)> = Vec::new();
    for row in &view.rows {
        if borrow_excluded(&row.entry) {
            continue;
        }
        match row.place {
            pa_types::session_view::Place::InView { position } => {
                ordered.push((position, row.index, &row.entry));
            }
            pa_types::session_view::Place::NotSent => {
                let anchor = live
                    .iter()
                    .filter(|(_, index)| *index < row.index)
                    .map(|(position, _)| position + 1)
                    .max()
                    .unwrap_or(0);
                ordered.push((anchor, row.index, &row.entry));
            }
            pa_types::session_view::Place::Applied => {
                ordered.push((row.view_position.unwrap_or(0), row.index, &row.entry));
            }
            _ => {}
        }
    }
    ordered.sort_by_key(|(anchor, index, _)| (*anchor, *index));
    Some(
        ordered
            .into_iter()
            .map(|(_, _, entry)| entry.clone())
            .collect(),
    )
}

/// A row a borrow never copies: the header belongs to the parent, and a fork
/// row is the parent's own link to *its* parent. A commit row is not content;
/// the window it produced is already what the borrow takes.
fn borrow_excluded(entry: &FileEntry) -> bool {
    match entry {
        FileEntry::Header { .. } | FileEntry::ContextFork { .. } => true,
        // A commit names rows by id: the view it produced is already what the
        // borrow takes. A `changes` row carries text no row does, so it stays.
        FileEntry::ContextEdit { payload, .. } => payload.patch.is_some(),
        _ => false,
    }
}

/// Re-chain borrowed rows in the order they are read, so the child walks them
/// as one request: each row's `parentId` becomes the row before it.
fn chain(entries: &[FileEntry], connect_to: Option<&str>) -> Vec<FileEntry> {
    let mut previous = connect_to.map(str::to_owned);
    entries
        .iter()
        .map(|entry| {
            let id = entry.id().map(str::to_owned);
            let chained = reparent(entry.clone(), previous.as_deref());
            previous = id;
            chained
        })
        .collect()
}

fn own_id_set(own: &[FileEntry]) -> HashSet<String> {
    own.iter()
        .filter_map(|entry| entry.id().map(str::to_owned))
        .collect()
}

/// Connect a child's own rows to a resolved prefix: the newest fork row's
/// parent becomes `connect_to`. Own rows are otherwise untouched.
#[must_use]
pub fn attach(
    own: Vec<FileEntry>,
    connect_to: Option<&str>,
    parent_entry_id: &str,
) -> Vec<FileEntry> {
    let mut attached = own;
    let target = attached.iter().rposition(|entry| {
        matches!(entry, FileEntry::ContextFork { payload: row, .. }
            if row.parent_entry_id == parent_entry_id)
    });
    if let Some(index) = target {
        let entry = attached[index].clone();
        attached[index] = reparent(entry, connect_to);
    }
    attached
}

/// The last borrowed entry's id.
#[must_use]
pub fn last_id(prefix: &[FileEntry]) -> Option<&str> {
    prefix.last().and_then(|entry| entry.id())
}

/// Rewrite one entry's `parentId` through its own JSON, preserving every other
/// field verbatim.
#[must_use]
pub fn reparent(entry: FileEntry, parent: Option<&str>) -> FileEntry {
    if entry.parent_id() == parent {
        return entry;
    }
    let Ok(mut value) = serde_json::to_value(&entry) else {
        return entry;
    };
    let Some(object) = value.as_object_mut() else {
        return entry;
    };
    object.insert(
        "parentId".to_string(),
        parent.map_or(serde_json::Value::Null, |id| {
            serde_json::Value::from(id.to_string())
        }),
    );
    serde_json::from_value(value).unwrap_or(entry)
}

/// The newest fork row on this session's active branch.
#[must_use]
pub fn fork_row_on_branch(own: &[FileEntry]) -> Option<ForkRow> {
    let leaf = active_leaf(own);
    let path = match leaf.as_deref().and_then(|leaf| path_to_entry(own, leaf)) {
        Some(path) => path,
        None => (0..own.len()).collect(),
    };
    path.iter()
        .rev()
        .find_map(|index| fork_row_of(&own[*index]))
}

fn fork_row_of(entry: &FileEntry) -> Option<ForkRow> {
    match entry {
        FileEntry::ContextFork { payload, .. } => Some(ForkRow::Typed(payload.clone())),
        FileEntry::Unknown { rest }
            if rest.get("type").and_then(serde_json::Value::as_str) == Some("context_fork") =>
        {
            Some(ForkRow::Malformed {
                id: rest
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned),
                reason: "row payload could not be decoded".to_string(),
            })
        }
        _ => None,
    }
}

/// One fork row in either its typed or its degraded form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForkRow {
    Typed(ContextForkEntry),
    Malformed { id: Option<String>, reason: String },
}

/// The selected leaf, or the last entry id.
#[must_use]
pub fn active_leaf(rows: &[FileEntry]) -> Option<String> {
    for entry in rows.iter().rev() {
        if let FileEntry::Unknown { rest } = entry {
            if rest.get("type").and_then(serde_json::Value::as_str) == Some("branch_selection") {
                match rest.get("selectedLeaf") {
                    Some(serde_json::Value::Null) => return None,
                    Some(serde_json::Value::String(id))
                        if rows.iter().any(|row| row.id() == Some(id.as_str())) =>
                    {
                        return Some(id.clone());
                    }
                    // A selection that names an absent entry degrades to the
                    // last row instead of hiding the session.
                    _ => break,
                }
            }
        }
    }
    rows.iter().rev().find_map(|entry| {
        (!matches!(entry, FileEntry::Header { .. }))
            .then(|| entry.id().map(str::to_owned))
            .flatten()
    })
}

/// Entry indices from the root to `pin`, or `None` when it is off the path.
#[must_use]
pub fn path_to_entry(rows: &[FileEntry], pin: &str) -> Option<Vec<usize>> {
    let by_id: HashMap<&str, usize> = rows
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| entry.id().map(|id| (id, index)))
        .collect();
    let mut path = Vec::new();
    let mut visited = HashSet::new();
    let mut current = Some(*by_id.get(pin)?);
    while let Some(index) = current {
        if !visited.insert(index) {
            return None;
        }
        path.push(index);
        current = rows[index]
            .parent_id()
            .and_then(|parent| by_id.get(parent).copied());
    }
    path.reverse();
    Some(path)
}

fn require_borrowable_header(rows: &[FileEntry], session: &str) -> Result<(), ForkError> {
    let version = header_version(rows);
    match version {
        Some(version) if version >= MIN_FORK_PARENT_VERSION => Ok(()),
        Some(version) => Err(ForkError::UnsupportedParentVersion {
            session: session.to_string(),
            version,
        }),
        None => Err(ForkError::ParentUnreadable {
            session: session.to_string(),
            cause: "parent log has no readable header".to_string(),
        }),
    }
}

fn header_version(rows: &[FileEntry]) -> Option<u32> {
    rows.iter().find_map(|entry| match entry {
        FileEntry::Header { header } => header.version,
        _ => None,
    })
}

fn valid_parent_path(path: &str) -> bool {
    if path.is_empty() || path.contains('\0') {
        return false;
    }
    let path = std::path::Path::new(path);
    if path.components().any(|component| {
        matches!(
            component,
            std::path::Component::ParentDir | std::path::Component::CurDir
        )
    }) {
        return false;
    }
    path.is_absolute() || path.components().count() == 1
}

fn valid_session_id(id: &str) -> bool {
    !id.is_empty() && id != "." && id != ".." && !id.contains(['/', '\\', ':'])
}

fn last_entry_id(rows: &[FileEntry]) -> Option<String> {
    rows.iter().rev().find_map(|entry| {
        (!matches!(entry, FileEntry::Header { .. }))
            .then(|| entry.id().map(str::to_owned))
            .flatten()
    })
}

fn is_request_visible_message(entry: &FileEntry) -> bool {
    let FileEntry::Message { message, .. } = entry else {
        return false;
    };
    matches!(
        message,
        AgentMessage::User(_) | AgentMessage::Assistant(_) | AgentMessage::ToolResult(_)
    )
}

fn is_user_turn_entry(entry: &FileEntry) -> bool {
    let FileEntry::Message { message, .. } = entry else {
        return false;
    };
    matches!(
        message,
        AgentMessage::User(_)
            | AgentMessage::BashExecution(_)
            | AgentMessage::Custom(_)
            | AgentMessage::BranchSummary(_)
            | AgentMessage::CompactionSummary(_)
    )
}

/// Read one session's own rows for a fork.
///
/// # Errors
///
/// Returns the parent read error; composition turns it into `unresolved`.
pub fn read_own_rows(path: &Path) -> Result<Vec<FileEntry>, ForkError> {
    super::read::read_entries(path).map_err(|error| ForkError::ParentUnreadable {
        session: path.display().to_string(),
        cause: error.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(lines: &[&str]) -> Vec<FileEntry> {
        lines
            .iter()
            .map(|line| serde_json::from_str(line).expect("entry"))
            .collect()
    }

    fn header(id: &str) -> String {
        format!(
            r#"{{"type":"session","id":"{id}","version":4,"cwd":"/w","timestamp":"2026-01-01T00:00:00Z"}}"#
        )
    }

    fn user(id: &str, parent: &str, text: &str) -> String {
        let parent = if parent.is_empty() {
            "null".to_string()
        } else {
            format!(r#""{parent}""#)
        };
        format!(
            r#"{{"type":"message","id":"{id}","parentId":{parent},"timestamp":"2026-01-01T00:00:01Z","message":{{"role":"user","content":"{text}","timestamp":0}}}}"#
        )
    }

    fn assistant(id: &str, parent: &str) -> String {
        format!(
            r#"{{"type":"message","id":"{id}","parentId":"{parent}","timestamp":"2026-01-01T00:00:02Z","message":{{"role":"assistant","content":[],"api":"test","provider":"test","model":"m","usage":{{"input":1,"output":1,"cacheRead":0,"cacheWrite":0,"totalTokens":2,"cost":{{"input":0.0,"output":0.0,"cacheRead":0.0,"cacheWrite":0.0,"total":0.0}}}},"stopReason":"stop","timestamp":0}}}}"#
        )
    }

    fn fork_row(id: &str, parent: &str, parent_session: &str, pin: &str, kept: &str) -> String {
        let parent = if parent.is_empty() {
            "null".to_string()
        } else {
            format!(r#""{parent}""#)
        };
        format!(
            r#"{{"type":"context_fork","id":"{id}","parentId":{parent},"timestamp":"2026-01-01T00:00:03Z","parentSessionId":"{parent_session}","parentSessionPath":"/sessions/{parent_session}.jsonl","parentEntryId":"{pin}","firstKeptEntryId":"{kept}","retention":"shared","by":"agent"}}"#
        )
    }

    fn parent_rows() -> Vec<FileEntry> {
        parse(&[
            &header("p"),
            &user("u1", "", "one"),
            &assistant("a1", "u1"),
            &user("u2", "a1", "two"),
            &assistant("a2", "u2"),
        ])
    }

    fn child_rows(fork: &str) -> Vec<FileEntry> {
        parse(&[&header("c"), fork, &user("own", "f1", "own turn")])
    }

    struct MemorySource {
        rows: HashMap<String, Vec<FileEntry>>,
        broken: Option<String>,
    }

    impl MemorySource {
        fn new<I>(rows: I) -> Self
        where
            I: IntoIterator<Item = (&'static str, Vec<FileEntry>)>,
        {
            Self {
                rows: rows
                    .into_iter()
                    .map(|(id, rows)| (id.to_string(), rows))
                    .collect(),
                broken: None,
            }
        }

        fn broken(id: &str) -> Self {
            Self {
                rows: HashMap::new(),
                broken: Some(id.to_string()),
            }
        }
    }

    impl ForkSource for MemorySource {
        fn rows(&self, session: &SessionRef) -> Result<Vec<FileEntry>, ForkError> {
            if self.broken.as_deref() == Some(session.session_id.as_str()) {
                return Err(ForkError::ParentUnreadable {
                    session: session.session_id.clone(),
                    cause: "gone".to_string(),
                });
            }
            self.rows
                .get(&session.session_id)
                .cloned()
                .ok_or_else(|| ForkError::ParentUnreadable {
                    session: session.session_id.clone(),
                    cause: "absent".to_string(),
                })
        }
    }

    fn plan(span: ForkSpan) -> ForkPlan {
        ContextFork {
            parent: SessionRef::new("p", None),
            at: ForkPoint::Leaf,
            span,
            retention: ForkRetention::Shared,
            by: ForkAuthor::Agent,
        }
        .plan(&parent_rows(), Some("a2"))
        .expect("plan")
    }

    #[test]
    fn plan_pins_the_leaf_and_reserves_every_borrowed_id() {
        let plan = plan(ForkSpan::Whole);
        assert_eq!(plan.parent_entry_id, "a2");
        assert_eq!(plan.first_kept_entry_id.as_deref(), Some("u1"));
        assert_eq!(plan.prefix.len(), 4);
        assert_eq!(plan.reserved_ids, vec!["a1", "a2", "u1", "u2"]);
        let FileEntry::ContextFork { payload, .. } = plan.row(EntryBase {
            id: Some("f1".to_string()),
            parent_id: None,
            timestamp: Some("2026-01-01T00:00:00Z".to_string()),
            rest: pa_types::JsonMap::new(),
        }) else {
            panic!("expected a fork row");
        };
        assert_eq!(payload.parent_session_id, "p");
        assert_eq!(payload.parent_entry_id, "a2");
    }

    #[test]
    fn plan_tail_turns_keeps_the_last_turns_and_clamps_when_too_long() {
        let rows = parse(&[
            &header("p"),
            &user("u1", "", "one"),
            &assistant("a1", "u1"),
            &user("u2", "a1", "two"),
            &assistant("a2", "u2"),
            &user("u3", "a2", "three"),
            &assistant("a3", "u3"),
        ]);
        let two = ContextFork::shared_recent(SessionRef::new("p", None), 2)
            .plan(&rows, Some("a3"))
            .expect("plan");
        assert_eq!(two.first_kept_entry_id.as_deref(), Some("u2"));
        assert_eq!(two.prefix.len(), 4);
        let all = ContextFork::shared_recent(SessionRef::new("p", None), 9)
            .plan(&rows, Some("a3"))
            .expect("plan");
        assert_eq!(all.first_kept_entry_id.as_deref(), Some("u1"));
        assert_eq!(all.prefix.len(), 6);
    }

    #[test]
    fn tail_messages_counts_only_request_visible_messages_and_clamps() {
        let rows = parse(&[
            &header("p"),
            &user("u1", "", "one"),
            &assistant("a1", "u1"),
            r#"{"type":"context_edit","id":"e1","parentId":"a1","timestamp":"2026-01-01T00:00:03Z","changes":[]}"#,
            &user("u2", "e1", "two"),
            &assistant("a2", "u2"),
        ]);
        let plan = ContextFork {
            parent: SessionRef::new("p", None),
            at: ForkPoint::Leaf,
            span: ForkSpan::TailMessages(2),
            retention: ForkRetention::Shared,
            by: ForkAuthor::Agent,
        }
        .plan(&rows, Some("a2"))
        .expect("plan");
        assert_eq!(plan.first_kept_entry_id.as_deref(), Some("u2"));
        assert_eq!(plan.prefix.len(), 2, "the edit row is not request-visible");
        let clamped = ContextFork {
            parent: SessionRef::new("p", None),
            at: ForkPoint::Leaf,
            span: ForkSpan::TailMessages(9),
            retention: ForkRetention::Shared,
            by: ForkAuthor::Agent,
        }
        .plan(&rows, Some("a2"))
        .expect("plan");
        assert_eq!(clamped.first_kept_entry_id.as_deref(), Some("u1"));
        assert!(clamped.clamp.is_some());
    }

    #[test]
    fn plan_tail_entries_clamps_at_the_root() {
        let plan = plan(ForkSpan::TailEntries(50));
        assert_eq!(plan.prefix.len(), 4);
        let tail = plan_one(ForkSpan::TailEntries(2));
        assert_eq!(tail.first_kept_entry_id.as_deref(), Some("u2"));
    }

    fn plan_one(span: ForkSpan) -> ForkPlan {
        ContextFork {
            parent: SessionRef::new("p", None),
            at: ForkPoint::Leaf,
            span,
            retention: ForkRetention::Shared,
            by: ForkAuthor::Agent,
        }
        .plan(&parent_rows(), Some("a2"))
        .expect("plan")
    }

    #[test]
    fn a_zero_tail_keeps_nothing_and_an_over_long_tail_reports_the_clamp() {
        let zero = ContextFork {
            parent: SessionRef::new("p", None),
            at: ForkPoint::Leaf,
            span: ForkSpan::TailTurns(0),
            retention: ForkRetention::Shared,
            by: ForkAuthor::Agent,
        }
        .plan(&parent_rows(), Some("a2"))
        .expect("plan");
        assert!(zero.prefix.is_empty());
        assert!(zero.clamp.is_some());
        let long = plan_one(ForkSpan::TailTurns(9));
        assert!(long
            .clamp
            .as_deref()
            .unwrap_or_default()
            .contains("clamped"));
    }

    #[test]
    fn plan_refuses_a_point_off_the_path_and_an_empty_parent() {
        let off = ContextFork {
            parent: SessionRef::new("p", None),
            at: ForkPoint::Entry("nope".to_string()),
            span: ForkSpan::Whole,
            retention: ForkRetention::Shared,
            by: ForkAuthor::Agent,
        }
        .plan(&parent_rows(), Some("a2"))
        .unwrap_err();
        assert!(matches!(off, ForkError::PointNotOnPath { .. }));
        let header_only = parse(&[&header("p")]);
        let empty = ContextFork::shared_at_leaf(SessionRef::new("p", None))
            .plan(&header_only, None)
            .unwrap_err();
        assert!(matches!(empty, ForkError::NoLeaf { .. }));
        let headerless = ContextFork::shared_at_leaf(SessionRef::new("p", None))
            .plan(&[], None)
            .unwrap_err();
        assert!(matches!(headerless, ForkError::ParentUnreadable { .. }));
    }

    #[test]
    fn compose_prepends_the_pinned_parent_path() {
        let own = child_rows(&fork_row("f1", "c", "p", "a2", "u1"));
        let source = MemorySource::new([("p", parent_rows())]);
        let composed = compose(&own, &source);
        assert!(composed.unresolved.is_empty(), "{:?}", composed.unresolved);
        assert_eq!(composed.prefix.len(), 4);
        assert_eq!(composed.hops, 1);
        assert_eq!(
            composed
                .prefix
                .iter()
                .map(|borrowed| borrowed.entry.id().unwrap())
                .collect::<Vec<_>>(),
            vec!["u1", "a1", "u2", "a2"]
        );
        assert_eq!(composed.reserved_ids(), vec!["a1", "a2", "u1", "u2"]);
    }

    #[test]
    fn a_missing_parent_degrades_instead_of_failing() {
        let own = child_rows(&fork_row("f1", "c", "gone", "a2", "u1"));
        let composed = compose(&own, &MemorySource::broken("gone"));
        assert!(composed.prefix.is_empty());
        assert_eq!(composed.unresolved.len(), 1);
        assert_eq!(composed.unresolved[0].session, "gone");
    }

    #[test]
    fn a_stale_pin_degrades_and_keeps_the_own_rows_addressable() {
        let own = child_rows(&fork_row("f1", "c", "p", "ghost", "u1"));
        let composed = compose(&own, &MemorySource::new([("p", parent_rows())]));
        assert!(composed.prefix.is_empty());
        assert!(composed.unresolved[0]
            .reason
            .contains("not in the parent's view"));
    }

    #[test]
    fn composed_rows_walk_as_one_tree() {
        let own = child_rows(&fork_row("f1", "c", "p", "a2", "u1"));
        let source = MemorySource::new([("p", parent_rows())]);
        let composed = compose(&own, &source);
        let payload = composed.fork.clone().expect("fork payload");
        let mut rows: Vec<FileEntry> = composed
            .prefix
            .iter()
            .map(|borrowed| borrowed.entry.clone())
            .collect();
        rows.extend(attach(
            own,
            composed
                .prefix
                .last()
                .and_then(|borrowed| borrowed.entry.id()),
            &payload.parent_entry_id,
        ));
        let walk = crate::session::walk_history(&rows, Some("own"));
        assert_eq!(walk.messages().len(), 5);
        assert_eq!(
            walk.entries
                .iter()
                .map(|entry| entry.id.as_deref().unwrap_or("<inserted>"))
                .collect::<Vec<_>>(),
            vec!["u1", "a1", "u2", "a2", "own"]
        );
    }

    #[test]
    fn a_chain_composes_once_per_hop() {
        let grandparent = parse(&[&header("g"), &user("g1", "", "old"), &assistant("g2", "g1")]);
        let parent = parse(&[
            &header("p"),
            &fork_row("pf", "p", "g", "g2", "g1"),
            &user("u1", "pf", "one"),
            &assistant("a1", "u1"),
        ]);
        let own = child_rows(&fork_row("f1", "c", "p", "a1", "g1"));
        let source = MemorySource::new([("p", parent), ("g", grandparent)]);
        let composed = compose(&own, &source);
        assert!(composed.unresolved.is_empty(), "{:?}", composed.unresolved);
        assert_eq!(composed.hops, 2);
        assert_eq!(
            composed
                .prefix
                .iter()
                .map(|borrowed| borrowed.entry.id().unwrap())
                .collect::<Vec<_>>(),
            vec!["g1", "g2", "u1", "a1"]
        );
        assert_eq!(composed.prefix[0].session, "g");
        assert_eq!(composed.prefix[2].session, "p");
    }

    #[test]
    fn a_cycle_is_reported_and_never_loops() {
        let a = parse(&[
            &header("a"),
            &fork_row("af", "a", "b", "b1", "b1"),
            &user("a1", "af", "a turn"),
        ]);
        let b = parse(&[
            &header("b"),
            &fork_row("bf", "b", "a", "a1", "a1"),
            &user("b1", "bf", "b turn"),
        ]);
        let own = parse(&[&header("c"), &fork_row("cf", "c", "a", "a1", "a1")]);
        let source = MemorySource::new([("a", a), ("b", b)]);
        let composed = compose(&own, &source);
        assert!(
            composed
                .unresolved
                .iter()
                .any(|unresolved| unresolved.reason.contains("cycle")),
            "{:?}",
            composed.unresolved
        );
    }

    #[test]
    fn a_malformed_fork_row_is_unresolved_not_a_failure() {
        let own = parse(&[
            &header("c"),
            r#"{"type":"context_fork","id":"f1","parentId":null,"parentSessionId":"p"}"#,
        ]);
        let composed = compose(&own, &MemorySource::new(Vec::new()));
        assert_eq!(composed.unresolved.len(), 1);
        assert!(composed.unresolved[0]
            .reason
            .contains("could not be decoded"));
    }

    #[test]
    fn a_borrowed_id_collision_is_reported_and_owned_rows_win() {
        let fork = fork_row("f1", "c", "p", "a2", "u1");
        let own = parse(&[
            &header("c"),
            &fork,
            &user("u1", "f1", "child reuses a borrowed id"),
        ]);
        let composed = compose(&own, &MemorySource::new([("p", parent_rows())]));
        assert_eq!(composed.collisions.len(), 1);
        assert_eq!(composed.collisions[0].id, "u1");
        // Composition order puts the child's row last, so the walk's by-id map
        // resolves the owned row.
        let mut rows: Vec<FileEntry> = composed
            .prefix
            .iter()
            .map(|borrowed| borrowed.entry.clone())
            .collect();
        rows.extend(own);
        let path = path_to_entry(&rows, "u1").expect("path");
        assert_eq!(rows[*path.last().unwrap()].id(), Some("u1"));
        assert!(matches!(
            rows[*path.last().unwrap()],
            FileEntry::Message {
                message: AgentMessage::User(_),
                ..
            }
        ));
    }

    fn commit(id: &str, parent: &str, hide: &[&str], place: &[(&str, &str)]) -> String {
        let places: Vec<String> = place
            .iter()
            .map(|(id, after)| format!(r#"{{"id":"{id}","after":"{after}"}}"#))
            .collect();
        let hide: Vec<String> = hide.iter().map(|id| format!(r#""{id}""#)).collect();
        format!(
            r#"{{"type":"context_edit","id":"{id}","parentId":"{parent}","timestamp":"2026-01-01T00:00:04Z","by":"agent","patch":{{"hide":[{}],"place":[{}]}}}}"#,
            hide.join(","),
            places.join(",")
        )
    }

    /// A window that starts after a commit's `after` anchor carries neither the
    /// anchor nor the row the commit imported, so the commit stays out of the
    /// prefix and the child reads the parent's window as it stood.
    #[test]
    fn a_window_that_cuts_a_commits_anchor_carries_no_half_composition() {
        let parent = parse(&[
            &header("p"),
            &user("u0", "", "one"),
            &user("u1", "u0", "condensed away"),
            &user("s0", "u0", "condensed"),
            &commit("e1", "u1", &["u1"], &[("s0", "u0")]),
        ]);
        let view: Vec<String> = crate::session::walk_history(&parent, Some("e1"))
            .entries
            .iter()
            .filter_map(|entry| entry.id.clone())
            .collect();
        assert_eq!(view, vec!["u0", "s0"]);

        let plan = ContextFork {
            parent: SessionRef::new("p", None),
            at: ForkPoint::Leaf,
            span: ForkSpan::TailMessages(1),
            retention: ForkRetention::Shared,
            by: ForkAuthor::Agent,
        }
        .plan(&parent, Some("e1"))
        .expect("plan");
        assert_eq!(
            plan.prefix
                .iter()
                .map(|entry| entry.id().unwrap())
                .collect::<Vec<_>>(),
            vec!["s0"],
            "the window starts after the commit's anchor, so only the import is kept"
        );
        assert_eq!(plan.first_kept_entry_id.as_deref(), Some("s0"));

        let own = child_rows(&fork_row("f1", "c", "p", "e1", "s0"));
        let composed = compose(&own, &MemorySource::new([("p", parent)]));
        assert!(composed.unresolved.is_empty(), "{:?}", composed.unresolved);
        assert_eq!(
            composed
                .prefix
                .iter()
                .map(|borrowed| borrowed.entry.id().unwrap())
                .collect::<Vec<_>>(),
            vec!["s0"]
        );
        let mut rows: Vec<FileEntry> = composed
            .prefix
            .iter()
            .map(|borrowed| borrowed.entry.clone())
            .collect();
        rows.extend(attach(
            own,
            composed.prefix.last().and_then(|b| b.entry.id()),
            "e1",
        ));
        let walk = crate::session::walk_history(&rows, Some("own"));
        assert_eq!(
            walk.entries
                .iter()
                .map(|entry| entry.text.as_str())
                .collect::<Vec<_>>(),
            vec!["condensed", "own turn"],
            "the child reads the parent's window, not a half composition"
        );
        assert_eq!(walk.skipped_edits, 0, "no commit row rides in the prefix");
    }

    #[test]
    fn a_fork_borrows_the_parents_composed_view_not_its_derivation_path() {
        let parent = parse(&[
            &header("p"),
            &user("u0", "", "one"),
            &user("u1", "u0", "condensed away"),
            &user("s1", "u0", "condensed"),
            &user("u2", "u1", "two"),
            &commit("e1", "u2", &["u1"], &[("s1", "u0")]),
        ]);
        let view: Vec<String> = crate::session::walk_history(&parent, Some("e1"))
            .entries
            .iter()
            .filter_map(|entry| entry.id.clone())
            .collect();
        assert_eq!(view, vec!["u0", "s1", "u2"]);

        let own = child_rows(&fork_row("f1", "c", "p", "e1", "u0"));
        let composed = compose(&own, &MemorySource::new([("p", parent.clone())]));
        assert!(composed.unresolved.is_empty(), "{:?}", composed.unresolved);
        assert_eq!(
            composed
                .prefix
                .iter()
                .map(|borrowed| borrowed.entry.id().unwrap())
                .collect::<Vec<_>>(),
            view,
            "the borrowed prefix is the parent's view"
        );
        assert_eq!(
            composed.prefix[1].entry.parent_id(),
            Some("u0"),
            "the imported row is chained onto the row it followed"
        );
        assert_eq!(
            composed.prefix[2].entry.parent_id(),
            Some("s1"),
            "the row after the edit follows the import"
        );

        let plan = ContextFork::shared_at_leaf(SessionRef::new("p", None))
            .plan(&parent, Some("e1"))
            .expect("plan");
        assert_eq!(
            plan.prefix,
            composed
                .prefix
                .iter()
                .map(|b| b.entry.clone())
                .collect::<Vec<_>>()
        );
        assert_eq!(plan.first_kept_entry_id.as_deref(), Some("u0"));
        assert_eq!(plan.reserved_ids, vec!["s1", "u0", "u2"]);
    }
}
