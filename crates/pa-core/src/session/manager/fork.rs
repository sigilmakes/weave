//! The fork concern: the borrowed prefix, its composition cache, and the
//! reserved-id seed.

use super::{FileEntry, SessionManager};
use crate::session::fork::{
    attach, compose, fork_row_on_branch, last_id, BorrowedEntry, Composed, FileForkSource,
    ForkPlan, ForkRow, ForkStatus,
};

impl SessionManager {
    /// The rows the request walk runs on: the borrowed prefix followed by the
    /// session's own rows, or the own rows alone when no fork is installed.
    #[must_use]
    pub fn composed_rows(&self) -> &[FileEntry] {
        if self.borrowed_prefix.is_empty() {
            &self.file_entries
        } else {
            &self.composed
        }
    }

    /// The borrowed prefix alone, for provenance surfaces.
    #[must_use]
    pub fn borrowed_rows(&self) -> &[FileEntry] {
        &self.borrowed_prefix
    }

    /// Unresolved hops and id collisions from the last composition.
    #[must_use]
    pub fn fork_status(&self) -> Option<&ForkStatus> {
        self.fork_status.as_ref()
    }

    /// Resolve the newest fork on this session's branch from the parent files.
    /// A missing hop or malformed row is reported, never fatal.
    pub(crate) fn load_fork(&mut self) {
        let source = FileForkSource::new(self.session_dir.clone());
        let composed = compose(&self.file_entries, &source);
        self.install_composition(composed);
    }

    /// Install a composition computed elsewhere (the in-process seed path and
    /// tests). Ids are reserved before any further row is minted.
    pub fn install_composition(&mut self, composed: Composed) {
        self.borrowed_prefix = composed
            .prefix
            .iter()
            .map(|borrowed| borrowed.entry.clone())
            .collect();
        self.reserved_ids = composed.reserved_ids().into_iter().collect();
        self.fork_status = composed.status();
        self.rebuild_composed();
    }

    /// Seed an in-memory child from a plan without reading the parent file.
    ///
    /// # Errors
    ///
    /// Returns the row append error; the fork row is not installed then.
    pub fn seed_fork(&mut self, plan: &ForkPlan) -> std::io::Result<()> {
        self.reserved_ids = plan.reserved_ids.iter().cloned().collect();
        self.append_entry(plan.row())?;
        let mut composed = Composed {
            fork: Some(plan.payload.clone()),
            ..Composed::default()
        };
        for entry in &plan.prefix {
            composed.prefix.push(BorrowedEntry {
                session: plan.payload.parent_session_id.clone(),
                entry: entry.clone(),
            });
        }
        self.install_composition(composed);
        Ok(())
    }

    /// Rebuild the composed cache from the borrowed prefix and the own rows.
    pub(crate) fn rebuild_composed(&mut self) {
        if self.borrowed_prefix.is_empty() {
            self.composed.clear();
            self.composed_dirty = false;
            return;
        }
        let own = match fork_row_on_branch(&self.file_entries) {
            Some(ForkRow::Typed(payload)) => attach(
                self.file_entries.clone(),
                last_id(&self.borrowed_prefix),
                &payload.parent_entry_id,
            ),
            _ => self.file_entries.clone(),
        };
        self.composed.clear();
        self.composed.extend(self.borrowed_prefix.iter().cloned());
        self.composed.extend(own);
        self.composed_dirty = false;
    }

    pub(crate) fn mark_rows_changed(&mut self) {
        self.composed_dirty = true;
    }

    /// Keep the composed cache in step with one appended own row.
    pub(crate) fn push_composed_own(&mut self, entry: &FileEntry) {
        if self.borrowed_prefix.is_empty() {
            return;
        }
        if self.composed_dirty {
            self.rebuild_composed();
        }
        self.composed.push(entry.clone());
    }
}
