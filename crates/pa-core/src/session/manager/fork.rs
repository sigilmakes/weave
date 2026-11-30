//! The fork concern: the borrowed prefix, its composition cache, and the
//! reserved-id seed.

use super::ids::generate_id;
use super::{format_iso_now, EntryBase, FileEntry, SessionManager};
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

    /// The composed rows with their provenance, ready for [`super::view::from_log`].
    #[must_use]
    pub fn input_rows(&self) -> Vec<pa_types::session_view::InputRow> {
        let mut rows = Vec::with_capacity(self.borrowed_prefix.len() + self.file_entries.len());
        for (entry, origin) in self
            .borrowed_prefix
            .iter()
            .zip(self.borrowed_origins.iter())
        {
            rows.push(pa_types::session_view::InputRow {
                entry: entry.clone(),
                origin: origin.clone(),
            });
        }
        rows.extend(
            self.file_entries
                .iter()
                .cloned()
                .map(pa_types::session_view::InputRow::owned),
        );
        rows
    }

    /// The unresolved fork hops, in the view's own shape.
    #[must_use]
    pub fn unresolved_forks(&self) -> Vec<pa_types::session_view::Unresolved> {
        self.fork_status
            .as_ref()
            .map(|status| {
                status
                    .unresolved
                    .iter()
                    .map(|hop| pa_types::session_view::Unresolved {
                        session: hop.session.clone(),
                        missing: hop.missing.clone(),
                        reason: hop.reason.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default()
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
        self.install_composition(&composed);
    }

    /// Install a composition computed elsewhere (the in-process seed path and
    /// tests). Ids are reserved before any further row is minted.
    pub fn install_composition(&mut self, composed: &Composed) {
        self.borrowed_prefix = composed
            .prefix
            .iter()
            .map(|borrowed| borrowed.entry.clone())
            .collect();
        self.borrowed_origins = composed
            .prefix
            .iter()
            .map(|borrowed| pa_types::session_view::Origin::Borrowed {
                session: borrowed.session.clone(),
                entry: borrowed.entry.id().unwrap_or_default().to_string(),
            })
            .collect();
        self.reserved_ids = composed.reserved_ids().into_iter().collect();
        self.fork_status = composed.status().or_else(|| {
            (!composed.unresolved.is_empty() || !composed.collisions.is_empty()).then(|| {
                ForkStatus {
                    unresolved: composed.unresolved.clone(),
                    collisions: composed.collisions.clone(),
                    hops: composed.hops,
                    parent: None,
                }
            })
        });
        self.rebuild_composed();
    }

    /// Seed an in-memory child from a plan without reading the parent file.
    ///
    /// # Errors
    ///
    /// Returns the row append error; the fork row is not installed then.
    pub fn seed_fork(
        &mut self,
        plan: &ForkPlan,
        ancestor_prefix: &[BorrowedEntry],
    ) -> std::io::Result<()> {
        self.reserved_ids = plan.reserved_ids.iter().cloned().collect();
        let base = EntryBase {
            id: Some(generate_id(&self.by_id, &self.reserved_ids)),
            parent_id: self.leaf_id.clone(),
            timestamp: Some(format_iso_now()),
            rest: pa_types::JsonMap::new(),
        };
        self.append_entry(plan.row(base))?;
        let mut composed = Composed {
            fork: Some(plan.payload.clone()),
            ..Composed::default()
        };
        composed.prefix.extend(ancestor_prefix.iter().cloned());
        for entry in &plan.prefix {
            composed.prefix.push(BorrowedEntry {
                session: plan.payload.parent_session_id.clone(),
                entry: entry.clone(),
            });
        }
        self.install_composition(&composed);
        self.reserved_ids.extend(plan.reserved_ids.iter().cloned());
        self.reserved_ids.extend(
            ancestor_prefix
                .iter()
                .filter_map(|b| b.entry.id().map(str::to_owned)),
        );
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
            Some(ForkRow::Malformed { id, reason }) => {
                let parent = self
                    .fork_status
                    .as_ref()
                    .and_then(|status| status.parent.clone());
                let collisions = self
                    .fork_status
                    .as_ref()
                    .map(|status| status.collisions.clone())
                    .unwrap_or_default();
                let hops = self.fork_status.as_ref().map_or(0, |status| status.hops);
                self.fork_status = Some(ForkStatus {
                    unresolved: vec![crate::session::fork::UnresolvedFork {
                        session: parent.clone().unwrap_or_default(),
                        missing: id.unwrap_or_default(),
                        reason,
                    }],
                    collisions,
                    hops,
                    parent,
                });
                self.composed_dirty = false;
                return;
            }
            None => {
                self.borrowed_prefix.clear();
                self.borrowed_origins.clear();
                self.reserved_ids.clear();
                self.composed.clear();
                self.composed_dirty = false;
                self.fork_status = None;
                return;
            }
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
            return;
        }
        self.composed.push(entry.clone());
    }
}
