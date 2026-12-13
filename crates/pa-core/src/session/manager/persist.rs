//! Durable manager writes through the session-log core only.
use super::{FileEntry, SessionManager, SessionPersistListener};
use crate::session::media::MediaStore;
use crate::session_log::{Outcome, ReadCursor, SessionLog};
use std::io;
use std::time::Instant;

/// How a durable append relates to the canonical active leaf.
#[derive(Clone, Copy)]
pub(super) enum EntryPlacement {
    /// Keep the caller's explicit parent: an imported or retained row.
    Preserve,
    /// Let the writer choose the canonical leaf at commit time.
    Advance,
}

pub(super) struct StandaloneLog {
    log: SessionLog,
    cursor: ReadCursor,
    seq: u64,
    initialized: usize,
    pending: Option<(u64, FileEntry)>,
    initial_recover: Option<crate::session_log::Recover>,
    initial_pending: Option<(u64, FileEntry)>,
}

impl SessionManager {
    /// Route every new row through the host's durable log.
    pub fn set_entry_writer(&mut self, writer: std::sync::Arc<dyn super::SessionEntryWriter>) {
        self.entry_writer = Some(writer);
    }

    /// The media tree this manager's rows resolve under, when the manager
    /// carries a session directory. A purely in-memory manager has none.
    pub(super) fn media_store(&self) -> Option<MediaStore> {
        if !self.has_session_dir() {
            return None;
        }
        MediaStore::for_session_dir(&self.session_dir)
    }

    /// The on-disk form of one row about to be appended: media bytes move to
    /// their files and the row keeps a reference. The in-memory row is never
    /// changed, so every reader keeps the base64 it already consumes.
    fn disk_form(
        store: Option<&MediaStore>,
        session_id: &str,
        entry: &FileEntry,
    ) -> io::Result<Option<FileEntry>> {
        match store {
            Some(store) => store.externalize_entry(session_id, entry),
            None => Ok(None),
        }
    }

    pub(super) fn build_index(&mut self) {
        self.by_id.clear();
        self.labels_by_id.clear();
        self.label_timestamps_by_id.clear();
        self.leaf_id = None;
        for (index, entry) in self.file_entries.iter().enumerate() {
            if matches!(entry, FileEntry::Header { .. }) {
                continue;
            }
            if let FileEntry::Unknown { rest } = entry {
                if rest.get("type").and_then(serde_json::Value::as_str) == Some("branch_selection")
                {
                    match rest.get("selectedLeaf") {
                        Some(serde_json::Value::Null) => self.leaf_id = None,
                        Some(serde_json::Value::String(id))
                            if self.by_id.contains_key(id.as_str()) =>
                        {
                            self.leaf_id = Some(id.clone());
                        }
                        // A selection that names an absent entry (a borrowed id,
                        // or a row from a torn write) never hides the session.
                        _ => {}
                    }
                    continue;
                }
            }
            if let Some(id) = entry.id() {
                self.by_id.insert(id.to_owned(), index);
                self.leaf_id = Some(id.to_owned());
            }
            if let FileEntry::Label { payload, .. } = entry {
                if let Some(label) = &payload.label {
                    self.labels_by_id
                        .insert(payload.target_id.clone(), label.clone());
                    self.label_timestamps_by_id
                        .insert(payload.target_id.clone(), entry.timestamp().to_owned());
                } else {
                    self.labels_by_id.remove(&payload.target_id);
                    self.label_timestamps_by_id.remove(&payload.target_id);
                }
            }
        }
        if self.composed_dirty {
            self.rebuild_composed();
        }
    }

    fn notify_persist_listeners(&self) {
        if let Some(path) = &self.session_file {
            for listener in &self.persist_listeners {
                listener(path);
            }
        }
    }

    pub fn on_persist(&mut self, listener: SessionPersistListener) {
        self.persist_listeners.push(listener);
    }

    #[must_use]
    pub fn is_persisted(&self) -> bool {
        self.persist || self.entry_writer.is_some()
    }

    /// Bind the independent cursor captured with the authoritative startup seed.
    pub fn set_committed_cursor(&mut self, cursor: ReadCursor) {
        self.read_cursor = cursor;
    }

    /// Refresh committed history before inference or choosing an append parent.
    ///
    /// # Errors
    /// Returns log contention, replacement, checksum, ordering or I/O failures.
    ///
    /// # Panics
    /// Panics if a successful initial flush did not initialize the standalone log.
    pub fn refresh_committed_entries(&mut self) -> io::Result<()> {
        let store = self.media_store();
        let session_id = self.session_id.clone();
        let entries = if let Some(writer) = &self.entry_writer {
            writer.read_tail(&mut self.read_cursor)?
        } else if self.persist {
            self.flush_now()?;
            let state = self.standalone_log.as_mut().expect("flush initialized log");
            if let Some((seq, pending)) = &state.pending {
                let disk = Self::disk_form(store.as_ref(), &session_id, pending)?;
                let writable = disk.as_ref().unwrap_or(pending);
                let outcome = state
                    .log
                    .append_at_checked(*seq, writable, &state.cursor, Instant::now())
                    .map_err(io::Error::other)?;
                committed(outcome)?;
            }
            let rows = state
                .log
                .read_tail(&mut state.cursor, Instant::now())
                .map_err(io::Error::other)?;
            if let Some(row) = rows.last() {
                state.seq = row.seq;
            }
            rows.into_iter()
                .map(|row| serde_json::from_value(row.body).map_err(io::Error::from))
                .collect::<io::Result<Vec<_>>>()?
        } else {
            return Ok(());
        };
        let mut entries = entries;
        if let Some(store) = &store {
            for entry in &mut entries {
                store.hydrate_entry(entry);
            }
        }
        // An empty tail, or one that only repeats indexed rows, needs no
        // whole-history parent map. Refresh sits on the pre-inference and
        // pre-append path, so keep the no-op cheap.
        if !entries.iter().any(|entry| {
            !matches!(entry, FileEntry::Header { .. })
                && !entry.id().is_some_and(|id| self.by_id.contains_key(id))
        }) {
            return Ok(());
        }
        let mut changed = false;
        let selection_changed = entries.iter().any(|entry| {
            matches!(
                entry,
                FileEntry::Unknown { rest }
                    if rest.get("type").and_then(serde_json::Value::as_str)
                        == Some("branch_selection")
            )
        });
        let mut parents: std::collections::HashMap<String, Option<String>> = self
            .file_entries
            .iter()
            .filter_map(|entry| {
                entry
                    .id()
                    .map(|id| (id.to_owned(), entry.parent_id().map(str::to_owned)))
            })
            .collect();
        for entry in &entries {
            if let Some(id) = entry.id() {
                parents.insert(id.to_owned(), entry.parent_id().map(str::to_owned));
            }
        }
        let is_ancestor = |ancestor: &str, leaf: &str| {
            let mut current = Some(leaf.to_owned());
            let mut seen = std::collections::HashSet::new();
            while let Some(id) = current {
                if id == ancestor {
                    return true;
                }
                if !seen.insert(id.clone()) {
                    break;
                }
                current = parents.get(&id).cloned().flatten();
            }
            false
        };
        let mut active_leaf = self.leaf_id.clone();
        for entry in entries {
            if matches!(entry, FileEntry::Header { .. })
                || entry.id().is_some_and(|id| self.by_id.contains_key(id))
            {
                continue;
            }
            let id = entry.id().map(str::to_owned);
            let (advance_leaf, backfilled_ancestor) = match (id.as_deref(), active_leaf.as_deref())
            {
                (Some(id), Some(leaf)) => (is_ancestor(leaf, id), is_ancestor(id, leaf)),
                (Some(_), None) | (None, _) => (true, false),
            };
            if let Some(window) = &mut self.window {
                // A backfilled ancestor joins the active branch set; resetting
                // the leaf below keeps it from becoming the active tip.
                window.append_entry_with(entry.clone(), advance_leaf || backfilled_ancestor);
            }
            if advance_leaf {
                active_leaf.clone_from(&id);
            }
            self.file_entries.push(entry);
            self.mark_rows_changed();
            changed = true;
        }
        if changed {
            super::super::apply_child_usage_attributions(&mut self.file_entries);
            self.build_index();
            if !selection_changed {
                if let Some(leaf) = active_leaf.filter(|id| self.by_id.contains_key(id)) {
                    if let Some(window) = &mut self.window {
                        window.select_leaf(&leaf);
                    }
                    self.leaf_id = Some(leaf);
                }
            }
        }
        Ok(())
    }

    /// Persist the initial history without rewriting any existing row.
    ///
    /// # Errors
    /// Returns log contention, damage, mismatch or I/O errors; never repairs.
    ///
    /// # Panics
    /// Panics if an unresolved initial append has lost its retained recovery token.
    pub fn flush_now(&mut self) -> io::Result<()> {
        if !self.persist
            || self.entry_writer.is_some()
            || (self.standalone_log.is_some() && self.flushed)
        {
            return Ok(());
        }
        let store = self.media_store();
        let session_id = self.session_id.clone();
        let mut state = if let Some(state) = self.standalone_log.take() {
            state
        } else {
            let path = self.session_file.as_ref().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "persisted manager has no session path",
                )
            })?;
            if self.flushed {
                std::fs::metadata(path)?;
            }
            let dir = path.parent().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "session path has no parent")
            })?;
            let id = path.file_stem().and_then(|id| id.to_str()).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "session path has no UTF-8 id")
            })?;
            std::fs::create_dir_all(dir)?;
            let mut log = SessionLog::open(dir, id, Instant::now()).map_err(io::Error::other)?;
            let mut cursor = ReadCursor::default();
            let rows = log
                .read_tail(&mut cursor, Instant::now())
                .map_err(io::Error::other)?;
            if !self.flushed && !rows.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "new session target already contains a log",
                ));
            }
            if !self.flushed && rows.is_empty() {
                if let Some(FileEntry::Header { header }) = self.file_entries.first_mut() {
                    if header.git.is_none() {
                        header.git = super::capture_git_context(&self.cwd);
                    }
                }
            }
            let mut existing = rows
                .iter()
                .map(|row| serde_json::from_value(row.body.clone()).map_err(io::Error::from))
                .collect::<io::Result<Vec<FileEntry>>>()?;
            if let Some(store) = &store {
                for entry in &mut existing {
                    store.hydrate_entry(entry);
                }
            }
            super::super::apply_child_usage_attributions(&mut existing);
            if self.window.is_some() {
                if existing.first().map(serde_json::to_value).transpose()?
                    != self
                        .file_entries
                        .first()
                        .map(serde_json::to_value)
                        .transpose()?
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "session window header differs from durable log",
                    ));
                }
                self.standalone_log = Some(StandaloneLog {
                    initialized: self.file_entries.len(),
                    seq: rows.last().map_or(0, |row| row.seq),
                    log,
                    cursor,
                    pending: None,
                    initial_recover: None,
                    initial_pending: None,
                });
                return Ok(());
            }
            let shared = existing.len().min(self.file_entries.len());
            if serde_json::to_value(&existing[..shared])?
                != serde_json::to_value(&self.file_entries[..shared])?
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "existing session log differs from manager history",
                ));
            }
            if existing.len() > self.file_entries.len() {
                self.file_entries
                    .extend(existing.into_iter().skip(self.file_entries.len()));
                self.build_index();
            }
            StandaloneLog {
                initialized: rows.len(),
                seq: rows.last().map_or(0, |row| row.seq),
                log,
                cursor,
                pending: None,
                initial_recover: None,
                initial_pending: None,
            }
        };
        let mut foreign_added = false;
        let result = (|| {
            while state.initialized < self.file_entries.len() {
                let (seq, entry) = state
                    .initial_pending
                    .get_or_insert_with(|| {
                        (state.seq + 1, self.file_entries[state.initialized].clone())
                    })
                    .clone();
                let disk = Self::disk_form(store.as_ref(), &session_id, &entry)?;
                let writable = disk.as_ref().unwrap_or(&entry);
                let outcome = if let Some(recover) = &state.initial_recover {
                    recover.recover(Instant::now()).map_err(io::Error::other)?
                } else if state.initialized == 0 && !self.flushed {
                    state.log.append_first(writable, Instant::now())
                } else {
                    state
                        .log
                        .append_at_checked(seq, writable, &state.cursor, Instant::now())
                        .map_err(io::Error::other)?
                };
                let outcome = match outcome {
                    Outcome::Unknown { recover } => {
                        state.initial_recover = Some(recover);
                        state
                            .initial_recover
                            .as_ref()
                            .expect("recover retained")
                            .recover(Instant::now())
                            .map_err(io::Error::other)?
                    }
                    outcome => outcome,
                };
                if matches!(
                    &outcome,
                    Outcome::Committed { .. } | Outcome::NotWritten { .. }
                ) {
                    state.initial_recover = None;
                }
                committed(outcome)?;
                state.initial_pending = None;
                state.seq = state.seq.max(seq);
                state.initialized += 1;
                let rows = state
                    .log
                    .read_tail(&mut state.cursor, Instant::now())
                    .map_err(io::Error::other)?;
                for row in rows {
                    state.seq = row.seq;
                    let mut foreign: FileEntry = serde_json::from_value(row.body)?;
                    if let Some(store) = &store {
                        store.hydrate_entry(&mut foreign);
                    }
                    if matches!(foreign, FileEntry::Header { .. })
                        || foreign.id().is_some_and(|id| {
                            self.file_entries[..state.initialized]
                                .iter()
                                .any(|entry| entry.id() == Some(id))
                        })
                    {
                        continue;
                    }
                    self.file_entries.insert(state.initialized, foreign);
                    self.mark_rows_changed();
                    foreign_added = true;
                    state.initialized += 1;
                }
            }
            Ok(())
        })();
        if foreign_added {
            super::super::apply_child_usage_attributions(&mut self.file_entries);
            self.build_index();
        }
        self.standalone_log = Some(state);
        if result.is_ok() {
            self.flushed = true;
            self.notify_persist_listeners();
        }
        result
    }

    /// Refuse a row this session's log format cannot hold, before anything is
    /// written: that one write fails and the session stays usable.
    fn require_format(&self, entry: &FileEntry) -> io::Result<()> {
        let version = self.file_entries.first().and_then(|first| match first {
            FileEntry::Header { header } => header.version,
            _ => None,
        });
        super::super::check_row_version(entry, version)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))
    }

    pub(super) fn persist_entry(
        &mut self,
        entry: &mut FileEntry,
        placement: EntryPlacement,
    ) -> io::Result<()> {
        self.require_format(entry)?;
        let store = self.media_store();
        let session_id = self.session_id.clone();
        if let Some(writer) = &self.entry_writer {
            let Some(mut disk) = Self::disk_form(store.as_ref(), &session_id, entry)? else {
                return match placement {
                    EntryPlacement::Advance => writer.append_leaf(entry),
                    EntryPlacement::Preserve => writer.append(entry),
                };
            };
            match placement {
                EntryPlacement::Advance => writer.append_leaf(&mut disk)?,
                EntryPlacement::Preserve => writer.append(&mut disk)?,
            }
            adopt_envelope(entry, &disk)?;
            return Ok(());
        }
        if !self.persist {
            return Ok(());
        }
        self.flush_now()?;
        let mut state = self
            .standalone_log
            .take()
            .expect("flush initialized standalone log");
        let result = (|| {
            let rows = state
                .log
                .read_tail(&mut state.cursor, Instant::now())
                .map_err(io::Error::other)?;
            let mut changed = false;
            for row in rows {
                state.seq = row.seq;
                let mut read: FileEntry = serde_json::from_value(row.body)?;
                if let Some(store) = &store {
                    store.hydrate_entry(&mut read);
                }
                if state
                    .pending
                    .as_ref()
                    .is_some_and(|(seq, _)| *seq == row.seq)
                {
                    let pending = &state.pending.as_ref().expect("pending exists").1;
                    if serde_json::to_value(pending)? != serde_json::to_value(&read)? {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "pending session row was replaced",
                        ));
                    }
                } else {
                    if let Some(window) = &mut self.window {
                        window.append_entry(read.clone());
                    }
                    self.file_entries.push(read);
                    self.mark_rows_changed();
                    changed = true;
                }
            }
            if changed {
                self.build_index();
            }
            if let Some((_, pending)) = &state.pending {
                let payload = |row: &FileEntry| -> io::Result<serde_json::Value> {
                    let mut value = serde_json::to_value(row)?;
                    if let Some(object) = value.as_object_mut() {
                        for key in ["id", "parentId", "timestamp"] {
                            object.remove(key);
                        }
                    }
                    Ok(value)
                };
                if payload(pending)? != payload(entry)? {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "a different session append is pending; retry it first",
                    ));
                }
                *entry = pending.clone();
            } else {
                state.pending = Some((state.seq + 1, entry.clone()));
            }
            {
                let seq = state.pending.as_ref().expect("pending exists").0;
                let disk = Self::disk_form(store.as_ref(), &session_id, entry)?;
                let writable = disk.as_ref().unwrap_or(&*entry);
                let outcome = state
                    .log
                    .append_at_checked(seq, writable, &state.cursor, Instant::now())
                    .map_err(io::Error::other)?;
                if matches!(&outcome, Outcome::Busy { .. } | Outcome::NotWritten { .. }) {
                    state.pending = None;
                }
                committed(outcome)?;
                // Leave the independent read cursor before this commit. The next
                // refresh folds this row and every concurrent row, skipping our
                // already-published identity rather than losing foreign writes.
                state.seq = state.seq.max(seq);
            }
            state.pending = None;
            Ok(())
        })();
        self.standalone_log = Some(state);
        if result.is_ok() {
            if let Some(path) = &self.session_file {
                super::super::window_cache::committed(path, entry, self.append_ownership);
            }
            self.notify_persist_listeners();
        }
        result
    }
}

/// Take the envelope a host writer committed back into the hydrated row: a
/// writer assigns the stored identity, and the externalized reference it wrote
/// must not cost the in-memory row its bytes.
fn adopt_envelope(hydrated: &mut FileEntry, committed: &FileEntry) -> io::Result<()> {
    let mut value = serde_json::to_value(&*hydrated)?;
    let committed = serde_json::to_value(committed)?;
    let Some(object) = value.as_object_mut() else {
        return Ok(());
    };
    for key in ["id", "parentId", "timestamp"] {
        match committed.get(key) {
            Some(field) => {
                object.insert(key.to_string(), field.clone());
            }
            None => {
                object.remove(key);
            }
        }
    }
    *hydrated = serde_json::from_value(value)?;
    Ok(())
}

fn committed(outcome: Outcome) -> io::Result<()> {
    match outcome {
        Outcome::Committed { .. } => Ok(()),
        Outcome::Unknown { recover } => {
            match recover.recover(Instant::now()).map_err(io::Error::other)? {
                Outcome::Committed { .. } => Ok(()),
                other => Err(io::Error::other(format!(
                    "session append recovery: {other:?}"
                ))),
            }
        }
        Outcome::Busy { .. } => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "session log is busy",
        )),
        Outcome::NotWritten { reason } => Err(io::Error::other(format!(
            "session append not written: {reason:?}"
        ))),
    }
}

#[cfg(test)]
#[path = "persist_tests.rs"]
mod tests;
