//! Explicit `@path` media tokens in submitted editor text. The parser is
//! text-only and never globs: a bare `@path` or a quoted `@"path with
//! spaces"` names one media path, resolved against the session cwd. The
//! `@path` text stays in the prompt; the daemon receives the resolved paths
//! separately and expands them after admission.

use std::path::{Path, PathBuf};

/// One `@path` token from the submitted text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaPath {
    /// The path as written, without the leading `@`.
    pub raw: String,
    /// The path resolved against the cwd, with `~` expanded.
    pub resolved: PathBuf,
    /// The resolved path does not exist.
    pub missing: bool,
}

/// Collect every explicit `@path` token in one submitted prompt. A token
/// starts at `@` on a word boundary, so an address like `user@host` never
/// counts. Wildcards are literal names, not patterns.
#[must_use]
pub fn collect_media_paths(text: &str, cwd: &Path) -> Vec<MediaPath> {
    parse_tokens(text)
        .into_iter()
        .filter(|raw| {
            if !has_media_extension(raw) {
                return false;
            }
            let resolved = resolve_path(raw, cwd);
            // A directory named `clip.mp4` is not media. Missing files stay
            // named so the prompt reports the missing attachment.
            !resolved.exists() || resolved.is_file()
        })
        .map(|raw| {
            let resolved = resolve_path(&raw, cwd);
            let missing = !resolved.exists();
            MediaPath {
                raw,
                resolved,
                missing,
            }
        })
        .collect()
}

/// Extensions that name media even when the file is missing. A bare `@here`
/// mention stays ordinary text; `@missing.wav` is a missing attachment.
fn has_media_extension(raw: &str) -> bool {
    let extension = Path::new(raw)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    matches!(
        extension.as_deref(),
        Some(
            "wav"
                | "mp3"
                | "m4a"
                | "ogg"
                | "flac"
                | "webm"
                | "mp4"
                | "mov"
                | "m4v"
                | "mkv"
                | "avi"
                | "flv"
                | "ts"
                | "m2ts"
                | "3gp"
                | "wmv"
                | "mpg"
                | "mpeg"
                | "ogv"
        )
    )
}

/// The raw token bodies (without `@`) in text order.
fn parse_tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut chars = text.char_indices().peekable();
    while let Some((index, character)) = chars.next() {
        if character != '@' || !is_token_start(text, index) {
            continue;
        }
        match chars.peek() {
            Some((_, '"')) => {
                let _ = chars.next();
                let mut raw = String::new();
                let mut closed = false;
                while let Some((_, character)) = chars.next() {
                    match character {
                        '\\' => {
                            if let Some((_, escaped)) = chars.next() {
                                raw.push(escaped);
                            }
                        }
                        '"' => {
                            closed = true;
                            break;
                        }
                        other => raw.push(other),
                    }
                }
                if closed && !raw.is_empty() {
                    tokens.push(raw);
                }
            }
            Some((_, next)) if next.is_whitespace() => {}
            Some(_) => {
                let mut raw = String::new();
                while let Some((_, character)) = chars.peek() {
                    if character.is_whitespace() {
                        break;
                    }
                    raw.push(*character);
                    let _ = chars.next();
                }
                if !raw.is_empty() && !raw.starts_with('@') {
                    tokens.push(raw);
                }
            }
            None => {}
        }
    }
    tokens
}

/// `@` starts a token at the start of the text or after whitespace.
fn is_token_start(text: &str, index: usize) -> bool {
    text[..index]
        .chars()
        .next_back()
        .is_none_or(char::is_whitespace)
}

/// Resolve one token against the cwd; `~` and `~/...` use the home directory.
fn resolve_path(raw: &str, cwd: &Path) -> PathBuf {
    let path = if raw == "~" {
        home_dir().unwrap_or_else(|| PathBuf::from(raw))
    } else if let Some(rest) = raw.strip_prefix("~/") {
        home_dir().map_or_else(|| PathBuf::from(raw), |home| home.join(rest))
    } else {
        PathBuf::from(raw)
    };
    if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().to_path_buf();
        (dir, path)
    }

    #[test]
    fn bare_relative_tokens_resolve_against_the_cwd() {
        let (_guard, dir) = temp_dir();
        std::fs::write(dir.join("clip.wav"), b"RIFF").expect("write fixture");
        let paths = collect_media_paths("listen to @clip.wav now", &dir);
        assert_eq!(
            paths,
            vec![MediaPath {
                raw: "clip.wav".to_string(),
                resolved: dir.join("clip.wav"),
                missing: false,
            }]
        );
    }

    #[test]
    fn quoted_tokens_keep_spaces() {
        let (_guard, dir) = temp_dir();
        std::fs::write(dir.join("my clip.wav"), b"RIFF").expect("write fixture");
        let paths = collect_media_paths("watch @\"my clip.wav\" please", &dir);
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0].raw, "my clip.wav");
        assert_eq!(paths[0].resolved, dir.join("my clip.wav"));
        assert!(!paths[0].missing);
    }

    #[test]
    fn absolute_and_multiple_tokens_keep_text_order() {
        let (_guard, dir) = temp_dir();
        let first = dir.join("one.wav");
        let second = dir.join("two.mp4");
        std::fs::write(&first, b"wav").expect("write fixture");
        std::fs::write(&second, b"mp4").expect("write fixture");
        let text = format!(
            "@{} and @{}",
            first.to_string_lossy(),
            second.to_string_lossy()
        );
        let paths = collect_media_paths(&text, &dir);
        assert_eq!(
            paths,
            vec![
                MediaPath {
                    raw: first.to_string_lossy().to_string(),
                    resolved: first,
                    missing: false,
                },
                MediaPath {
                    raw: second.to_string_lossy().to_string(),
                    resolved: second,
                    missing: false,
                },
            ]
        );
    }

    #[test]
    fn a_missing_path_is_flagged_not_sent() {
        let (_guard, dir) = temp_dir();
        let paths = collect_media_paths("see @gone.wav", &dir);
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0].resolved, dir.join("gone.wav"));
        assert!(paths[0].missing);
    }

    #[test]
    fn email_addresses_and_lone_at_signs_are_not_media_tokens() {
        let (_guard, dir) = temp_dir();
        assert_eq!(
            collect_media_paths("mail user@example.com", &dir),
            Vec::new()
        );
        assert_eq!(collect_media_paths("just @ here", &dir), Vec::new());
        assert_eq!(collect_media_paths("@@clip.wav", &dir), Vec::new());
        assert_eq!(collect_media_paths("ping @here", &dir), Vec::new());
        std::fs::write(dir.join("notes.md"), "text").unwrap();
        assert_eq!(collect_media_paths("read @notes.md", &dir), Vec::new());
        std::fs::write(dir.join("LICENSE"), "text").unwrap();
        assert_eq!(collect_media_paths("read @LICENSE", &dir), Vec::new());
        std::fs::create_dir(dir.join("folder.mp4")).unwrap();
        assert_eq!(collect_media_paths("read @folder.mp4", &dir), Vec::new());
    }

    #[test]
    fn wildcards_stay_literal_names_without_globbing() {
        let (_guard, dir) = temp_dir();
        std::fs::write(dir.join("tone.wav"), b"RIFF").expect("write fixture");
        let paths = collect_media_paths("@*.wav", &dir);
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0].raw, "*.wav");
        assert_eq!(paths[0].resolved, dir.join("*.wav"));
        assert!(paths[0].missing, "the wildcard is never expanded");
    }

    #[test]
    fn an_unterminated_quote_never_names_a_path() {
        let (_guard, dir) = temp_dir();
        assert_eq!(collect_media_paths("@\"my clip.wav", &dir), Vec::new());
    }

    #[test]
    fn tilde_resolves_to_the_home_directory() {
        let home = home_dir().expect("home");
        let paths = collect_media_paths("@~/clip.wav", Path::new("/elsewhere"));
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0].resolved, home.join("clip.wav"));
    }
}
