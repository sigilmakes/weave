//! Native CLI contract fixtures: pin the command-surface shapes this binary
//! declares — help pages on their exact stream, and the validation errors for
//! options it rejects — so a change to either is a reviewed diff.
#![cfg(unix)]

use pa_test_scratch as _; // a private TMPDIR for this test binary, deleted on exit
use pa_test_scratch::Command;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

struct InvocationOutput {
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn isolate_child(command: &mut Command, sandbox: &Path) {
    // Never let an ambient worker's state dirs, daemon socket, or install
    // identity leak into the fixture invocation.
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("PRIME_AGENT_INTERNAL_") {
            command.env_remove(key);
        }
    }
    command
        .env("HOME", sandbox.join("home"))
        .env("PRIME_AGENT_CODING_AGENT_DIR", sandbox.join("agent"))
        .env("TMPDIR", sandbox.join("tmp"))
        .env("PI_OFFLINE", "1")
        .env_remove("PRIME_AGENT_AGENT_DIR")
        .env_remove("PRIME_AGENT_CODING_AGENT_SESSION_DIR")
        .env_remove("PRIME_AGENT_DAEMON_SOCKET")
        .env_remove("PRIME_AGENT_INSTALL_MANAGED_BY")
        .env_remove("PRIME_AGENT_KERNEL_OWNER_PID")
        .env_remove("PRIME_AGENT_PLUGIN_SESSION_ID")
        .env_remove("PRIME_AGENT_SESSION_DIR")
        .current_dir(sandbox.join("cwd"));
}

fn run(binary: &Path, args: &[&str], sandbox: &Path) -> InvocationOutput {
    let _timing_span = pa_test_scratch::timing::span("run.child_process");
    let mut command = Command::new("timeout");
    command.arg("20").arg(binary).args(args);
    isolate_child(&mut command, sandbox);
    let output = command.output().expect("failed to spawn binary under test");
    InvocationOutput {
        exit_code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// Replace `<any dir>/docs/providers.md|models.md` lines with a placeholder.
fn normalize_docs_paths(text: &str) -> String {
    text.lines()
        .map(|line| {
            let trimmed = line.trim_start();
            for doc in ["/docs/providers.md", "/docs/models.md"] {
                if trimmed.contains(doc) {
                    return line.replace(trimmed.trim_end(), &format!("<PACKAGE_DOCS>{doc}"));
                }
            }
            line.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Collapse dotted versions to `X.X.X` so a workspace version bump does not
/// rewrite every help page.
fn normalize_versions(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            let token = &text[start..i];
            let trailing = token.ends_with('.');
            let version_candidate = token.trim_end_matches('.');
            let parts: Vec<&str> = version_candidate.split('.').collect();
            if parts.len() >= 2
                && parts
                    .iter()
                    .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
            {
                let _ = write!(out, "X{}.X.X", if trailing { "." } else { "" });
            } else {
                out.push_str(token);
            }
        } else {
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn normalize(text: &str) -> String {
    normalize_versions(&normalize_docs_paths(text))
}

fn sandbox(prefix: &str) -> PathBuf {
    let _timing_span = pa_test_scratch::timing::span("setup.fixture");
    let base = std::env::temp_dir().join(format!(
        "pa-cli-native-contract-{prefix}-{}",
        std::process::id()
    ));
    for dir in ["home", "cwd", "agent", "tmp"] {
        std::fs::create_dir_all(base.join(dir)).expect("create sandbox directory");
    }
    base
}

fn assert_contract(
    output: &InvocationOutput,
    exit: i32,
    stdout: &str,
    stderr: &str,
    case: &[&str],
) {
    assert_eq!(output.exit_code, Some(exit), "exit code for {case:?}");
    assert_eq!(
        normalize(&output.stdout),
        normalize(stdout),
        "stdout for {case:?}"
    );
    assert_eq!(
        normalize(&output.stderr),
        normalize(stderr),
        "stderr for {case:?}"
    );
}

// Declared native contracts, not stream fallbacks. Help snapshots come from the
// command registry and its formatter. The `sessions` table appends native
// id/size/artifacts cells; `list` and `sessions` declare the `--check`
// artifacts report, which the TypeScript product never had.
#[pa_test_scratch::pa_test]
#[test]
fn native_help_pages_match_their_fixtures() {
    let rust = PathBuf::from(env!("CARGO_BIN_EXE_wv"));
    let sandbox = sandbox("native-contract");
    let pages: &[(&[&str], &str)] = &[
        (
            &["--help"],
            include_str!("fixtures/native-cli-contract/native-help.txt"),
        ),
        (
            &["-h"],
            include_str!("fixtures/native-cli-contract/native-help.txt"),
        ),
        (
            &["help"],
            include_str!("fixtures/native-cli-contract/native-help.txt"),
        ),
        (
            &["help", "list"],
            include_str!("fixtures/native-cli-contract/native-list-help.txt"),
        ),
        (
            &["help", "sessions"],
            include_str!("fixtures/native-cli-contract/native-sessions-help.txt"),
        ),
        (
            &["help", "sessions", "delete"],
            include_str!("fixtures/native-cli-contract/native-sessions-delete-help.txt"),
        ),
        (
            &["help", "package"],
            include_str!("fixtures/native-cli-contract/native-package-help.txt"),
        ),
        (
            &["help", "update"],
            include_str!("fixtures/native-cli-contract/native-update-help.txt"),
        ),
    ];
    for (case, page) in pages {
        let output = run(&rust, case, &sandbox);
        assert_contract(&output, 0, page, "", case);
    }
}

#[pa_test_scratch::pa_test]
#[test]
fn native_validation_errors_are_reviewed_text() {
    let rust = PathBuf::from(env!("CARGO_BIN_EXE_wv"));
    let sandbox = sandbox("native-errors");
    let cases: &[(&[&str], &str)] = &[
        (
            &["--mode", "rpc", "@file.txt"],
            "Error: @file arguments are not supported in RPC, daemon, or ACP mode\n",
        ),
        (
            &["--mode", "daemon", "@file.txt"],
            "Error: @file arguments are not supported in RPC, daemon, or ACP mode\n",
        ),
        (&["model", "list", "--json"], "Error: Unknown option: --json\n"),
        (
            &["update", "--self"],
            "Error: Unknown option for update: --self\nRun \"wv help update\" for usage.\n",
        ),
        (
            &["update", "--force", "--self"],
            "Error: Unknown option for update: --self\nRun \"wv help update\" for usage.\n",
        ),
        (
            &["update", "package"],
            "Error: Unknown option for update: package\nRun \"wv help update\" for usage.\n",
        ),
        (
            &["update", "--extensions"],
            "Error: Unknown option for update: --extensions\nRun \"wv help update\" for usage.\n",
        ),
        (
            &["update", "--self", "package"],
            "Error: Unknown option for update: --self\nRun \"wv help update\" for usage.\n",
        ),
        (
            &["update", "self", "pkg"],
            "Error: Unknown option for update: self\nRun \"wv help update\" for usage.\n",
        ),
        (
            &["package", "update", "--self"],
            "Error: Package updates accept only an optional source. Use \"wv update\" to update Weave.\n",
        ),
        (
            &["package", "update", "--force"],
            "Error: Package updates accept only an optional source. Use \"wv update\" to update Weave.\n",
        ),
        (
            &["package", "update", "--extensions", "--rollback"],
            "Error: Package updates accept only an optional source. Use \"wv update\" to update Weave.\n",
        ),
    ];
    for (case, expected) in cases {
        let output = run(&rust, case, &sandbox);
        assert_contract(&output, 1, "", expected, case);
    }
}
