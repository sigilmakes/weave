//! Serving-store reads resolve externalized session media: a client receives
//! the bytes, never a reference and never an empty media payload.

use super::*;
use pa_types::ai::{AudioContent, TextContent, ToolResultMessage, UserContentBlock};
use pa_types::session::{AgentMessage, FileEntry};

/// base64 of `RIFF`, a stand-in for an audio clip.
const AUDIO: &str = "UklGRg==";

/// A committed session whose tool result carries one externalized audio block.
fn persisted_media_session(dir: &Path) -> PathBuf {
    let sessions = dir.join("sessions");
    fs::create_dir_all(&sessions).unwrap();
    let mut manager = pa_core::session::manager::SessionManager::persisted(dir, &sessions);
    let message = AgentMessage::ToolResult(ToolResultMessage {
        tool_call_id: "call-1".to_string(),
        tool_name: "python_repl".to_string(),
        content: vec![
            UserContentBlock::Text(TextContent {
                text: "heard".to_string(),
                text_signature: None,
                rest: pa_types::JsonMap::new(),
            }),
            UserContentBlock::Audio(AudioContent {
                data: AUDIO.to_string(),
                mime_type: "audio/wav".to_string(),
                rest: pa_types::JsonMap::new(),
            }),
        ],
        details: None,
        is_error: false,
        timestamp: 1,
        rest: pa_types::JsonMap::new(),
    });
    manager.append_message(message).unwrap();
    manager.flush_now().unwrap();
    manager
        .get_session_file()
        .expect("session path")
        .to_path_buf()
}

fn block_data(message: &Value) -> &Value {
    &message["content"][1]["data"]
}

#[pa_test_scratch::pa_test]
#[test]
fn served_transcripts_resolve_externalized_media_and_the_log_keeps_the_reference() {
    let dir = tempfile::tempdir().unwrap();
    let path = persisted_media_session(dir.path());
    let raw = fs::read_to_string(&path).unwrap();
    assert!(!raw.contains(AUDIO), "the log holds no base64: {raw}");
    assert!(
        raw.contains("\"media\""),
        "the log holds a reference: {raw}"
    );

    let store = SessionFile::open(&path).unwrap();
    let messages = store.messages();
    assert_eq!(block_data(messages.last().unwrap()), AUDIO);
    let display = store.display_messages().unwrap();
    assert_eq!(block_data(display.last().unwrap()), AUDIO);
    let windowed = store.windowed_messages(64);
    assert_eq!(block_data(windowed.messages.last().unwrap()), AUDIO);
    assert!(
        store
            .entries()
            .iter()
            .any(|entry| serde_json::to_string(entry).unwrap().contains("\"media\"")),
        "the serving fold keeps the row as written"
    );
}

#[pa_test_scratch::pa_test]
#[test]
fn a_lost_media_file_serves_an_explicit_placeholder() {
    let dir = tempfile::tempdir().unwrap();
    let path = persisted_media_session(dir.path());
    let raw = fs::read_to_string(&path).unwrap();
    let reference = raw
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|row| {
            row.get("message")?["content"][1]["media"]
                .as_str()
                .map(str::to_owned)
        })
        .expect("the media reference");
    let artifacts = path
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("session-artifacts");
    fs::remove_file(artifacts.join(&reference)).unwrap();

    let store = SessionFile::open(&path).unwrap();
    let messages = store.messages();
    let content = &messages.last().unwrap()["content"][1];
    assert_eq!(content["type"], "text");
    assert_eq!(
        content["text"],
        pa_core::session::media::unavailable_text("audio/wav")
    );
}

#[pa_test_scratch::pa_test]
#[test]
fn a_served_message_keeps_its_block_order_and_mime_type() {
    let dir = tempfile::tempdir().unwrap();
    let path = persisted_media_session(dir.path());
    let entries = pa_core::session::read::read_entries(&path).unwrap();
    assert!(
        entries
            .iter()
            .any(|entry| matches!(entry, FileEntry::Message { .. })),
        "the fixture has its message row"
    );
    let store = SessionFile::open(&path).unwrap();
    let messages = store.messages();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["content"][1]["mimeType"], "audio/wav");
}
