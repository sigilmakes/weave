//! The agents-view e2e harness: one real `wv --mode daemon` per test, its own
//! agent and session directories, and the saved-session fixtures the views read.
//!
//! The session directory is pinned on the child's environment instead of being
//! derived from the test process's ambient `PRIME_AGENT_SESSION_DIR` (an agent
//! shell exports one). Without the pin, `pa_test_scratch`'s private-home rewrite
//! gives every test in one binary the same sessions directory, so one test's
//! fixtures appear in another's view.

// Each test binary includes this module and uses a subset of it.
#![allow(dead_code)]

use pa_test_scratch::{Command, OwnedChild as Child};
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

/// The session directory `spawn_supervisor` gives its daemon and the view.
pub fn sessions_dir(dir: &Path) -> PathBuf {
    dir.join("sessions")
}

pub struct Supervisor {
    child: Child,
    socket: PathBuf,
    sessions: PathBuf,
}

impl Supervisor {
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    pub fn sessions(&self) -> &Path {
        &self.sessions
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        // Stop by protocol so the supervisor shuts its workers down; kill the
        // child when it fails (a failing test must not leak workers).
        graceful_shutdown(&self.socket);
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.socket);
    }
}

/// Stop the daemon on `socket` by protocol; kill the child when it fails.
fn graceful_shutdown(socket: &Path) {
    let Ok(stream) = UnixStream::connect(socket) else {
        return;
    };
    let Ok(write_half) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    let mut writer = write_half;
    let mut hello = String::new();
    let _ = reader.read_line(&mut hello); // daemon_hello
    let command = serde_json::json!({
        "type": "command",
        "id": "test-shutdown",
        "protocol": { "name": "prime-agent.daemon", "version": 7 },
        "command": { "type": "shutdown" },
    });
    let Ok(mut line) = serde_json::to_string(&command) else {
        return;
    };
    line.push('\n');
    let _ = writer.write_all(line.as_bytes());
    let _ = writer.flush();
    let _ = reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(5)));
    let mut response = String::new();
    let _ = reader.read_line(&mut response);
}

/// Spawn the real supervisor for `dir`, with its agent and session directories
/// pinned under `dir`. Readiness is the protocol handshake, not the socket file:
/// a listener that exists but never answers must not pass for a started daemon.
// The returned `Supervisor` owns this child; its `Drop` kills and waits for it,
// and `OwnedChild::drop` reaps the group if setup exits early.
#[allow(clippy::zombie_processes)]
pub fn spawn_supervisor(dir: &Path) -> Supervisor {
    let socket = dir.join("daemon.sock");
    let agent_dir = dir.join("agent");
    let sessions = sessions_dir(dir);
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    std::fs::create_dir_all(&sessions).expect("session dir");
    let mut command = Command::new(env!("CARGO_BIN_EXE_wv"));
    command
        .args(["--mode", "daemon", "--daemon-socket"])
        .arg(&socket)
        .env("PRIME_AGENT_CODING_AGENT_DIR", &agent_dir)
        .env("PRIME_AGENT_SESSION_DIR", &sessions)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for var in [
        pa_daemon::worker::WORKER_ROLE_ENV,
        pa_daemon::worker::WORKER_TOKEN_ENV,
        pa_daemon::worker::WORKER_ACTIVE_SESSION_ID_ENV,
        pa_daemon::worker::WORKER_RECOVERY_JOURNAL_ENV,
        pa_daemon::worker::WORKER_SUPERVISOR_SOCKET_ENV,
        pa_daemon::worker::WORKER_SOCKET_ENV,
        pa_daemon::worker::WORKER_INSTANCE_ID_ENV,
        pa_daemon::worker::WORKER_SCRIPT_ENV,
    ] {
        command.env_remove(var);
    }
    command.env(
        pa_daemon::worker::WORKER_SUPERVISOR_LOST_EXIT_MS_ENV,
        "15000",
    );
    let child = command.spawn().expect("spawn wv --mode daemon");
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match UnixStream::connect(&socket) {
            Ok(stream) => {
                let mut reader = BufReader::new(stream);
                let _ = reader
                    .get_ref()
                    .set_read_timeout(Some(Duration::from_secs(5)));
                let mut hello = String::new();
                if reader.read_line(&mut hello).is_ok() && hello.contains("\"daemon_hello\"") {
                    return Supervisor {
                        child,
                        socket,
                        sessions,
                    };
                }
            }
            Err(_) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => panic!("supervisor never answered on {}: {error}", socket.display()),
        }
        assert!(
            Instant::now() < deadline,
            "supervisor never answered the handshake on {}",
            socket.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub fn append_session_rows(path: &Path, content: &str) {
    let directory = path.parent().expect("session directory");
    std::fs::create_dir_all(directory).expect("create session directory");
    let id = path
        .file_stem()
        .and_then(|id| id.to_str())
        .expect("session id");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut log = pa_core::session_log::SessionLog::open(directory, id, deadline)
        .expect("open fixture session log");
    for line in content.lines().filter(|line| !line.is_empty()) {
        let row: serde_json::Value = serde_json::from_str(line).expect("fixture row");
        assert!(
            matches!(
                log.append(&row, deadline),
                pa_core::session_log::Outcome::Committed { .. }
            ),
            "fixture row must be durable"
        );
    }
}

/// One saved-session fixture: header, display name, and an exchange.
/// Identical timestamps make the list order fall to the title tie-break.
pub fn write_fixture(dir: &Path, id: &str, name: &str, turns: &[(&str, &str)]) -> PathBuf {
    let path = dir.join(format!("{id}.jsonl"));
    let mut content = format!(
        "{{\"type\":\"session\",\"version\":3,\"id\":\"{id}\",\"timestamp\":\"2024-01-01T00:00:00.000Z\",\"cwd\":\"/tmp\"}}\n"
    );
    let _ = writeln!(content,
        "{{\"type\":\"session_info\",\"id\":\"{id}-info\",\"timestamp\":\"2024-01-01T00:00:00.000Z\",\"name\":\"{name}\"}}"
    );
    for (index, (user, assistant)) in turns.iter().enumerate() {
        let _ = writeln!(content,
            "{{\"type\":\"message\",\"id\":\"{id}-m{index}u\",\"timestamp\":\"2024-01-01T00:00:0{index}.000Z\",\"message\":{{\"role\":\"user\",\"content\":\"{user}\",\"timestamp\":{}}}}}",
            index * 1000
        );
        let _ = writeln!(content,
            "{{\"type\":\"message\",\"id\":\"{id}-m{index}a\",\"timestamp\":\"2024-01-01T00:00:0{index}.000Z\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"{assistant}\"}}],\"timestamp\":{}}}}}",
            index * 1000 + 1
        );
    }
    append_session_rows(&path, &content);
    path
}
