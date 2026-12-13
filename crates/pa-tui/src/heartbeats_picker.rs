//! The `/heartbeats` management view (redesigned per the operator's
//! 2026-09-23 directive): a columned table, Enter opens the detail
//! drill-in and the management actions in the `/mcp` control pattern.
//! The table fills the full TUI width (the operator's 2026-09-24 ruling).

use std::cell::Cell;

use ratatui::style::Modifier;
use serde_json::Value;

use crate::editor::{Editor, EditorEvent};
use crate::keybindings::{format_key_text, KeybindingsManager};
use crate::menu_panel::{fill_row, hug_row, menu_list_layout, plain_cell, status_dot};
use crate::theme::{Theme, ThemeColor};
use crate::width::{str_width, truncate_line, wrap_text};
use crate::{Line, Span};

mod data;

pub use data::{
    default_heartbeat_name, format_timestamp, next_run_label, parse_heartbeat_job,
    parse_heartbeats, scope_heartbeats, session_label, single_line, sort_heartbeats, source_label,
    HeartbeatEntry, HeartbeatJob,
};

mod schedule;

pub use schedule::human_schedule;

mod render;

use render::{
    action_row, detail_block_lines, detail_pairs, error_line, hint_line, last_run_outcome,
    pane_header_lines, Columns,
};

const PREFERRED_VISIBLE: usize = 8;

/// Rows the list reserves outside its items (rule, title, blank, column
/// header, blank, hint, blank; the scroll-indicator row rides
/// `menu_list_layout`'s reservation, never counted twice).
const LIST_FRAME_ROWS: usize = 7;

/// The management-action vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeartbeatAction {
    Pause,
    Resume,
    Stop,
}

impl HeartbeatAction {
    /// The wire word (TS `heartbeat_manage` action values).
    #[must_use]
    pub fn as_wire(self) -> &'static str {
        match self {
            HeartbeatAction::Pause => "pause",
            HeartbeatAction::Resume => "resume",
            HeartbeatAction::Stop => "stop",
        }
    }
}

/// The pane's interactive mode: the columned list, or the selected heartbeat's detail drill-in.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Mode {
    List,
    /// The selected heartbeat's detail drill-in: the full prompt text,
    /// the created-by facts, and the action rows (`action_index` in
    /// their selection).
    Detail {
        heartbeat_id: String,
        action_index: usize,
    },
    /// The detail drill-in's prompt editor: the instruction draft owns
    /// the keys until Enter saves or Escape cancels.
    Edit {
        heartbeat_id: String,
    },
}

/// One selectable row of the detail drill-in: a management action or the
/// in-place prompt editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DetailAction {
    Manage(HeartbeatAction),
    EditPrompt,
}

/// One key press while the view is open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeartbeatsPickerAction {
    /// Esc / Ctrl+C / back on the list: close without acting.
    Close,
    /// Enter on an action row: the caller runs the management request.
    Manage {
        active_session_id: String,
        job_id: String,
        action: HeartbeatAction,
    },
    /// Enter in the prompt editor: the caller stores the exact draft.
    EditPrompt {
        active_session_id: String,
        job_id: String,
        prompt: String,
    },
    /// Navigation, editing, or prompt scrolling only.
    None,
}

/// The `/heartbeats` management view.
pub struct HeartbeatsPicker {
    /// The scoped, sorted catalog.
    heartbeats: Vec<HeartbeatEntry>,
    /// The selected heartbeat's job id.
    selected_heartbeat_id: Option<String>,
    mode: Mode,
    /// The last catalog fetch failure.
    fetch_error: Option<String>,
    /// The last management-action error.
    error: Option<String>,
    viewport_rows: usize,
    /// The detail prompt's first visible wrapped line.
    prompt_scroll: usize,
    /// The last render's maximum prompt scroll (clamped on page moves).
    prompt_max_scroll: Cell<usize>,
    /// The last render's visible prompt rows: the page step, so every
    /// wrapped line is reachable without a resize.
    prompt_view_rows: Cell<usize>,
    /// The prompt editor draft while [`Mode::Edit`] is active.
    edit_editor: Option<Editor>,
    /// The submitted draft held for a retry after a failed write.
    edit_draft: Option<String>,
}

/// The editor has no debug form; the pane's own state stays inspectable.
impl std::fmt::Debug for HeartbeatsPicker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeartbeatsPicker")
            .field("heartbeats", &self.heartbeats)
            .field("selected_heartbeat_id", &self.selected_heartbeat_id)
            .field("mode", &self.mode)
            .field("fetch_error", &self.fetch_error)
            .field("error", &self.error)
            .field("viewport_rows", &self.viewport_rows)
            .field("prompt_scroll", &self.prompt_scroll)
            .field("prompt_max_scroll", &self.prompt_max_scroll.get())
            .field("prompt_view_rows", &self.prompt_view_rows.get())
            .field("edit_draft", &self.edit_draft)
            .finish_non_exhaustive()
    }
}

impl HeartbeatsPicker {
    /// Build the view over a fetched (scoped, sorted) catalog.
    #[must_use]
    pub fn new(
        heartbeats: Vec<HeartbeatEntry>,
        fetch_error: Option<String>,
        preselect: Option<String>,
        viewport_rows: usize,
    ) -> Self {
        let mut picker = HeartbeatsPicker {
            heartbeats,
            selected_heartbeat_id: None,
            mode: Mode::List,
            fetch_error,
            error: None,
            viewport_rows,
            prompt_scroll: 0,
            prompt_max_scroll: Cell::new(0),
            prompt_view_rows: Cell::new(0),
            edit_editor: None,
            edit_draft: None,
        };
        // A carried selection (the dock's chosen row) survives the
        // open; anything else lands on the first row (TS default).
        picker.selected_heartbeat_id = preselect
            .filter(|id| picker.heartbeats.iter().any(|entry| &entry.job.id == id))
            .or_else(|| picker.heartbeats.first().map(|entry| entry.job.id.clone()));
        picker
    }

    /// A landed catalog refresh: replace the rows, clear the fetch
    /// error, and keep the selection when the job survived.
    pub fn apply_catalog(&mut self, heartbeats: Vec<HeartbeatEntry>, fetch_error: Option<String>) {
        self.heartbeats = heartbeats;
        self.fetch_error = fetch_error;
        let selected = self.selected_heartbeat_id.clone();
        self.conform_selection(selected.as_deref());
        self.dirty_conform_mode();
    }

    /// A management result: a stop removes the row, anything else
    /// replaces the job in place; the pane returns to the list.
    pub fn apply_managed_job(&mut self, updated: HeartbeatJob, stopped: bool) {
        if stopped {
            self.heartbeats.retain(|entry| entry.job.id != updated.id);
        } else if let Some(entry) = self
            .heartbeats
            .iter_mut()
            .find(|entry| entry.job.id == updated.id)
        {
            entry.job = updated;
        }
        let selected = self.selected_heartbeat_id.clone();
        self.conform_selection(selected.as_deref());
        self.mode = Mode::List;
        self.error = None;
        self.edit_editor = None;
        self.prompt_scroll = 0;
    }

    /// A landed prompt edit: replace the row's job and return to its
    /// detail, where the stored text now renders.
    pub fn apply_edited_job(&mut self, updated: HeartbeatJob) {
        let heartbeat_id = updated.id.clone();
        if let Some(entry) = self
            .heartbeats
            .iter_mut()
            .find(|entry| entry.job.id == updated.id)
        {
            entry.job = updated;
        }
        self.mode = Mode::Detail {
            heartbeat_id,
            action_index: 0,
        };
        self.error = None;
        self.edit_editor = None;
        self.edit_draft = None;
        self.prompt_scroll = 0;
    }

    /// Surface a management-action failure.
    pub fn set_action_error(&mut self, error: String) {
        self.error = Some(error);
        self.mode = Mode::List;
    }

    /// Surface a prompt-write failure without discarding the draft: the
    /// editor stays mounted for a retry.
    pub fn set_edit_error(&mut self, error: String) {
        self.error = Some(error);
        if let (Mode::Edit { .. }, Some(editor), Some(draft)) = (
            &self.mode,
            self.edit_editor.as_mut(),
            self.edit_draft.as_ref(),
        ) {
            editor.set_text(draft);
        }
    }

    /// A background-catalog refresh failure: the rows stay
    /// (stale-while-revalidate) and the failure renders until the next
    /// good refresh.
    pub fn set_fetch_error(&mut self, error: Option<String>) {
        self.fetch_error = error;
    }

    /// Return to the list pane without a job patch.
    pub fn back_to_list(&mut self) {
        self.mode = Mode::List;
        self.error = None;
        self.edit_editor = None;
        self.edit_draft = None;
    }

    /// Reset the selection to the first row when the selected job vanished.
    fn conform_selection(&mut self, selected: Option<&str>) {
        let exists =
            selected.is_some_and(|id| self.heartbeats.iter().any(|entry| entry.job.id == id));
        if !exists {
            self.selected_heartbeat_id = self.heartbeats.first().map(|entry| entry.job.id.clone());
        }
    }

    /// Drop a detail pane whose heartbeat vanished.
    fn dirty_conform_mode(&mut self) {
        let heartbeat_id = match self.mode.clone() {
            Mode::Detail { heartbeat_id, .. } | Mode::Edit { heartbeat_id } => heartbeat_id,
            Mode::List => return,
        };
        if !self
            .heartbeats
            .iter()
            .any(|entry| entry.job.id == heartbeat_id)
        {
            self.mode = Mode::List;
            self.edit_editor = None;
        }
    }

    /// The selected row's index (first when unset).
    fn selected_index(&self) -> usize {
        self.heartbeats
            .iter()
            .position(|entry| Some(&entry.job.id) == self.selected_heartbeat_id.as_ref())
            .unwrap_or(0)
    }

    fn find_entry(&self, id: &str) -> Option<&HeartbeatEntry> {
        self.heartbeats.iter().find(|entry| entry.job.id == id)
    }

    /// The action rows of one heartbeat: the pause/resume complement of
    /// its status, then stop.
    fn available_actions(entry: &HeartbeatEntry) -> Vec<(String, DetailAction, String)> {
        let mut actions = Vec::with_capacity(3);
        if entry.job.is_active() {
            actions.push((
                "Pause heartbeat".to_string(),
                DetailAction::Manage(HeartbeatAction::Pause),
                "Stop deliveries until resumed".to_string(),
            ));
        } else {
            actions.push((
                "Resume heartbeat".to_string(),
                DetailAction::Manage(HeartbeatAction::Resume),
                "Continue scheduled deliveries".to_string(),
            ));
        }
        actions.push((
            "Edit prompt".to_string(),
            DetailAction::EditPrompt,
            "Read or change the full instruction".to_string(),
        ));
        actions.push((
            "Stop heartbeat".to_string(),
            DetailAction::Manage(HeartbeatAction::Stop),
            "Permanently remove this heartbeat".to_string(),
        ));
        actions
    }

    /// One key id (TS `handleInput`, minus the busy gate: the session UI
    /// awaits the management request itself).
    pub fn handle_key(&mut self, key: &str, kb: &KeybindingsManager) -> HeartbeatsPickerAction {
        if key == "ctrl+c" {
            return HeartbeatsPickerAction::Close;
        }
        // The prompt editor owns every key while it is open: Escape and
        // Back cancel the draft, Enter hands the exact text to the caller.
        if let Mode::Edit { heartbeat_id } = self.mode.clone() {
            if kb.matches(key, "tui.select.cancel") || kb.matches(key, "app.modal.back") {
                self.mode = Mode::Detail {
                    heartbeat_id,
                    action_index: 0,
                };
                self.error = None;
                self.edit_editor = None;
                self.edit_draft = None;
                return HeartbeatsPickerAction::None;
            }
            let Some(mut editor) = self.edit_editor.take() else {
                self.mode = Mode::List;
                return HeartbeatsPickerAction::None;
            };
            let draft = editor.get_text();
            editor.handle_input(key);
            let submitted = editor
                .take_events()
                .into_iter()
                .find_map(|event| match event {
                    EditorEvent::Submitted(text) => Some(text),
                    _ => None,
                });
            let Some(prompt) = submitted else {
                self.edit_editor = Some(editor);
                return HeartbeatsPickerAction::None;
            };
            if prompt.trim().is_empty() {
                self.error = Some("Heartbeat instruction cannot be empty".to_string());
                editor.set_text(&draft);
                self.edit_draft = Some(draft);
                self.edit_editor = Some(editor);
                return HeartbeatsPickerAction::None;
            }
            let Some((active_session_id, job_id)) = self
                .find_entry(&heartbeat_id)
                .map(|entry| (entry.job.active_session_id.clone(), entry.job.id.clone()))
            else {
                self.mode = Mode::List;
                self.edit_editor = None;
                self.edit_draft = None;
                return HeartbeatsPickerAction::None;
            };
            // The submit cleared the editor; hold the draft so a failed
            // write restores it for a retry.
            self.edit_draft = Some(draft);
            let action = HeartbeatsPickerAction::EditPrompt {
                active_session_id,
                job_id,
                prompt,
            };
            self.edit_editor = Some(editor);
            return action;
        }
        if kb.matches(key, "tui.select.cancel") {
            return HeartbeatsPickerAction::Close;
        }
        // Back (left): the detail pane returns to the list, the list closes.
        if kb.matches(key, "app.modal.back") {
            if self.mode == Mode::List {
                return HeartbeatsPickerAction::Close;
            }
            self.mode = Mode::List;
            self.error = None;
            return HeartbeatsPickerAction::None;
        }
        // The detail prompt scrolls by page, and Home/End jump its ends.
        if matches!(self.mode, Mode::Detail { .. }) {
            if kb.matches(key, "tui.select.pageUp") || kb.matches(key, "tui.select.pageDown") {
                let page = self.prompt_view_rows.get().max(1);
                let direction = if kb.matches(key, "tui.select.pageUp") {
                    -1isize
                } else {
                    1
                };
                self.scroll_prompt(direction, page);
                return HeartbeatsPickerAction::None;
            }
            if kb.matches(key, "tui.select.top") {
                self.prompt_scroll = 0;
                return HeartbeatsPickerAction::None;
            }
            if kb.matches(key, "tui.select.bottom") {
                self.prompt_scroll = self.prompt_max_scroll.get();
                return HeartbeatsPickerAction::None;
            }
        }
        if kb.matches(key, "tui.select.up") || kb.matches(key, "tui.select.down") {
            let delta = if kb.matches(key, "tui.select.up") {
                -1isize
            } else {
                1
            };
            self.move_selection(delta);
            return HeartbeatsPickerAction::None;
        }
        if self.mode == Mode::List && kb.matches(key, "app.heartbeats.openSelected") {
            self.open_detail();
            return HeartbeatsPickerAction::None;
        }
        if kb.matches(key, "tui.select.confirm") {
            return self.confirm_selection(kb);
        }
        HeartbeatsPickerAction::None
    }

    /// Move the detail prompt's first visible line, clamped to the last
    /// render's overflow.
    fn scroll_prompt(&mut self, direction: isize, amount: usize) {
        let max = self.prompt_max_scroll.get();
        self.prompt_scroll = if direction < 0 {
            self.prompt_scroll.saturating_sub(amount)
        } else {
            self.prompt_scroll.saturating_add(amount).min(max)
        };
    }

    /// Move the selection: the list walks rows by job id, the detail
    /// pane walks its action rows by index.
    fn move_selection(&mut self, delta: isize) {
        match self.mode.clone() {
            Mode::List => {
                if self.heartbeats.is_empty() {
                    return;
                }
                let index = self.selected_index() as isize;
                let next = (index + delta).clamp(0, self.heartbeats.len() as isize - 1) as usize;
                self.selected_heartbeat_id = Some(self.heartbeats[next].job.id.clone());
            }
            Mode::Detail {
                heartbeat_id,
                action_index,
            } => {
                let Some(entry) = self.find_entry(&heartbeat_id) else {
                    return;
                };
                let count = Self::available_actions(entry).len();
                let next = (action_index as isize + delta).clamp(0, count as isize - 1) as usize;
                self.mode = Mode::Detail {
                    heartbeat_id,
                    action_index: next,
                };
            }
            Mode::Edit { .. } => {}
        }
    }

    /// Enter on the list opens the selected heartbeat's detail drill-in;
    /// Enter on an action row runs it.
    fn confirm_selection(&mut self, kb: &KeybindingsManager) -> HeartbeatsPickerAction {
        match self.mode.clone() {
            Mode::List => {
                self.open_detail();
                HeartbeatsPickerAction::None
            }
            Mode::Detail {
                heartbeat_id,
                action_index,
            } => {
                let Some(entry) = self.find_entry(&heartbeat_id) else {
                    self.mode = Mode::List;
                    return HeartbeatsPickerAction::None;
                };
                let actions = Self::available_actions(entry);
                let Some((_, action, _)) = actions.get(action_index) else {
                    return HeartbeatsPickerAction::None;
                };
                match action {
                    DetailAction::Manage(action) => HeartbeatsPickerAction::Manage {
                        active_session_id: entry.job.active_session_id.clone(),
                        job_id: entry.job.id.clone(),
                        action: *action,
                    },
                    DetailAction::EditPrompt => {
                        self.open_edit(kb);
                        HeartbeatsPickerAction::None
                    }
                }
            }
            Mode::Edit { .. } => HeartbeatsPickerAction::None,
        }
    }

    /// Open the selected heartbeat's detail drill-in.
    fn open_detail(&mut self) {
        let Some(id) = self.selected_heartbeat_id.clone() else {
            return;
        };
        if self.find_entry(&id).is_some() {
            self.mode = Mode::Detail {
                heartbeat_id: id,
                action_index: 0,
            };
            self.prompt_scroll = 0;
            self.edit_editor = None;
        }
    }

    /// Mount the prompt editor over the selected heartbeat's current
    /// instruction, with the same editor grammar as every other editable
    /// field.
    fn open_edit(&mut self, kb: &KeybindingsManager) {
        let Some(entry) = self
            .selected_heartbeat_id
            .as_deref()
            .and_then(|id| self.find_entry(id))
        else {
            return;
        };
        let heartbeat_id = entry.job.id.clone();
        let mut editor = Editor::new();
        editor.set_keybindings(kb.clone());
        editor.set_text(&entry.job.prompt);
        editor.clear_autocomplete_provider();
        self.mode = Mode::Edit { heartbeat_id };
        self.edit_editor = Some(editor);
        self.edit_draft = None;
        self.error = None;
        self.prompt_scroll = 0;
    }

    /// The list's visible-row budget (inline shape).
    fn visible_items(&self) -> usize {
        // Both error blocks render two rows each when present (the
        // fetch failure and the action failure stack in the footer).
        let reserved = LIST_FRAME_ROWS
            + match (self.error.is_some(), self.fetch_error.is_some()) {
                (true, true) => 4,
                (some, _) if some => 2,
                (_, true) => 2,
                _ => 0,
            };
        // The shared layout floors at one row; this view must never render past
        // its viewport, so a frame too short for any row renders none.
        if self.viewport_rows <= reserved {
            return 0;
        }
        menu_list_layout(
            Some(self.viewport_rows),
            PREFERRED_VISIBLE,
            self.heartbeats.len(),
            reserved,
            1,
        )
    }

    #[must_use]
    pub fn render(&self, theme: &Theme, width: usize, kb: &KeybindingsManager) -> Vec<Line> {
        match &self.mode {
            Mode::List => self.render_list(theme, width, kb),
            Mode::Detail {
                heartbeat_id,
                action_index,
            } => self.render_detail(theme, width, kb, heartbeat_id, *action_index),
            Mode::Edit { heartbeat_id } => self.render_edit(theme, width, kb, heartbeat_id),
        }
    }

    /// The list pane (the `/model` picker idiom over a columned table).
    fn render_list(&self, theme: &Theme, width: usize, kb: &KeybindingsManager) -> Vec<Line> {
        let counts: Vec<(ThemeColor, String)> = self.status_counts();
        let mut lines = pane_header_lines(theme, width, "Heartbeats", &counts, None);
        if self.heartbeats.is_empty() {
            lines.push(vec![
                Span::raw("  "),
                theme.fg_span(ThemeColor::Muted, "No running or paused heartbeats"),
            ]);
        } else {
            let columns = Columns::new(width, &self.heartbeats);
            lines.push(columns.header_row(theme, width));
            let selected = self.selected_index();
            let visible = self.visible_items();
            let start = selected
                .saturating_sub(visible / 2)
                .min(self.heartbeats.len().saturating_sub(visible));
            let end = (start + visible).min(self.heartbeats.len());
            let now = crate::agents_view_state::now_ms();
            for (index, entry) in self.heartbeats[start..end].iter().enumerate() {
                let is_selected = start + index == selected;
                lines.push(columns.entry_row(theme, width, entry, is_selected, now));
            }
            if visible > 0 && (start > 0 || end < self.heartbeats.len()) {
                lines.push(vec![
                    Span::raw("  "),
                    theme.fg_span(
                        ThemeColor::Muted,
                        format!("({}/{})", selected + 1, self.heartbeats.len()),
                    ),
                ]);
            }
        }
        lines.extend(self.pane_footer(theme, width, &Self::list_hint(kb)));
        // The budget math keeps every normal viewport exact; a terminal shorter
        // than the frame itself degrades by truncation — the pane never renders
        // past its allocated rows.
        lines.truncate(self.viewport_rows.max(1));
        lines
    }

    /// The active/paused counts for the title line's right-aligned cluster, in the status colors.
    fn status_counts(&self) -> Vec<(ThemeColor, String)> {
        let active = self
            .heartbeats
            .iter()
            .filter(|entry| entry.job.is_active())
            .count();
        let paused = self.heartbeats.len() - active;
        let mut counts = Vec::new();
        if active > 0 {
            counts.push((ThemeColor::Success, format!("{active} active")));
        }
        if paused > 0 {
            counts.push((ThemeColor::Warning, format!("{paused} paused")));
        }
        counts
    }

    /// The detail drill-in: the full prompt text (wrapped, scrollable,
    /// never single-lined), the created-by facts, and the action rows.
    fn render_detail(
        &self,
        theme: &Theme,
        width: usize,
        kb: &KeybindingsManager,
        heartbeat_id: &str,
        action_index: usize,
    ) -> Vec<Line> {
        let Some(entry) = self.find_entry(heartbeat_id) else {
            // The heartbeat vanished: the TS panel degrades to this text.
            let mut lines = pane_header_lines(theme, width, "Heartbeats", &[], None);
            lines.push(vec![
                Span::raw("  "),
                theme.fg_span(ThemeColor::Muted, "This heartbeat is no longer available."),
            ]);
            lines.extend(self.pane_footer(theme, width, &Self::detail_hint(kb, false)));
            return lines;
        };
        let name = entry
            .job
            .label
            .as_deref()
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .map_or_else(|| default_heartbeat_name(entry).to_string(), str::to_string);
        let subtitle = format!(
            "{} \u{b7} {} \u{b7} last {}",
            human_schedule(&entry.job.schedule_expression),
            entry.job.status,
            last_run_outcome(entry)
        );
        let mut lines = pane_header_lines(theme, width, &name, &[], Some(&subtitle));
        let actions = Self::available_actions(entry);
        let pairs = detail_pairs(entry, crate::agents_view_state::now_ms());
        // The pane's fixed rows: the header block (rule, title, subtitle,
        // blank), the blank before the actions, the action rows, the
        // footer (blank, hint, blank), and the error rows when present.
        let error_rows = match (self.fetch_error.is_some(), self.error.is_some()) {
            (true, true) => 4,
            (some, _) if some => 2,
            (_, true) => 2,
            _ => 0,
        };
        let job_error = entry
            .job
            .last_error
            .as_deref()
            .map(single_line)
            .filter(|error| !error.is_empty());
        let fixed = 4 + 1 + actions.len() + 3 + error_rows + usize::from(job_error.is_some());
        // The created-by pairs shrink first (they summarize); the prompt
        // keeps a scroll window and the action rows never yield.
        let prompt_width = width.saturating_sub(4).max(10);
        // Non-newline control characters scrub before the wrap (an escape
        // sequence in a prompt can never execute terminal control operations
        // when rendered).
        let prompt = entry
            .job
            .prompt
            .chars()
            .map(|c| if c.is_control() && c != '\n' { ' ' } else { c })
            .collect::<String>();
        let wrapped = wrap_text(&prompt, prompt_width);
        let mut pairs_rows = pairs.len();
        let mut prompt_budget = self
            .viewport_rows
            .saturating_sub(fixed + 1 + pairs_rows + 2);
        // When the default math starves the prompt, the pairs shrink first
        // until at least one prompt row renders.
        let has_prompt = !entry.job.prompt.trim().is_empty();
        if prompt_budget == 0 && pairs_rows > 0 && has_prompt {
            pairs_rows = pairs_rows.min(self.viewport_rows.saturating_sub(fixed + 4));
            prompt_budget = self
                .viewport_rows
                .saturating_sub(fixed + 1 + pairs_rows + 2);
        }
        let max_scroll = wrapped.len().saturating_sub(prompt_budget);
        self.prompt_max_scroll.set(max_scroll);
        self.prompt_view_rows.set(prompt_budget);
        let scroll = self.prompt_scroll.min(max_scroll);
        if prompt_budget > 0 && has_prompt {
            lines.push(Vec::new());
            let label = if max_scroll > 0 {
                format!(
                    "Prompt  {}-{}/{}",
                    scroll + 1,
                    (scroll + prompt_budget).min(wrapped.len()),
                    wrapped.len()
                )
            } else {
                "Prompt".to_string()
            };
            lines.push(vec![Span::raw("  "), theme.fg_span(ThemeColor::Dim, label)]);
            for line in wrapped.iter().skip(scroll).take(prompt_budget) {
                let mut row = vec![Span::raw("  ")];
                row.extend(line.iter().cloned());
                lines.push(truncate_line(&row, width, ""));
            }
        }
        if pairs_rows > 0 {
            let visible_pairs: Vec<(&'static str, String)> =
                pairs.iter().take(pairs_rows).cloned().collect();
            lines.push(Vec::new());
            lines.extend(detail_block_lines(theme, width, &visible_pairs));
        }
        if let Some(error) = job_error {
            lines.push(error_line(theme, width, &format!("Last error: {error}")));
        }
        lines.push(Vec::new());
        for (index, (label, _, description)) in actions.iter().enumerate() {
            lines.push(action_row(
                theme,
                width,
                label,
                description,
                index == action_index,
            ));
        }
        lines.extend(self.pane_footer(theme, width, &Self::detail_hint(kb, max_scroll > 0)));
        lines.truncate(self.viewport_rows.max(1));
        lines
    }

    /// The prompt editor pane: the same detail header, the draft through
    /// the shared editor layout (wrapped, cursor visible), and the save /
    /// cancel hint. Escape returns to the detail without writing.
    fn render_edit(
        &self,
        theme: &Theme,
        width: usize,
        kb: &KeybindingsManager,
        heartbeat_id: &str,
    ) -> Vec<Line> {
        let Some(entry) = self.find_entry(heartbeat_id) else {
            let mut lines = pane_header_lines(theme, width, "Heartbeats", &[], None);
            lines.push(vec![
                Span::raw("  "),
                theme.fg_span(ThemeColor::Muted, "This heartbeat is no longer available."),
            ]);
            lines.extend(self.pane_footer(theme, width, &Self::detail_hint(kb, false)));
            return lines;
        };
        let name = entry
            .job
            .label
            .as_deref()
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .map_or_else(|| default_heartbeat_name(entry).to_string(), str::to_string);
        let subtitle = format!(
            "{} \u{b7} {} \u{b7} editing prompt",
            human_schedule(&entry.job.schedule_expression),
            entry.job.status
        );
        let mut lines = pane_header_lines(theme, width, &name, &[], Some(&subtitle));
        let error_rows = if self.error.is_some() { 2 } else { 0 };
        let budget = self.viewport_rows.saturating_sub(4 + 1 + 3 + error_rows);
        let prompt_width = width.saturating_sub(4).max(10);
        let Some(editor) = self.edit_editor.as_ref() else {
            lines.push(vec![
                Span::raw("  "),
                theme.fg_span(ThemeColor::Muted, "The prompt editor is closed."),
            ]);
            lines.extend(self.pane_footer(theme, width, &Self::edit_hint(kb)));
            return lines;
        };
        let layout = editor.layout_text(prompt_width);
        let cursor_index = layout.iter().position(|line| line.has_cursor).unwrap_or(0);
        let start = cursor_index.saturating_sub(budget.saturating_sub(1));
        let end = (start + budget).min(layout.len());
        lines.push(Vec::new());
        let label = if layout.len() > budget {
            format!("Prompt  {}-{}/{}", start + 1, end, layout.len())
        } else {
            "Prompt".to_string()
        };
        lines.push(vec![Span::raw("  "), theme.fg_span(ThemeColor::Dim, label)]);
        for line in layout.iter().skip(start).take(budget) {
            lines.push(truncate_line(
                &Self::edit_prompt_line(theme, line),
                width,
                "",
            ));
        }
        lines.extend(self.pane_footer(theme, width, &Self::edit_hint(kb)));
        lines.truncate(self.viewport_rows.max(1));
        lines
    }

    /// One laid-out prompt row with a reversed block cursor over the
    /// character under the caret.
    fn edit_prompt_line(theme: &Theme, line: &crate::editor::LayoutLine) -> Line {
        let mut row = vec![Span::raw("  ")];
        if !line.has_cursor {
            row.push(theme.fg_span(ThemeColor::Text, line.text.clone()));
            return row;
        }
        let chars: Vec<char> = line.text.chars().collect();
        let cursor = line.cursor_pos.min(chars.len());
        if cursor > 0 {
            row.push(theme.fg_span(ThemeColor::Text, chars[..cursor].iter().collect::<String>()));
        }
        let under = chars.get(cursor).copied().unwrap_or(' ');
        row.push(Span::styled(
            under.to_string(),
            theme
                .fg_style(ThemeColor::Text)
                .add_modifier(Modifier::REVERSED),
        ));
        if cursor < chars.len() {
            row.push(theme.fg_span(
                ThemeColor::Text,
                chars[cursor + 1..].iter().collect::<String>(),
            ));
        }
        row
    }

    /// The list's bottom hint line: every shortcut in one line. An override
    /// that empties one of the open/close key pairs drops that key — the
    /// hint never advertises a key the handler does not take.
    fn list_hint(kb: &KeybindingsManager) -> String {
        let key = |binding: &str, fallback: &str| {
            kb.first_key(binding)
                .map_or_else(|| fallback.to_string(), |key| format_key_text(&key))
        };
        let bound = |binding: &str| kb.first_key(binding).map(|key| format_key_text(&key));
        let open = match bound("app.heartbeats.openSelected") {
            Some(detail) => format!("{}/{}", key("tui.select.confirm", "Enter"), detail),
            None => key("tui.select.confirm", "Enter"),
        };
        let close = match bound("app.modal.back") {
            Some(back) => format!("{}/{}", back, key("tui.select.cancel", "Esc")),
            None => key("tui.select.cancel", "Esc"),
        };
        format!(
            "{}/{} move \u{b7} {open} open \u{b7} {close} close",
            key("tui.select.up", "\u{2191}"),
            key("tui.select.down", "\u{2193}"),
        )
    }

    /// The detail pane's bottom hint line; the page keys appear only while
    /// the prompt overflows its window.
    fn detail_hint(kb: &KeybindingsManager, scrollable: bool) -> String {
        let key = |binding: &str, fallback: &str| {
            kb.first_key(binding)
                .map_or_else(|| fallback.to_string(), |key| format_key_text(&key))
        };
        let scroll = if scrollable {
            format!(
                " \u{b7} {}/{} scroll",
                key("tui.select.pageUp", "PgUp"),
                key("tui.select.pageDown", "PgDn"),
            )
        } else {
            String::new()
        };
        format!(
            "{}/{} move \u{b7} {} run{scroll} \u{b7} {} back \u{b7} {} close",
            key("tui.select.up", "\u{2191}"),
            key("tui.select.down", "\u{2193}"),
            key("tui.select.confirm", "Enter"),
            key("app.modal.back", "\u{2190}"),
            key("tui.select.cancel", "Esc"),
        )
    }

    /// The prompt editor's bottom hint line.
    fn edit_hint(kb: &KeybindingsManager) -> String {
        let key = |binding: &str, fallback: &str| {
            kb.first_key(binding)
                .map_or_else(|| fallback.to_string(), |key| format_key_text(&key))
        };
        format!(
            "{} save \u{b7} {} newline \u{b7} {} cancel",
            key("tui.select.confirm", "Enter"),
            key("tui.input.newLine", "Shift+Enter"),
            key("tui.select.cancel", "Esc"),
        )
    }

    /// The pane footer: the fetch and action errors, a blank, the hint line,
    /// and one blank below (no rule under the hint — the /model geometry, per
    /// the operator's 2026-09-24 ruling).
    fn pane_footer(&self, theme: &Theme, width: usize, hint: &str) -> Vec<Line> {
        let mut lines = Vec::new();
        if let Some(fetch_error) = &self.fetch_error {
            lines.push(Vec::new());
            let line = vec![
                Span::raw("  "),
                theme.fg_span(
                    ThemeColor::Warning,
                    format!("Heartbeat refresh failed: {}", single_line(fetch_error)),
                ),
            ];
            lines.push(truncate_line(&line, width, ""));
        }
        if let Some(error) = &self.error {
            lines.push(Vec::new());
            lines.push(error_line(theme, width, error));
        }
        lines.push(Vec::new());
        lines.push(hint_line(theme, width, hint));
        lines.push(Vec::new());
        lines
    }
}

#[cfg(test)]
mod tests;
