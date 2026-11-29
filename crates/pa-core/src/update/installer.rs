//! Install-marker detection for a payload the retired portable installer
//! published: `<prefix>/share/weave/wv` beside a `.weave-install` marker.
//!
//! Weave ships through Nix. This module answers only one question: is this
//! binary running out of such a prefix, so the update surfaces can name the
//! owner instead of writing to it. Nothing here downloads, executes, or
//! mutates an installation.

use std::path::{Path, PathBuf};

/// `PRIME_AGENT_RUST_PREFIX`: the prefix the retired installer installed
/// under; a launcher probe reads the same value.
pub const ENV_PREFIX: &str = "PRIME_AGENT_RUST_PREFIX";

/// The installed payload's file name under `<prefix>/share/weave`.
const PAYLOAD_BINARY: &str = if cfg!(windows) { "wv.exe" } else { "wv" };

/// The install prefix a launcher probe reads (`PRIME_AGENT_RUST_PREFIX`),
/// else the running payload's own prefix, else the historical `~/.local`.
#[must_use]
pub fn install_prefix() -> PathBuf {
    if let Some(prefix) = std::env::var_os(ENV_PREFIX) {
        if !prefix.is_empty() {
            return PathBuf::from(prefix);
        }
    }
    if let Some(prefix) = running_installer_prefix() {
        return prefix;
    }
    pa_types::platform::home_dir()
        .unwrap_or_default()
        .join(".local")
}

/// The install prefix of a payload-published binary: `exe` is
/// `<prefix>/share/weave/wv` (`wv.exe` on Windows) and that payload carries
/// an install marker. `None` for any other binary (a Nix store path, a
/// managed release, a development build).
#[must_use]
fn installer_prefix_of(exe: &Path) -> Option<PathBuf> {
    let payload = exe.parent()?;
    let share = payload.parent()?;
    let owned = exe.file_name()? == PAYLOAD_BINARY
        && payload.file_name()? == "weave"
        && share.file_name()? == "share";
    let prefix = share.parent()?;
    (owned && installed_channel(prefix).is_some()).then(|| prefix.to_path_buf())
}

/// The install prefix of the running binary when a payload published it
/// (`<prefix>/share/weave/wv` in a marked payload).
#[must_use]
pub fn running_installer_prefix() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    // Windows answers the module path already absolute; its canonical form
    // is the \\?\ verbatim spelling, which no prefix comparison expects.
    #[cfg(not(windows))]
    let exe = exe.canonicalize().ok()?;
    installer_prefix_of(&exe)
}

/// Flatten an install marker's ps1-era encodings to plain bytes: strip a
/// leading UTF-8 or UTF-16 BOM, then drop the NULs (UTF-16's interleave;
/// the marker content is ASCII, so both UTF-16 orders read back as the same
/// bytes).
fn normalize_marker_bytes(bytes: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    let bytes = match bytes {
        [0xEF, 0xBB, 0xBF, rest @ ..] | [0xFF, 0xFE, rest @ ..] | [0xFE, 0xFF, rest @ ..] => rest,
        _ => bytes,
    };
    if bytes.contains(&0) {
        std::borrow::Cow::Owned(
            bytes
                .iter()
                .copied()
                .filter(|byte| *byte != 0)
                .collect::<Vec<u8>>(),
        )
    } else {
        std::borrow::Cow::Borrowed(bytes)
    }
}

/// The published payload's channel, read from the install marker's first
/// line. `None` when the marker is absent (a pre-marker install or a foreign
/// tree) or carries no known channel.
#[must_use]
pub fn installed_channel(prefix: &Path) -> Option<&'static str> {
    // The installed marker can be UTF-16 (NUL-interleaved, BOM-prefixed) from
    // the Windows installer era; flattening the NULs and stripping a BOM keeps
    // the prefix proof working for both spellings.
    let bytes = std::fs::read(prefix.join("share/weave/.weave-install")).ok()?;
    let bytes = normalize_marker_bytes(&bytes);
    let marker = String::from_utf8_lossy(&bytes);
    // The first line must carry the retired installer's own write shape; that
    // exact prefix is the ownership proof, so a foreign marker never steers
    // anything. The string is an on-disk format, not a live reference.
    let channel = marker
        .lines()
        .next()?
        .trim()
        .strip_prefix("install-rust.sh channel ")?
        .trim();
    match channel {
        "stable" => Some("stable"),
        "beta" => Some("beta"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A marker's ps1-era encodings read back as their ASCII content, so an
    /// owned legacy prefix stays recognisable instead of falling through to
    /// the unowned path.
    #[pa_test_scratch::pa_test]
    #[test]
    fn installed_channel_reads_the_ps1_encoded_marker() {
        let dir = tempfile::TempDir::new().unwrap();
        let prefix = dir.path().join("prefix");
        let payload = prefix.join("share/weave");
        std::fs::create_dir_all(&payload).unwrap();
        let cases: [(&str, Vec<u8>, &str); 4] = [
            (
                "utf-16le",
                {
                    let text: Vec<u16> = "install-rust.sh channel beta\nversion 1\n"
                        .encode_utf16()
                        .collect();
                    let mut bytes = vec![0xFF, 0xFE];
                    for unit in &text {
                        bytes.extend_from_slice(&unit.to_le_bytes());
                    }
                    bytes
                },
                "beta",
            ),
            (
                "utf-8-bom",
                {
                    let mut bytes = vec![0xEF, 0xBB, 0xBF];
                    bytes.extend_from_slice(b"install-rust.sh channel stable\nversion 1\n");
                    bytes
                },
                "stable",
            ),
            (
                "utf-16be",
                {
                    let text: Vec<u16> = "install-rust.sh channel stable\nversion 1\n"
                        .encode_utf16()
                        .collect();
                    let mut bytes = vec![0xFE, 0xFF];
                    for unit in &text {
                        bytes.extend_from_slice(&unit.to_be_bytes());
                    }
                    bytes
                },
                "stable",
            ),
            (
                "ascii",
                b"install-rust.sh channel stable\nversion 1\n".to_vec(),
                "stable",
            ),
        ];
        for (name, bytes, expected) in cases {
            std::fs::write(payload.join(".weave-install"), &bytes).unwrap();
            assert_eq!(
                installed_channel(&prefix),
                Some(expected),
                "{name}: the ps1-era encoding reads back as its ASCII channel"
            );
        }
    }

    /// A stable or beta publish marker carries its channel; a foreign marker
    /// is never treated as one.
    #[pa_test_scratch::pa_test]
    #[test]
    fn installed_channel_reads_the_publish_marker() {
        let dir = tempfile::TempDir::new().unwrap();
        let prefix = dir.path().join("prefix");
        assert_eq!(installed_channel(&prefix), None);
        let share = prefix.join("share/weave");
        std::fs::create_dir_all(&share).unwrap();
        std::fs::write(
            share.join(".weave-install"),
            "install-rust.sh channel beta\nversion 0.10.0\n",
        )
        .unwrap();
        assert_eq!(installed_channel(&prefix), Some("beta"));
        std::fs::write(
            share.join(".weave-install"),
            "install-rust.sh channel stable\nversion 0.10.0\n",
        )
        .unwrap();
        assert_eq!(installed_channel(&prefix), Some("stable"));
        std::fs::write(share.join(".weave-install"), "nightly\n").unwrap();
        assert_eq!(installed_channel(&prefix), None);
        std::fs::write(
            share.join(".weave-install"),
            "other installer channel beta\n",
        )
        .unwrap();
        assert_eq!(installed_channel(&prefix), None);
        std::fs::write(share.join(".weave-install"), "channel beta\n").unwrap();
        assert_eq!(installed_channel(&prefix), None);
    }

    /// Only the payload binary of a marked prefix is a published install.
    #[pa_test_scratch::pa_test]
    #[test]
    fn installer_prefix_of_needs_the_payload_path_and_the_marker() {
        let dir = tempfile::TempDir::new().unwrap();
        let prefix = dir.path().join("prefix");
        let payload = prefix.join("share/weave");
        std::fs::create_dir_all(&payload).unwrap();
        let exe = payload.join(PAYLOAD_BINARY);
        assert_eq!(installer_prefix_of(&exe), None, "no marker: not owned");
        std::fs::write(
            payload.join(".weave-install"),
            "install-rust.sh channel beta\nversion 0.9.9-beta.10\n",
        )
        .unwrap();
        assert_eq!(installer_prefix_of(&exe), Some(prefix.clone()));
        // A binary elsewhere in the tree, or a Nix store path, is not.
        assert_eq!(installer_prefix_of(&payload.join("other")), None);
        assert_eq!(installer_prefix_of(&prefix.join("releases/0.9.8/wv")), None);
    }
}
