//! Session media files: audio and video-frame bytes kept out of the JSONL.
//!
//! A row that carries media keeps an empty `data` and a `media` reference,
//! `<session-id>/media/<sha256>.<ext>`, resolved under the agent's
//! `session-artifacts` tree. In memory the row stays fully hydrated — the
//! base64 every existing consumer already reads — so provider conversion, the
//! TUI snapshot, export, and forking need no change; only the persisted copy
//! moves bytes out of the log.
//!
//! Externalization covers every audio block and only image blocks marked
//! `sessionMedia` (video frames). An unmarked image — an attached picture, a
//! `read_image` result, a TUI or CLI attachment — stays inline, so older
//! sessions and builds keep reading them and the marker stays additive.
//!
//! Hydration is a read: a reference resolves under the artifacts root derived
//! from the log path. A reference that leaves the tree, or a file that is
//! missing or unreadable, becomes an explicit text block; an empty media
//! payload is never handed to a provider.

use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;
use pa_types::ai::{TextContent, UserContent, UserContentBlock};
use pa_types::session::{AgentMessage, FileEntry};
use serde_json::Value;

use crate::session::artifacts::session_artifacts_root;

/// The rest-map key holding a media block's file reference.
pub const MEDIA_REFERENCE: &str = "media";
/// The rest-map flag marking an image block whose bytes are session media (a
/// video frame) rather than an inline attachment.
pub const SESSION_MEDIA: &str = "sessionMedia";
/// The artifact-partition subdirectory holding media files.
pub const MEDIA_DIR: &str = "media";
/// Largest media file hydration reads back into base64.
pub const MAX_MEDIA_BYTES: u64 = 32 * 1024 * 1024;
/// Extension for a mime type this build does not name.
const FALLBACK_EXTENSION: &str = "bin";

const BASE64: base64::engine::general_purpose::GeneralPurpose =
    base64::engine::general_purpose::STANDARD;

/// The file extension session media uses for a mime type; `None` for a type
/// this build does not name (the block's own `mimeType` still drives
/// hydration, so the extension is a name, not a decoder choice).
#[must_use]
pub fn extension_for_mime(mime_type: &str) -> Option<&'static str> {
    match mime_type {
        "image/jpeg" => Some("jpeg"),
        "image/png" => Some("png"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        "audio/wav" | "audio/x-wav" => Some("wav"),
        "audio/mpeg" => Some("mpeg"),
        "audio/mp4" => Some("mp4"),
        "audio/ogg" => Some("ogg"),
        "audio/webm" => Some("webm"),
        "audio/flac" => Some("flac"),
        _ => None,
    }
}

/// The display text one unreadable media block becomes: a visible disclosure,
/// never an empty media payload.
#[must_use]
pub fn unavailable_text(mime_type: &str) -> String {
    format!("[media unavailable: {mime_type} (session media file missing)]")
}

/// One agent's media tree: the `session-artifacts` root that session
/// partitions live under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaStore {
    root: PathBuf,
}

impl MediaStore {
    #[must_use]
    pub fn under(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The store for a session directory (the directory holding a log).
    #[must_use]
    pub fn for_session_dir(session_dir: &Path) -> Option<Self> {
        Some(Self::under(session_artifacts_root(session_dir)?))
    }

    /// The store for a conversation log: its directory's artifacts tree.
    #[must_use]
    pub fn for_log(log: &Path) -> Option<Self> {
        Self::for_session_dir(log.parent()?)
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Write one block's bytes and return its reference. Content-addressed:
    /// the same bytes under the same mime type resolve to one file, written
    /// once and atomically (a temp file renamed into place).
    ///
    /// # Errors
    /// Rejects data that is not base64 and returns the filesystem error of a
    /// write that cannot land.
    pub fn write(&self, session_id: &str, mime_type: &str, data: &str) -> io::Result<String> {
        let bytes = BASE64.decode(data).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("session media block is not base64: {error}"),
            )
        })?;
        let name = format!(
            "{}.{}",
            digest(&bytes),
            extension_for_mime(mime_type).unwrap_or(FALLBACK_EXTENSION)
        );
        let directory = self.session_media_dir(session_id)?;
        std::fs::create_dir_all(&directory)?;
        let path = directory.join(&name);
        if !path.is_file() {
            write_atomically(&directory, &path, &bytes)?;
        }
        Ok(format!("{session_id}/{MEDIA_DIR}/{name}"))
    }

    /// Read one reference back. The reference is a relative path under the
    /// store's root and is validated, never trusted: exactly
    /// `<session-id>/media/<file>` of single, benign components.
    ///
    /// # Errors
    /// Rejects a malformed or escaping reference, and returns the filesystem
    /// error of a file that is missing, not a regular file, oversized, or
    /// unreadable.
    pub fn read(&self, reference: &str) -> io::Result<Vec<u8>> {
        let path = self.resolve(reference)?;
        let metadata = std::fs::metadata(&path)?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "session media reference is not a regular file",
            ));
        }
        if metadata.len() > MAX_MEDIA_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "session media file is {} bytes, over the {MAX_MEDIA_BYTES}-byte limit",
                    metadata.len()
                ),
            ));
        }
        std::fs::read(&path)
    }

    /// The on-disk form of a row: every externalizable media block carries a
    /// reference and empty `data`. `None` when the row has nothing to
    /// externalize, so an ordinary row is never cloned.
    ///
    /// # Errors
    /// Returns the write error of a media file that cannot land.
    pub fn externalize_entry(
        &self,
        session_id: &str,
        entry: &FileEntry,
    ) -> io::Result<Option<FileEntry>> {
        if !content_blocks(entry).is_some_and(|blocks| blocks.iter().any(externalizable)) {
            return Ok(None);
        }
        let mut disk = entry.clone();
        let Some(blocks) = content_blocks_mut(&mut disk) else {
            return Ok(None);
        };
        for block in blocks {
            match block {
                UserContentBlock::Image(image)
                    if is_session_media(&image.rest) && !image.data.is_empty() =>
                {
                    let reference = self.write(session_id, &image.mime_type, &image.data)?;
                    move_to_file(&mut image.data, &mut image.rest, reference);
                }
                UserContentBlock::Audio(audio) if !audio.data.is_empty() => {
                    let reference = self.write(session_id, &audio.mime_type, &audio.data)?;
                    move_to_file(&mut audio.data, &mut audio.rest, reference);
                }
                UserContentBlock::Image(_)
                | UserContentBlock::Audio(_)
                | UserContentBlock::Text(_)
                | UserContentBlock::Raw(_) => {}
            }
        }
        Ok(Some(disk))
    }

    /// Restore every media reference in a freshly read row. An inline block
    /// and a block without a reference are untouched; a reference whose file
    /// cannot be read becomes an explicit text block.
    pub fn hydrate_entry(&self, entry: &mut FileEntry) {
        let Some(blocks) = content_blocks_mut(entry) else {
            return;
        };
        self.hydrate_blocks(blocks);
    }

    /// Hydrate one block list in place; whether any block carried a reference.
    pub fn hydrate_blocks(&self, blocks: &mut [UserContentBlock]) -> bool {
        let mut hydrated = false;
        for block in blocks {
            hydrated |= self.hydrate_block(block);
        }
        hydrated
    }

    /// Hydrate one served message value's `content` block array. This is the
    /// JSON shape a store outside this crate hands to its clients, so it keeps
    /// the same reference grammar and the same disclosure on a lost file.
    /// Whether the value carried a reference.
    pub fn hydrate_value(&self, value: &mut Value) -> bool {
        let Some(Value::Array(blocks)) = value.get_mut("content") else {
            return false;
        };
        let mut hydrated = false;
        for block in blocks {
            hydrated |= self.hydrate_json_block(block);
        }
        hydrated
    }

    fn hydrate_json_block(&self, block: &mut Value) -> bool {
        let Some(object) = block.as_object_mut() else {
            return false;
        };
        let referenced = object
            .get("data")
            .and_then(Value::as_str)
            .is_some_and(str::is_empty)
            && object
                .get(MEDIA_REFERENCE)
                .and_then(Value::as_str)
                .is_some();
        if !referenced {
            return false;
        }
        let reference = object
            .get(MEDIA_REFERENCE)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let mime_type = object
            .get("mimeType")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        match self.read(&reference) {
            Ok(bytes) => {
                object.insert("data".to_string(), Value::String(BASE64.encode(bytes)));
            }
            Err(error) => {
                tracing::warn!("session media {reference} ({mime_type}) is unavailable: {error}");
                *block = serde_json::json!({
                    "type": "text",
                    "text": unavailable_text(&mime_type),
                });
            }
        }
        true
    }

    fn hydrate_block(&self, block: &mut UserContentBlock) -> bool {
        match block {
            UserContentBlock::Image(image) => {
                let Some(reference) = reference(&image.rest).filter(|_| image.data.is_empty())
                else {
                    return false;
                };
                match self.read(reference) {
                    Ok(bytes) => image.data = BASE64.encode(bytes),
                    Err(error) => {
                        tracing::warn!(
                            "session media {reference} ({}) is unavailable: {error}",
                            image.mime_type
                        );
                        *block = unavailable(&image.mime_type);
                    }
                }
                true
            }
            UserContentBlock::Audio(audio) => {
                let Some(reference) = reference(&audio.rest).filter(|_| audio.data.is_empty())
                else {
                    return false;
                };
                match self.read(reference) {
                    Ok(bytes) => audio.data = BASE64.encode(bytes),
                    Err(error) => {
                        tracing::warn!(
                            "session media {reference} ({}) is unavailable: {error}",
                            audio.mime_type
                        );
                        *block = unavailable(&audio.mime_type);
                    }
                }
                true
            }
            UserContentBlock::Text(_) | UserContentBlock::Raw(_) => false,
        }
    }

    fn session_media_dir(&self, session_id: &str) -> io::Result<PathBuf> {
        if !is_single_component(session_id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("session id {session_id:?} is not a single path component"),
            ));
        }
        Ok(self.root.join(session_id).join(MEDIA_DIR))
    }

    fn resolve(&self, reference: &str) -> io::Result<PathBuf> {
        let parts: Vec<&str> = reference.split('/').collect();
        let [session_id, MEDIA_DIR, file] = parts.as_slice() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("session media reference {reference:?} is not <session-id>/media/<file>"),
            ));
        };
        if !is_single_component(session_id) || !is_single_component(file) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("session media reference {reference:?} leaves the artifacts tree"),
            ));
        }
        Ok(self.root.join(session_id).join(MEDIA_DIR).join(file))
    }
}

/// Hydrate every externalized media block in rows read from `log`. A reader
/// with no path (a byte stream) stays structural and keeps references.
pub fn hydrate_entries(log: &Path, entries: &mut [FileEntry]) {
    let Some(store) = MediaStore::for_log(log) else {
        return;
    };
    for entry in entries {
        store.hydrate_entry(entry);
    }
}

/// Hydrate one row read from `log`.
pub fn hydrate_entry(log: &Path, entry: &mut FileEntry) {
    if let Some(store) = MediaStore::for_log(log) {
        store.hydrate_entry(entry);
    }
}

/// Hydrate one served message value read from `log`, when it carries a
/// reference. The pre-check keeps an ordinary transcript message free of any
/// artifact-tree work.
pub fn hydrate_value(log: &Path, value: &mut Value) {
    if !has_reference(value) {
        return;
    }
    if let Some(store) = MediaStore::for_log(log) {
        store.hydrate_value(value);
    }
}

/// Whether a served message value carries an unhydrated media block.
fn has_reference(value: &Value) -> bool {
    let Some(Value::Array(blocks)) = value.get("content") else {
        return false;
    };
    blocks.iter().any(|block| {
        let Some(object) = block.as_object() else {
            return false;
        };
        object
            .get("data")
            .and_then(Value::as_str)
            .is_some_and(str::is_empty)
            && object
                .get(MEDIA_REFERENCE)
                .and_then(Value::as_str)
                .is_some()
    })
}

/// A single, benign path component: not empty, not `.`/`..`, and free of
/// separators and drive prefixes.
fn is_single_component(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains(['/', '\\', ':'])
}

fn digest(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    sha2::Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

fn write_atomically(directory: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let temp = directory.join(format!(
        ".{}-{}.tmp",
        std::process::id(),
        NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    let written = std::fs::write(&temp, bytes).and_then(|()| std::fs::rename(&temp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

/// Move one block's bytes to its file: the rest-map key records the
/// reference and `data` stays present but empty.
fn move_to_file(data: &mut String, rest: &mut pa_types::JsonMap, reference: String) {
    data.clear();
    rest.insert(MEDIA_REFERENCE.to_string(), Value::String(reference));
}

fn reference(rest: &pa_types::JsonMap) -> Option<&str> {
    rest.get(MEDIA_REFERENCE)
        .and_then(Value::as_str)
        .filter(|reference| !reference.is_empty())
}

fn is_session_media(rest: &pa_types::JsonMap) -> bool {
    rest.get(SESSION_MEDIA).and_then(Value::as_bool) == Some(true)
}

fn unavailable(mime_type: &str) -> UserContentBlock {
    UserContentBlock::Text(TextContent {
        text: unavailable_text(mime_type),
        text_signature: None,
        rest: pa_types::JsonMap::new(),
    })
}

/// Whether this one block's bytes belong in a media file rather than the log.
fn externalizable(block: &UserContentBlock) -> bool {
    match block {
        UserContentBlock::Image(image) => is_session_media(&image.rest) && !image.data.is_empty(),
        UserContentBlock::Audio(audio) => !audio.data.is_empty(),
        UserContentBlock::Text(_) | UserContentBlock::Raw(_) => false,
    }
}

/// One row's media-bearing content blocks, when the row kind has any.
fn content_blocks(entry: &FileEntry) -> Option<&Vec<UserContentBlock>> {
    match entry {
        FileEntry::Message { message, .. } => match message {
            AgentMessage::User(message) => blocks(&message.content),
            AgentMessage::ToolResult(message) => Some(&message.content),
            AgentMessage::Custom(message) => blocks(&message.content),
            AgentMessage::Assistant(_)
            | AgentMessage::BashExecution(_)
            | AgentMessage::BranchSummary(_)
            | AgentMessage::CompactionSummary(_) => None,
        },
        FileEntry::CustomMessage { payload, .. } => blocks(&payload.content),
        FileEntry::Header { .. }
        | FileEntry::ThinkingLevelChange { .. }
        | FileEntry::ServiceTierChange { .. }
        | FileEntry::ModelChange { .. }
        | FileEntry::Compaction { .. }
        | FileEntry::ContextEdit { .. }
        | FileEntry::ContextFork { .. }
        | FileEntry::BranchSummary { .. }
        | FileEntry::Custom { .. }
        | FileEntry::ChildUsageAttributed { .. }
        | FileEntry::Label { .. }
        | FileEntry::SessionInfo { .. }
        | FileEntry::SessionState { .. }
        | FileEntry::GitState { .. }
        | FileEntry::Unknown { .. } => None,
    }
}

fn content_blocks_mut(entry: &mut FileEntry) -> Option<&mut Vec<UserContentBlock>> {
    match entry {
        FileEntry::Message { message, .. } => match message {
            AgentMessage::User(message) => blocks_mut(&mut message.content),
            AgentMessage::ToolResult(message) => Some(&mut message.content),
            AgentMessage::Custom(message) => blocks_mut(&mut message.content),
            AgentMessage::Assistant(_)
            | AgentMessage::BashExecution(_)
            | AgentMessage::BranchSummary(_)
            | AgentMessage::CompactionSummary(_) => None,
        },
        FileEntry::CustomMessage { payload, .. } => blocks_mut(&mut payload.content),
        FileEntry::Header { .. }
        | FileEntry::ThinkingLevelChange { .. }
        | FileEntry::ServiceTierChange { .. }
        | FileEntry::ModelChange { .. }
        | FileEntry::Compaction { .. }
        | FileEntry::ContextEdit { .. }
        | FileEntry::ContextFork { .. }
        | FileEntry::BranchSummary { .. }
        | FileEntry::Custom { .. }
        | FileEntry::ChildUsageAttributed { .. }
        | FileEntry::Label { .. }
        | FileEntry::SessionInfo { .. }
        | FileEntry::SessionState { .. }
        | FileEntry::GitState { .. }
        | FileEntry::Unknown { .. } => None,
    }
}

fn blocks(content: &UserContent) -> Option<&Vec<UserContentBlock>> {
    match content {
        UserContent::Blocks(blocks) => Some(blocks),
        UserContent::Text(_) => None,
    }
}

fn blocks_mut(content: &mut UserContent) -> Option<&mut Vec<UserContentBlock>> {
    match content {
        UserContent::Blocks(blocks) => Some(blocks),
        UserContent::Text(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pa_types::ai::{AudioContent, ImageContent, ToolResultMessage, UserMessage};

    const PNG: &str = "iVBORw0KGgo=";
    const WAV: &str = "UklGRg==";

    fn store(dir: &tempfile::TempDir) -> MediaStore {
        MediaStore::under(dir.path().join("session-artifacts"))
    }

    fn audio(data: &str) -> UserContentBlock {
        UserContentBlock::Audio(AudioContent {
            data: data.to_string(),
            mime_type: "audio/wav".to_string(),
            rest: pa_types::JsonMap::new(),
        })
    }

    fn image(data: &str, session_media: bool) -> UserContentBlock {
        let mut rest = pa_types::JsonMap::new();
        if session_media {
            rest.insert(SESSION_MEDIA.to_string(), Value::Bool(true));
        }
        UserContentBlock::Image(ImageContent {
            data: data.to_string(),
            mime_type: "image/png".to_string(),
            rest,
        })
    }

    fn text(value: &str) -> UserContentBlock {
        UserContentBlock::Text(TextContent {
            text: value.to_string(),
            text_signature: None,
            rest: pa_types::JsonMap::new(),
        })
    }

    fn tool_result(blocks: Vec<UserContentBlock>) -> FileEntry {
        FileEntry::Message {
            message: AgentMessage::ToolResult(ToolResultMessage {
                tool_call_id: "call-1".to_string(),
                tool_name: "python_repl".to_string(),
                content: blocks,
                details: None,
                is_error: false,
                timestamp: 1,
                rest: pa_types::JsonMap::new(),
            }),
            base: pa_types::session::EntryBase {
                id: Some("row-1".to_string()),
                parent_id: None,
                timestamp: Some("2026-01-01T00:00:00.000Z".to_string()),
                rest: pa_types::JsonMap::new(),
            },
        }
    }

    fn user_row(blocks: Vec<UserContentBlock>) -> FileEntry {
        FileEntry::Message {
            message: AgentMessage::User(UserMessage {
                content: UserContent::Blocks(blocks),
                timestamp: 1,
                rest: pa_types::JsonMap::new(),
            }),
            base: pa_types::session::EntryBase {
                id: Some("row-2".to_string()),
                parent_id: None,
                timestamp: Some("2026-01-01T00:00:01.000Z".to_string()),
                rest: pa_types::JsonMap::new(),
            },
        }
    }

    fn audio_block(entry: &FileEntry, index: usize) -> &AudioContent {
        match &content_blocks(entry).unwrap()[index] {
            UserContentBlock::Audio(audio) => audio,
            other => panic!("expected an audio block, got {other:?}"),
        }
    }

    fn media_files(dir: &tempfile::TempDir) -> Vec<String> {
        let media = dir
            .path()
            .join("session-artifacts")
            .join("s1")
            .join(MEDIA_DIR);
        let mut files: Vec<String> = std::fs::read_dir(media)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        files.sort();
        files
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn an_audio_block_moves_to_one_content_addressed_file_and_hydrates_back() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        let row = tool_result(vec![text("heard"), audio(WAV)]);

        let disk = store
            .externalize_entry("s1", &row)
            .unwrap()
            .expect("audio externalizes");
        let written = audio_block(&disk, 1);
        assert!(
            written.data.is_empty(),
            "the persisted block carries no bytes"
        );
        let stored = reference(&written.rest).unwrap().to_string();
        assert!(stored.starts_with("s1/media/"), "{stored}");
        assert_eq!(
            std::path::Path::new(&stored).extension(),
            Some(std::ffi::OsStr::new("wav")),
            "{stored}"
        );
        assert_eq!(
            std::fs::read(store.root().join(&stored)).unwrap(),
            BASE64.decode(WAV).unwrap()
        );
        let json = serde_json::to_string(&disk).unwrap();
        assert!(
            !json.contains(WAV),
            "no base64 in the persisted row: {json}"
        );

        // Content addressing: the same bytes under the same mime type reuse one
        // file, so a repeated block writes nothing new.
        assert_eq!(store.write("s1", "audio/wav", WAV).unwrap(), stored);
        assert_eq!(media_files(&dir).len(), 1, "{:?}", media_files(&dir));

        let mut reloaded = disk;
        store.hydrate_entry(&mut reloaded);
        let hydrated = audio_block(&reloaded, 1);
        assert_eq!(hydrated.data, audio_block(&row, 1).data);
        assert_eq!(hydrated.mime_type, "audio/wav");
        assert_eq!(
            reference(&hydrated.rest),
            Some(stored.as_str()),
            "the reference stays with the hydrated block"
        );
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn only_a_marked_image_externalizes_and_an_unmarked_one_stays_inline() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        let row = user_row(vec![image(PNG, false), image(PNG, true)]);

        let disk = store
            .externalize_entry("s1", &row)
            .unwrap()
            .expect("a video frame externalizes");
        let blocks = content_blocks(&disk).unwrap();
        let UserContentBlock::Image(attached) = &blocks[0] else {
            panic!("expected an image block");
        };
        assert_eq!(attached.data, PNG, "an attached image stays inline");
        assert!(reference(&attached.rest).is_none());
        let UserContentBlock::Image(frame) = &blocks[1] else {
            panic!("expected an image block");
        };
        assert!(frame.data.is_empty());
        assert_eq!(
            std::path::Path::new(reference(&frame.rest).unwrap()).extension(),
            Some(std::ffi::OsStr::new("png"))
        );
        assert_eq!(frame.rest.get(SESSION_MEDIA), Some(&Value::Bool(true)));

        let mut reloaded = disk;
        store.hydrate_entry(&mut reloaded);
        let blocks = content_blocks(&reloaded).unwrap();
        assert_eq!(serde_json::to_value(&blocks[1]).unwrap()["data"], PNG);
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn a_row_without_media_is_neither_cloned_nor_written() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        let row = tool_result(vec![text("plain")]);
        assert!(store.externalize_entry("s1", &row).unwrap().is_none());
        assert!(!store.root().exists(), "nothing is written");
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn a_missing_media_file_hydrates_to_a_disclosure_not_an_empty_block() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        let reference = store.write("s1", "audio/wav", WAV).unwrap();
        std::fs::remove_file(store.root().join(&reference)).unwrap();
        let mut block = audio("");
        let UserContentBlock::Audio(audio) = &mut block else {
            unreachable!("the fixture is an audio block");
        };
        audio
            .rest
            .insert(MEDIA_REFERENCE.to_string(), Value::String(reference));

        let mut row = tool_result(vec![block]);
        store.hydrate_entry(&mut row);
        let blocks = content_blocks(&row).unwrap();
        assert_eq!(
            blocks[0],
            UserContentBlock::Text(TextContent {
                text: unavailable_text("audio/wav"),
                text_signature: None,
                rest: pa_types::JsonMap::new(),
            })
        );
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn a_legacy_inline_row_round_trips_unchanged_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        let mut row = tool_result(vec![audio(WAV)]);
        let before = serde_json::to_value(&row).unwrap();
        store.hydrate_entry(&mut row);
        assert_eq!(serde_json::to_value(&row).unwrap(), before);
        assert!(!store.root().exists(), "hydration is read-only");
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn references_that_leave_the_artifacts_tree_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(&dir);
        for reference in [
            "../s1/media/x.wav",
            "/etc/passwd",
            "s1/../x.wav",
            "s1/media/..",
            "s1/media",
            "s1\\media\\x.wav",
            "s1/media/sub/x.wav",
            "s1:media:x.wav",
            "",
        ] {
            let error = store.read(reference).unwrap_err();
            assert!(
                matches!(
                    error.kind(),
                    io::ErrorKind::InvalidInput | io::ErrorKind::NotFound
                ),
                "{reference}: {error}"
            );
        }
        assert!(store.write("../s1", "audio/wav", WAV).is_err());
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn mime_types_name_their_file_extension() {
        assert_eq!(extension_for_mime("image/jpeg"), Some("jpeg"));
        assert_eq!(extension_for_mime("image/png"), Some("png"));
        assert_eq!(extension_for_mime("image/gif"), Some("gif"));
        assert_eq!(extension_for_mime("image/webp"), Some("webp"));
        assert_eq!(extension_for_mime("audio/wav"), Some("wav"));
        assert_eq!(extension_for_mime("audio/x-wav"), Some("wav"));
        assert_eq!(extension_for_mime("audio/mpeg"), Some("mpeg"));
        assert_eq!(extension_for_mime("audio/mp4"), Some("mp4"));
        assert_eq!(extension_for_mime("audio/ogg"), Some("ogg"));
        assert_eq!(extension_for_mime("audio/webm"), Some("webm"));
        assert_eq!(extension_for_mime("audio/flac"), Some("flac"));
        assert_eq!(extension_for_mime("audio/x-unknown"), None);
    }
}
