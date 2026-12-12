//! Read-only session history from validated session-log rows.
use pa_types::session::{decode_entry, DecodedEntry, FileEntry};
use std::io::{self, BufRead};
use std::path::Path;

/// One row this build models but could not decode: kept verbatim in the entry
/// list as [`FileEntry::Unknown`] and reported here, never a load failure.
///
/// A modelled type with a payload this build cannot hold is often ordinary
/// data — a provider content block the message model does not know, or a row an
/// older build wrote under a different schema — so it costs that row's
/// projection only, and never the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeIssue {
    /// The row's sequence number in the log.
    pub seq: u64,
    /// The row's `type` tag.
    pub type_tag: String,
    /// The row's `id`, when it carries one.
    pub id: Option<String>,
    /// Why the payload did not decode.
    pub error: String,
}

impl std::fmt::Display for DecodeIssue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "session row {} ({}{}) is not decodable by this build: {}",
            self.seq,
            self.type_tag,
            self.id
                .as_ref()
                .map_or_else(String::new, |id| format!(" {id}")),
            self.error
        )
    }
}

/// A validated load: every row in file order, plus the rows this build could
/// not decode.
#[derive(Debug, Default)]
pub struct SessionRows {
    pub entries: Vec<FileEntry>,
    pub issues: Vec<DecodeIssue>,
}

/// Read an entire session without creating, repairing, or modifying any file.
///
/// Undecodable rows are kept verbatim and logged; only a torn tail, a line that
/// is not a row, a log with no header, or a log a newer build wrote is an error.
///
/// # Errors
/// Rejects a torn tail, a line that is not a row, a log with no header, and a
/// log whose format a newer build wrote.
pub fn read_entries(path: &Path) -> io::Result<Vec<FileEntry>> {
    let rows = read_entries_reporting(path)?;
    report_issues(&rows.issues);
    Ok(rows.entries)
}

/// [`read_entries`] keeping the undecodable rows' reasons.
///
/// Media references are hydrated: this read knows the log's path, so its
/// artifact tree resolves each externalized block back to its base64 bytes.
///
/// # Errors
/// As [`read_entries`].
pub fn read_entries_reporting(path: &Path) -> io::Result<SessionRows> {
    let mut rows = read_entries_reporting_from(io::BufReader::new(std::fs::File::open(path)?))?;
    crate::session::media::hydrate_entries(path, &mut rows.entries);
    Ok(rows)
}

/// Validate an immutable session-log snapshot without opening or changing files.
///
/// This is a structural read: a reader has no path, so no artifact tree, and an
/// externalized media block keeps its empty `data` and its reference. Use
/// [`read_entries`] when the blocks must be usable as media.
///
/// # Errors
/// As [`read_entries`].
pub fn read_entries_from(reader: impl BufRead) -> io::Result<Vec<FileEntry>> {
    let rows = read_entries_reporting_from(reader)?;
    report_issues(&rows.issues);
    Ok(rows.entries)
}

/// [`read_entries_from`] keeping the undecodable rows' reasons.
///
/// # Errors
/// As [`read_entries`].
pub fn read_entries_reporting_from(mut reader: impl BufRead) -> io::Result<SessionRows> {
    let mut line = Vec::new();
    let mut seq = 0;
    let mut rows = SessionRows::default();
    let mut gated = false;
    while reader.read_until(b'\n', &mut line)? != 0 {
        if line.pop() != Some(b'\n') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "session log has an unterminated tail",
            ));
        }
        let row = crate::session_log::Row::decode(&line, seq)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        seq = row.seq;
        let entry = match decode_entry(&row.body)? {
            DecodedEntry::Known(entry) => entry,
            DecodedEntry::UnknownTag(rest) => FileEntry::Unknown { rest },
            DecodedEntry::BadPayload {
                rest,
                type_tag,
                id,
                error,
            } => {
                rows.issues.push(DecodeIssue {
                    seq: row.seq,
                    type_tag,
                    id,
                    error,
                });
                FileEntry::Unknown { rest }
            }
        };
        if !gated {
            let FileEntry::Header { header } = &entry else {
                return Err(io::Error::other(super::HeaderGateError::NoHeader));
            };
            super::check_header(header).map_err(io::Error::other)?;
            gated = true;
        }
        rows.entries.push(entry);
        line.clear();
    }
    if !gated {
        return Err(io::Error::other(super::HeaderGateError::NoHeader));
    }
    super::apply_child_usage_attributions(&mut rows.entries);
    Ok(rows)
}

/// The row kinds the walk interprets: losing one changes what the model sees,
/// so they are reported as one warning per load. Every other row's payload is
/// its own projection (a message whose provider block this build does not
/// model, an older schema), so the detail stays at debug.
const INTERPRETED_ROWS: [&str; 3] = ["compaction", "context_edit", "context_fork"];

fn report_issues(issues: &[DecodeIssue]) {
    let mut interpreted = Vec::new();
    for issue in issues {
        if INTERPRETED_ROWS.contains(&issue.type_tag.as_str()) {
            interpreted.push(issue);
        } else {
            tracing::debug!("{issue}");
        }
    }
    if interpreted.is_empty() {
        return;
    }
    let detail = interpreted
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ");
    tracing::warn!(
        "{} session row(s) this build cannot decode change what the walk sees: {detail}",
        interpreted.len()
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_log::{Outcome, SessionLog};

    fn write_fixture(dir: &Path, id: &str, lines: &str) -> std::path::PathBuf {
        let path = dir.join(format!("{id}.jsonl"));
        let mut log = SessionLog::open(dir, id, std::time::Instant::now()).unwrap();
        for line in lines.lines().filter(|line| !line.trim().is_empty()) {
            let row: serde_json::Value = serde_json::from_str(line).expect("fixture row");
            assert!(matches!(
                log.append(&row, std::time::Instant::now()),
                Outcome::Committed { .. }
            ));
        }
        path
    }

    const V1: &str = include_str!("../../tests/fixtures/session-format-v1.jsonl");
    const V2: &str = include_str!("../../tests/fixtures/session-format-v2.jsonl");
    const V3: &str = include_str!("../../tests/fixtures/session-format-v3.jsonl");
    const V4: &str = include_str!("../../tests/fixtures/session-format-v4.jsonl");
    const MALFORMED: &str =
        include_str!("../../tests/fixtures/session-format-malformed-known.jsonl");
    const UNKNOWN: &str = include_str!("../../tests/fixtures/session-format-unknown-type.jsonl");

    #[pa_test_scratch::pa_test]
    #[test]
    fn a_v3_and_v4_log_load_and_a_v5_log_is_refused_by_name() {
        let dir = tempfile::tempdir().unwrap();
        // An older format is readable: a versionless header is v1, and v2 is
        // v2. Only a newer build's log is refused.
        let v1 = write_fixture(dir.path(), "format-v1", V1);
        let entries = read_entries(&v1).unwrap();
        assert!(matches!(
            entries.first(),
            Some(FileEntry::Header { header }) if header.version.is_none()
        ));
        let v2 = write_fixture(dir.path(), "format-v2", V2);
        let entries = read_entries(&v2).unwrap();
        assert!(matches!(
            entries.first(),
            Some(FileEntry::Header { header }) if header.version == Some(2)
        ));

        let v3 = write_fixture(dir.path(), "format-v3", V3);
        let entries = read_entries(&v3).unwrap();
        assert_eq!(entries.len(), 2);
        assert!(matches!(
            entries.first(),
            Some(FileEntry::Header { header }) if header.version == Some(3)
        ));

        let v4 = write_fixture(dir.path(), "format-v4", V4);
        let entries = read_entries(&v4).unwrap();
        assert!(matches!(
            entries.first(),
            Some(FileEntry::Header { header }) if header.version == Some(4)
        ));

        let v5 = write_fixture(
            dir.path(),
            "format-v5",
            "{\"type\":\"session\",\"id\":\"format-v5\",\"version\":5,\"timestamp\":\"2026-01-01T00:00:00.000Z\",\"cwd\":\"/w\"}\n{\"type\":\"message\",\"id\":\"u1\",\"parentId\":null,\"timestamp\":\"2026-01-01T00:00:01.000Z\",\"message\":{\"role\":\"user\",\"content\":\"hi\",\"timestamp\":0}}\n",
        );
        let text = read_entries(&v5).unwrap_err().to_string();
        assert!(text.contains("format v5"), "{text}");
        assert!(text.contains("reads up to v4"), "{text}");
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn a_malformed_known_row_is_reported_and_the_rest_of_the_session_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_fixture(dir.path(), "format-malformed", MALFORMED);
        let rows = read_entries_reporting(&path).unwrap();
        assert_eq!(rows.entries.len(), 4, "every row is kept, in order");
        assert_eq!(rows.issues.len(), 1);
        let issue = &rows.issues[0];
        assert_eq!(issue.type_tag, "context_edit");
        assert_eq!(issue.id.as_deref(), Some("e1"));
        assert_eq!(issue.seq, 3);
        assert!(issue.to_string().contains("context_edit e1"), "{issue}");
        assert!(matches!(rows.entries[2], FileEntry::Unknown { .. }));
        let context = crate::session::build_session_context(&rows.entries, None);
        let texts: Vec<String> = context
            .messages
            .iter()
            .filter_map(|message| match message {
                pa_types::session::AgentMessage::User(user) => Some(user.content.text()),
                _ => None,
            })
            .collect();
        assert_eq!(
            texts,
            ["before", "after"],
            "rows around the bad one still read"
        );
        assert_eq!(
            read_entries(&path).unwrap().len(),
            4,
            "the plain read stays total"
        );
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn an_unknown_type_degrades_without_a_decode_issue() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_fixture(dir.path(), "format-unknown", UNKNOWN);
        let rows = read_entries_reporting(&path).unwrap();
        assert!(rows.issues.is_empty());
        assert_eq!(rows.entries.len(), 3);
        assert!(matches!(rows.entries[1], FileEntry::Unknown { .. }));
        assert_eq!(rows.entries[1].id(), Some("x1"));
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn a_legacy_header_is_read_without_being_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_fixture(
            dir.path(),
            "legacy",
            r#"{"type":"session","id":"legacy","cwd":"/w","timestamp":"2026-01-01T00:00:00.000Z"}
{"type":"message","id":"u1","parentId":null,"timestamp":"2026-01-01T00:00:01.000Z","message":{"role":"user","content":"hi","timestamp":0}}
"#,
        );
        let entries = read_entries(&path).unwrap();
        assert!(
            matches!(
                entries.first(),
                Some(FileEntry::Header { header }) if header.version.is_none()
            ),
            "a read never relabels a legacy log: migration is a separate rewrite"
        );
        assert_eq!(entries.len(), 2);
    }

    #[pa_test_scratch::pa_test]
    #[test]
    fn reads_plain_rows_and_rejects_corruption_without_repairing_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("read.jsonl");
        let mut log = SessionLog::open(dir.path(), "read", std::time::Instant::now()).unwrap();
        let header = serde_json::json!({"type":"session","id":"read","version":4,"cwd":"/tmp","timestamp":"2026-01-01T00:00:00Z"});
        assert!(matches!(
            log.append(&header, std::time::Instant::now()),
            Outcome::Committed { .. }
        ));
        assert_eq!(read_entries(&path).unwrap().len(), 1);
        let mut damaged = std::fs::read(&path).unwrap();
        let index = damaged
            .windows(6)
            .position(|bytes| bytes == b"\"cwd\":")
            .unwrap();
        damaged[index] = b'#';
        std::fs::write(&path, &damaged).unwrap();
        assert!(read_entries(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), damaged);
    }
}
