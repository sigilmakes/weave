//! Session media across persistence: the JSONL keeps references, the artifact
//! partition keeps bytes, and every load restores the bytes.

use super::*;
use crate::session::media::{MediaStore, MEDIA_REFERENCE};
use base64::Engine as _;
use pa_types::ai::{
    AudioContent, ImageContent, TextContent, ToolResultMessage, UserContent, UserContentBlock,
};
use pa_types::session::{AgentMessage, FileEntry};

/// base64 of `RIFF`, a stand-in for an audio clip.
const AUDIO: &str = "UklGRg==";
/// base64 of a PNG signature, a stand-in for a video frame.
const IMAGE: &str = "iVBORw0KGgo=";

fn audio_block() -> UserContentBlock {
    UserContentBlock::Audio(AudioContent {
        data: AUDIO.to_string(),
        mime_type: "audio/wav".to_string(),
        rest: pa_types::JsonMap::new(),
    })
}

fn image_block() -> UserContentBlock {
    UserContentBlock::Image(ImageContent {
        data: IMAGE.to_string(),
        mime_type: "image/png".to_string(),
        rest: pa_types::JsonMap::new(),
    })
}

fn frame_block() -> UserContentBlock {
    let mut rest = pa_types::JsonMap::new();
    rest.insert(
        crate::session::media::SESSION_MEDIA.to_string(),
        serde_json::Value::Bool(true),
    );
    UserContentBlock::Image(ImageContent {
        data: IMAGE.to_string(),
        mime_type: "image/png".to_string(),
        rest,
    })
}

fn text_block(value: &str) -> UserContentBlock {
    UserContentBlock::Text(TextContent {
        text: value.to_string(),
        text_signature: None,
        rest: pa_types::JsonMap::new(),
    })
}

fn tool_result(blocks: Vec<UserContentBlock>) -> AgentMessage {
    AgentMessage::ToolResult(ToolResultMessage {
        tool_call_id: "call-1".to_string(),
        tool_name: "python_repl".to_string(),
        content: blocks,
        details: None,
        is_error: false,
        timestamp: 1,
        rest: pa_types::JsonMap::new(),
    })
}

fn user_prompt(blocks: Vec<UserContentBlock>) -> AgentMessage {
    AgentMessage::User(pa_types::ai::UserMessage {
        content: UserContent::Blocks(blocks),
        timestamp: 1,
        rest: pa_types::JsonMap::new(),
    })
}

fn session(dir: &tempfile::TempDir) -> (SessionManager, std::path::PathBuf) {
    let sessions = dir.path().join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let manager = SessionManager::persisted(dir.path(), &sessions);
    (manager, sessions)
}

/// The message values one log holds, as written: the raw rows, not a typed
/// reload.
fn written_messages(path: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|row| row.get("type").and_then(serde_json::Value::as_str) == Some("message"))
        .map(|row| row["message"].clone())
        .collect()
}

fn content(entry: &FileEntry) -> &Vec<UserContentBlock> {
    match entry {
        FileEntry::Message {
            message: AgentMessage::ToolResult(message),
            ..
        } => &message.content,
        other => panic!("expected a tool result, got {other:?}"),
    }
}

fn audio_of(entry: &FileEntry) -> &AudioContent {
    match &content(entry)[1] {
        UserContentBlock::Audio(audio) => audio,
        other => panic!("expected the audio block, got {other:?}"),
    }
}

fn write_fixture(path: &Path, rows: &[serde_json::Value]) {
    let temp = tempfile::tempdir().unwrap();
    let mut log =
        crate::session_log::SessionLog::open(temp.path(), "fixture", std::time::Instant::now())
            .unwrap();
    for row in rows {
        assert!(matches!(
            log.append(row, std::time::Instant::now()),
            crate::session_log::Outcome::Committed { .. }
        ));
    }
    std::fs::copy(temp.path().join("fixture.jsonl"), path).unwrap();
}

fn media_reference(block: &serde_json::Value) -> String {
    block
        .get(MEDIA_REFERENCE)
        .and_then(serde_json::Value::as_str)
        .unwrap_or_else(|| panic!("a media reference: {block}"))
        .to_string()
}

#[pa_test_scratch::pa_test]
#[test]
fn a_persisted_tool_result_keeps_audio_bytes_out_of_the_jsonl_and_reloads_them() {
    let dir = tempfile::tempdir().unwrap();
    let (mut manager, _sessions) = session(&dir);
    let id = manager
        .append_message(tool_result(vec![text_block("heard"), audio_block()]))
        .unwrap();
    manager.flush_now().unwrap();
    let path = manager.session_file.clone().expect("session path");

    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(!raw.contains(AUDIO), "no base64 in the log: {raw}");
    assert!(
        raw.contains("\"data\":\"\""),
        "the block keeps an empty data field: {raw}"
    );
    let written = written_messages(&path);
    let blocks = written[0]["content"].as_array().unwrap();
    let reference = media_reference(&blocks[1]);
    assert!(reference.starts_with(&format!("{}/media/", manager.session_id)));
    assert_eq!(
        std::path::Path::new(&reference).extension(),
        Some(std::ffi::OsStr::new("wav")),
        "{reference}"
    );

    // The in-memory row stays hydrated: the loop, the TUI snapshot, export and
    // a fork all keep reading the base64 they already consume.
    let row = manager
        .retained_entries()
        .iter()
        .find(|entry| entry.id() == Some(id.as_str()))
        .expect("the appended row");
    assert_eq!(audio_of(row).data, AUDIO);

    // The bytes live in the session's artifact partition.
    let store = MediaStore::for_log(&path).expect("media store");
    let bytes = std::fs::read(store.root().join(&reference)).unwrap();
    assert_eq!(bytes, b"RIFF");

    // A reload restores identical data.
    let rows = crate::session::read::read_entries(&path).unwrap();
    let reloaded = rows
        .iter()
        .find(|entry| entry.id() == Some(id.as_str()))
        .expect("the reloaded row");
    assert_eq!(audio_of(reloaded).data, AUDIO);
    assert_eq!(audio_of(reloaded).mime_type, "audio/wav");
}

#[pa_test_scratch::pa_test]
#[test]
fn a_video_frame_externalizes_while_an_unmarked_image_stays_inline() {
    let dir = tempfile::tempdir().unwrap();
    let (mut manager, _sessions) = session(&dir);
    let id = manager
        .append_message(user_prompt(vec![image_block(), frame_block()]))
        .unwrap();
    manager.flush_now().unwrap();
    let path = manager.session_file.clone().expect("session path");

    let raw = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        raw.matches(IMAGE).count(),
        1,
        "only the unmarked image stays inline: {raw}"
    );
    let written = written_messages(&path);
    let blocks = written[0]["content"].as_array().unwrap();
    assert_eq!(blocks[0]["data"], IMAGE, "the attachment is untouched");
    assert!(blocks[0].get(MEDIA_REFERENCE).is_none());
    assert_eq!(blocks[1]["data"], "", "the frame's bytes moved out");
    let reference = media_reference(&blocks[1]);
    assert_eq!(
        std::path::Path::new(&reference).extension(),
        Some(std::ffi::OsStr::new("png")),
        "{reference}"
    );
    let store = MediaStore::for_log(&path).unwrap();
    assert_eq!(
        std::fs::read(store.root().join(&reference)).unwrap(),
        base64::engine::general_purpose::STANDARD
            .decode(IMAGE)
            .unwrap()
    );

    let rows = crate::session::read::read_entries(&path).unwrap();
    let reloaded = rows
        .iter()
        .find(|entry| entry.id() == Some(id.as_str()))
        .expect("the reloaded row");
    let FileEntry::Message {
        message: AgentMessage::User(message),
        ..
    } = reloaded
    else {
        panic!("expected the user row");
    };
    let UserContent::Blocks(blocks) = &message.content else {
        panic!("expected blocks");
    };
    for block in blocks {
        let UserContentBlock::Image(image) = block else {
            panic!("expected images");
        };
        assert_eq!(image.data, IMAGE, "both images reload byte for byte");
    }
}

#[pa_test_scratch::pa_test]
#[test]
fn a_missing_media_file_loads_as_an_explicit_placeholder() {
    let dir = tempfile::tempdir().unwrap();
    let (mut manager, _sessions) = session(&dir);
    let id = manager
        .append_message(tool_result(vec![text_block("heard"), audio_block()]))
        .unwrap();
    manager.flush_now().unwrap();
    let path = manager.session_file.clone().expect("session path");
    let written = written_messages(&path);
    let reference = media_reference(&written[0]["content"][1]);
    let store = MediaStore::for_log(&path).unwrap();
    std::fs::remove_file(store.root().join(&reference)).unwrap();

    let rows = crate::session::read::read_entries(&path).unwrap();
    let reloaded = rows
        .iter()
        .find(|entry| entry.id() == Some(id.as_str()))
        .expect("the reloaded row");
    let blocks = match reloaded {
        FileEntry::Message {
            message: AgentMessage::ToolResult(message),
            ..
        } => &message.content,
        other => panic!("expected a tool result, got {other:?}"),
    };
    assert_eq!(
        blocks[1],
        UserContentBlock::Text(TextContent {
            text: crate::session::media::unavailable_text("audio/wav"),
            text_signature: None,
            rest: pa_types::JsonMap::new(),
        })
    );
}

#[pa_test_scratch::pa_test]
#[test]
fn a_legacy_inline_image_session_loads_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let path = sessions.join("legacy.jsonl");
    let header = serde_json::json!({
        "type": "session",
        "id": "legacy",
        "version": 4,
        "cwd": "/tmp",
        "timestamp": "2026-01-01T00:00:00Z",
    });
    let message = serde_json::json!({
        "type": "message",
        "id": "u1",
        "parentId": null,
        "timestamp": "2026-01-01T00:00:01Z",
        "message": {
            "role": "user",
            "timestamp": 0,
            "content": [{"type": "image", "data": IMAGE, "mimeType": "image/png"}],
        },
    });
    write_fixture(&path, &[header, message]);

    let rows = crate::session::read::read_entries(&path).unwrap();
    let value = serde_json::to_value(&rows[1]).unwrap();
    assert_eq!(value["message"]["content"][0]["data"], IMAGE);
    assert!(
        value["message"]["content"][0]
            .get(MEDIA_REFERENCE)
            .is_none(),
        "a legacy row gains no reference"
    );

    let manager = SessionManager::open(dir.path(), &sessions, &path).unwrap();
    let retained = manager
        .retained_entries()
        .iter()
        .find(|entry| entry.id() == Some("u1"))
        .expect("the legacy row");
    assert_eq!(serde_json::to_value(retained).unwrap(), value);
}

#[pa_test_scratch::pa_test]
#[test]
fn reopening_a_media_session_and_appending_keeps_the_log_in_step() {
    let dir = tempfile::tempdir().unwrap();
    let (mut manager, sessions) = session(&dir);
    manager
        .append_message(tool_result(vec![text_block("heard"), audio_block()]))
        .unwrap();
    manager.flush_now().unwrap();
    let path = manager.get_session_file().unwrap().to_path_buf();
    drop(manager);

    // The flush compares the file's rows with the manager's: the file holds a
    // reference and the manager holds the bytes, so the comparison has to run
    // on hydrated rows or a resumed session could never append again.
    let mut reopened = SessionManager::open(dir.path(), &sessions, &path).unwrap();
    reopened
        .append_message(user_prompt(vec![text_block("next")]))
        .unwrap();
    reopened.flush_now().unwrap();

    let rows = crate::session::read::read_entries(&path).unwrap();
    assert_eq!(rows.len(), 3, "header, media row and the new row");
    let audio = rows
        .iter()
        .find(|entry| {
            matches!(
                entry,
                FileEntry::Message {
                    message: AgentMessage::ToolResult(_),
                    ..
                }
            )
        })
        .map(audio_of)
        .expect("the audio row")
        .data
        .clone();
    assert_eq!(audio, AUDIO);
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(
        !raw.contains(AUDIO),
        "the resumed append stays externalized"
    );
}

#[pa_test_scratch::pa_test]
#[test]
fn a_host_writer_receives_the_externalized_row_and_memory_stays_hydrated() {
    use std::sync::{Arc, Mutex};

    struct Writer(Arc<Mutex<Vec<FileEntry>>>);
    impl SessionEntryWriter for Writer {
        fn read_tail(
            &self,
            _: &mut crate::session_log::ReadCursor,
        ) -> std::io::Result<Vec<FileEntry>> {
            Ok(Vec::new())
        }

        fn append(&self, entry: &mut FileEntry) -> std::io::Result<()> {
            let mut value = serde_json::to_value(&*entry)?;
            if let Some(object) = value.as_object_mut() {
                object.insert("id".to_string(), "stored-row".into());
            }
            *entry = serde_json::from_value(value)?;
            self.0.lock().unwrap().push(entry.clone());
            Ok(())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let (mut manager, _sessions) = session(&dir);
    let written = Arc::new(Mutex::new(Vec::new()));
    manager.set_entry_writer(Arc::new(Writer(written.clone())));
    let id = manager
        .append_message(tool_result(vec![text_block("heard"), audio_block()]))
        .unwrap();
    assert_eq!(id, "stored-row", "the writer's identity wins");

    let recorded = written.lock().unwrap()[0].clone();
    let stored_audio = audio_of(&recorded);
    assert!(
        stored_audio.data.is_empty(),
        "the host writes the reference, not the bytes"
    );
    let reference = crate::session::media::MediaStore::for_session_dir(&manager.session_dir)
        .unwrap()
        .root()
        .to_path_buf()
        .join(
            stored_audio
                .rest
                .get(MEDIA_REFERENCE)
                .and_then(serde_json::Value::as_str)
                .expect("the media reference"),
        );
    assert_eq!(std::fs::read(&reference).unwrap(), b"RIFF");

    let retained = manager
        .retained_entries()
        .iter()
        .find(|entry| entry.id() == Some("stored-row"))
        .expect("the published row");
    assert_eq!(
        audio_of(retained).data,
        AUDIO,
        "the mirrored row keeps its bytes"
    );
}

#[pa_test_scratch::pa_test]
#[test]
fn a_fork_child_resolves_the_parents_media_reference() {
    let dir = tempfile::tempdir().unwrap();
    let (mut parent, sessions) = session(&dir);
    parent
        .append_message(user_prompt(vec![audio_block()]))
        .unwrap();
    parent.flush_now().unwrap();
    let parent_path = parent.session_file.clone().expect("parent path");
    let parent_id = parent.get_session_id().to_string();

    // The borrow plan is built from the parent's own read, which hydrates.
    let rows = crate::session::read::read_entries(&parent_path).unwrap();
    let plan = crate::session::fork::ContextFork::shared_at_leaf(
        crate::session::fork::SessionRef::new(parent_id, Some(parent_path)),
    )
    .plan(&rows, None)
    .expect("fork plan");

    let mut child = SessionManager::persisted(dir.path(), &sessions);
    let child_path = child
        .new_session(&NewSessionOptions::default())
        .expect("child session");
    child.seed_fork(&plan, &[]).unwrap();
    child
        .append_message(user_prompt(vec![text_block("kickoff")]))
        .unwrap();
    child.flush_now().unwrap();

    // A reopen resolves the borrowed prefix from the parent file.
    let reopened = SessionManager::open(dir.path(), &sessions, &child_path).unwrap();
    assert_eq!(reopened.borrowed_rows().len(), 1);
    let borrowed = &reopened.composed_rows()[0];
    let FileEntry::Message {
        message: AgentMessage::User(message),
        ..
    } = borrowed
    else {
        panic!("expected the borrowed user row, got {borrowed:?}");
    };
    let UserContent::Blocks(blocks) = &message.content else {
        panic!("expected blocks");
    };
    let UserContentBlock::Audio(audio) = &blocks[0] else {
        panic!("expected the borrowed audio block");
    };
    assert_eq!(audio.data, AUDIO, "the child reads the parent's bytes");
}
