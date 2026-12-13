//! `SessionManager`: the stateful session writer (create/new/append/persist,
//! durable log persistence and index).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use pa_types::session::{
    AgentMessage, ChildUsageOrigin, EntryBase, FileEntry, GitContext, SessionHeader, SessionState,
    SessionStateStatus,
};

use super::CURRENT_SESSION_VERSION;

#[cfg(test)]
mod tests;

mod append;

mod persist;

mod queries;
use super::{build_session_context, SessionContext};

mod lifecycle;
use super::window;

mod metadata;

mod fork;

// `get_session_file_path` has zero external callers; the re-export keeps
// the pub path stable and avoids dead-code churn.
mod ids;
use ids::{create_session_id, generate_id};
pub use ids::{format_iso, format_iso_now, get_session_file_path};

#[cfg(test)]
#[path = "manager/media_tests.rs"]
mod media_tests;

mod header;
pub use header::read_session_header;
use header::{resolve_session_rlm_depth, root_rlm_depth_from_env};

mod git;
pub use git::capture_git_context;

/// Durable append target supplied by an embedding host.
/// Implementations preserve the complete entry envelope and return only after
/// the row is durable. They must not call back into the session manager.
pub trait SessionEntryWriter: Send + Sync {
    /// Commit the entry at the parent it already names and update its envelope
    /// to the stored identity. This is an explicit placement: a concurrent
    /// append must not rewrite the parent.
    ///
    /// # Errors
    /// Returns append contention, validation, or durability errors.
    fn append(&self, entry: &mut FileEntry) -> std::io::Result<()>;
    /// Commit an entry that must become the active leaf. A writer that owns the
    /// canonical leaf chooses the parent at commit time, so a concurrent append
    /// cannot strand this row on a sibling branch. Defaults to [`Self::append`].
    ///
    /// # Errors
    /// Returns append contention, validation, or durability errors.
    fn append_leaf(&self, entry: &mut FileEntry) -> std::io::Result<()> {
        self.append(entry)
    }
    /// Read committed rows through this manager's independent bounded cursor.
    ///
    /// # Errors
    /// Returns history replacement, validation, contention, or I/O errors.
    fn read_tail(
        &self,
        cursor: &mut crate::session_log::ReadCursor,
    ) -> std::io::Result<Vec<FileEntry>>;
}

/// A persist observer; must not break session writes (panics are contained).
pub type SessionPersistListener = Box<dyn Fn(&Path) + Send + Sync>;

#[derive(Default)]
pub struct NewSessionOptions {
    pub id: Option<String>,
    pub parent_session: Option<String>,
    pub rlm_depth: Option<u64>,
}

// The mirrored TS API shape is deliberate (the booleans are the
// product's own surface, not a refactor target).
#[allow(clippy::struct_excessive_bools)]
pub struct SessionManager {
    session_id: String,
    session_file: Option<PathBuf>,
    session_dir: PathBuf,
    cwd: PathBuf,
    persist: bool,
    /// Whether the manager carries a session directory of its own (any
    /// persisted manager, and the daemon's mirrored engine session): the
    /// session-owned artifacts resolve under it.
    session_dir_backed: bool,
    flushed: bool,
    append_ownership: super::window::AppendOwnership,
    file_entries: Vec<FileEntry>,
    /// Rows borrowed from a parent fork, in composed order. Never part of the
    /// child's own file and never compared by flush.
    borrowed_prefix: Vec<FileEntry>,
    borrowed_origins: Vec<pa_types::session_view::Origin>,
    /// The borrowed prefix followed by the own rows, materialised for the
    /// request walk. Empty and unused when no fork is installed.
    composed: Vec<FileEntry>,
    composed_dirty: bool,
    reserved_ids: std::collections::HashSet<String>,
    fork_status: Option<super::fork::ForkStatus>,
    window: Option<super::window::WindowedSessionStore>,
    by_id: HashMap<String, usize>,
    labels_by_id: HashMap<String, String>,
    label_timestamps_by_id: HashMap<String, String>,
    leaf_id: Option<String>,
    /// Exact worker-owned rows replayed by the current prompt admission.
    admitted_user_rows: std::collections::VecDeque<String>,
    admitted_custom_rows: std::collections::VecDeque<String>,
    persist_listeners: Vec<SessionPersistListener>,
    entry_writer: Option<std::sync::Arc<dyn SessionEntryWriter>>,
    standalone_log: Option<persist::StandaloneLog>,
    read_cursor: crate::session_log::ReadCursor,
}
