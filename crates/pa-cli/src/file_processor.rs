//! `@file` argument expansion for the initial prompt. Images attach as
//! base64 (the same magic-byte sniff and 4.5MB inline limit as before);
//! audio and video containers become explicit media paths, expanded once the
//! model's accepted input kinds are known. Text and unknown binary keep the
//! existing `<file name>` behavior.
//! No resize engine: an oversized image under auto-resize falls back to the
//! converter-unavailable text (`[Image omitted: ...]`) TS emits.

use std::fmt::Write as _;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use pa_agent::types::{AudioContent, ImageContent};
use serde_json::Map as JsonMap;

/// 4.5MB of base64 payload, headroom below the provider's 5MB limit.
const DEFAULT_MAX_BYTES: usize = 4_500_000;

/// The bounded prefix the media-container sniff reads: `ftyp`, EBML
/// `Tracks`, and codec headers sit near the start, and a media file is never
/// read whole just to classify it.
const SNIFF_BYTES: usize = 256 * 1024;

/// The expanded first prompt: @file text blocks joined into one string,
/// image attachments, and the audio/video paths still to expand.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ProcessedFiles {
    pub text: String,
    pub images: Vec<ImageContent>,
    /// Audio and video containers named on the command line, in argument
    /// order. The run path expands them after model resolution.
    pub media_paths: Vec<PathBuf>,
}

/// One expanded media path's contribution to the first prompt.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ExpandedMedia {
    pub text: String,
    pub images: Vec<ImageContent>,
    pub audios: Vec<AudioContent>,
}

/// The boxed future one media expansion returns.
pub type MediaExpandFuture<'a> = Pin<
    Box<
        dyn std::future::Future<Output = Result<pa_core::media_attach::AttachedMedia, String>>
            + Send
            + 'a,
    >,
>;

/// The media-expansion seam. Production delegates to
/// `pa_core::media_attach`; tests inject a fake so no Python or `PyAV` is
/// needed, and errors travel as their user-facing refusal text.
pub trait MediaExpander {
    /// Expand one media path for the request's accepted input kinds.
    fn expand<'a>(
        &'a self,
        request: &'a pa_core::media_attach::MediaAttachRequest,
    ) -> MediaExpandFuture<'a>;
}

/// The production expander: `pa_core::media_attach::expand_media_path`,
/// with the error flattened to its display text.
pub struct CoreMediaExpander;

impl MediaExpander for CoreMediaExpander {
    fn expand<'a>(
        &'a self,
        request: &'a pa_core::media_attach::MediaAttachRequest,
    ) -> MediaExpandFuture<'a> {
        Box::pin(async move {
            pa_core::media_attach::expand_media_path(request)
                .await
                .map_err(|error| error.to_string())
        })
    }
}

/// The first prompt text: the file/stdin/message text with the expanded
/// media text appended after it, or the media text alone when nothing else
/// was given.
#[must_use]
pub fn initial_prompt_with_media(initial: Option<&str>, media_text: &str) -> Option<String> {
    match (initial, media_text.is_empty()) {
        (Some(message), true) => Some(message.to_string()),
        (Some(message), false) => Some(format!("{message}\n\n{media_text}")),
        (None, false) => Some(media_text.to_string()),
        (None, true) => None,
    }
}

/// Expand every named media path, appending each refusal as a named
/// `<file name>` block instead of failing the run: an unreadable, oversized,
/// or unsupported media path never rides as binary and never hides the rest
/// of the prompt.
pub async fn expand_media_paths(
    paths: &[PathBuf],
    accepts_images: bool,
    accepts_audio: bool,
    expander: &dyn MediaExpander,
) -> ExpandedMedia {
    let mut attached = ExpandedMedia::default();
    for path in paths {
        let request = pa_core::media_attach::MediaAttachRequest {
            path: path.clone(),
            accepts_images,
            accepts_audio,
            ..Default::default()
        };
        match expander.expand(&request).await {
            Ok(media) => {
                if !media.text.is_empty() {
                    if !attached.text.is_empty() {
                        attached.text.push('\n');
                    }
                    attached.text.push_str(&media.text);
                }
                attached.images.extend(media.images);
                attached.audios.extend(media.audios);
            }
            Err(refusal) => {
                let _ = writeln!(
                    attached.text,
                    "<file name=\"{}\">{refusal}</file>",
                    path.display()
                );
            }
        }
    }
    attached
}

/// A file-argument failure: the exact stderr line printed before exit 1.
#[derive(Debug, Clone, PartialEq)]
pub struct FileProcessingError {
    pub message: String,
}

/// Expand the `@file` arguments: every argument resolves against the
/// cwd (with the TS macOS filename variants), a missing file fails the
/// run, and an empty file is skipped. An image attaches as base64, an audio
/// or video container becomes a media path for later expansion, and anything
/// else embeds as a `<file name>` text block.
pub fn process_file_arguments(
    file_args: &[String],
    cwd: &Path,
    auto_resize_images: bool,
) -> Result<ProcessedFiles, FileProcessingError> {
    let mut processed = ProcessedFiles::default();
    for file_arg in file_args {
        let resolved = pa_core::resolve_read_path(file_arg, &cwd.to_string_lossy());
        let absolute_path = PathBuf::from(&resolved);
        let metadata = std::fs::metadata(&absolute_path).map_err(|_| FileProcessingError {
            message: format!("Error: File not found: {resolved}"),
        })?;
        if metadata.len() == 0 {
            continue;
        }
        let is_media =
            is_media_container_from_path(&absolute_path).map_err(|error| FileProcessingError {
                message: format!("Error: Could not read file {resolved}: {error}"),
            })?;
        // An audio or video container carries the path only. Expansion
        // happens once the resolved model's input kinds are known.
        if is_media {
            processed.media_paths.push(absolute_path);
        } else {
            match pa_tui::image_load::load_image_from_path(&absolute_path) {
                // An image: attach the payload (the same sniff the paste path
                // uses), with the auto-resize setting gating the size limit.
                Ok(Some(image)) => {
                    if auto_resize_images && image.data.len() > DEFAULT_MAX_BYTES {
                        let _ = writeln!(
                            processed.text,
                            "<file name=\"{resolved}\">[Image omitted: could not be resized below the inline image size limit.]</file>"
                        );
                        continue;
                    }
                    processed.images.push(ImageContent {
                        data: image.data,
                        mime_type: image.mime_type,
                        rest: JsonMap::new(),
                    });
                    let _ = writeln!(processed.text, "<file name=\"{resolved}\"></file>");
                }
                // Not an image: embed the content in a file block (Node's utf-8 read decodes
                // invalid sequences lossily, so binary non-image files embed instead of failing).
                Ok(None) => {
                    let bytes =
                        std::fs::read(&absolute_path).map_err(|error| FileProcessingError {
                            message: format!("Error: Could not read file {resolved}: {error}"),
                        })?;
                    let content = String::from_utf8_lossy(&bytes);
                    let _ = writeln!(
                        processed.text,
                        "<file name=\"{resolved}\">\n{content}\n</file>"
                    );
                }
                Err(error) => {
                    return Err(FileProcessingError {
                        message: format!("Error: Could not read file {resolved}: {error}"),
                    });
                }
            }
        }
    }
    Ok(processed)
}

/// Read the bounded sniff prefix of one file and classify its container.
fn is_media_container_from_path(path: &Path) -> std::io::Result<bool> {
    let file = std::fs::File::open(path)?;
    let mut prefix = Vec::new();
    file.take(SNIFF_BYTES as u64).read_to_end(&mut prefix)?;
    Ok(is_media_container(&prefix))
}

/// Whether one bounded prefix carries an audio or video container
/// signature (the extension never decides). The expansion library does the
/// exact audio/video split; this only keeps non-media files on the text and
/// image paths.
fn is_media_container(bytes: &[u8]) -> bool {
    if bytes.len() >= 12
        && (bytes.starts_with(b"RIFF") || bytes.starts_with(b"RF64"))
        && &bytes[8..12] == b"WAVE"
    {
        return true;
    }
    if bytes.starts_with(b"fLaC") || bytes.starts_with(b"OggS") || bytes.starts_with(b"ID3") {
        return true;
    }
    if is_mpeg_frame_sync(bytes) {
        return true;
    }
    // ISO base media: MP4, MOV, M4A, M4V.
    if bytes.get(4..8) == Some(b"ftyp") {
        return true;
    }
    // EBML: WebM and Matroska.
    bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3])
}

/// An MPEG audio frame sync (`0xFFE`, the MPEG/ADTS header prefix). Layer I
/// headers (`0xFE`/`0xFF`) are excluded so a UTF-16 BOM or a run of `0xFF`
/// bytes stays on the lossy text path.
fn is_mpeg_frame_sync(bytes: &[u8]) -> bool {
    matches!(
        bytes,
        [0xff, second, ..] if second & 0xe0 == 0xe0 && *second != 0xfe && *second != 0xff
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().to_path_buf();
        (dir, path)
    }

    /// A minimal WAV header: the RIFF/WAVE magic the container sniff reads.
    fn wav_bytes() -> Vec<u8> {
        let mut bytes = b"RIFF".to_vec();
        bytes.extend(36u32.to_le_bytes());
        bytes.extend(b"WAVEfmt ");
        bytes.extend(16u32.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(8_000u32.to_le_bytes());
        bytes.extend(16_000u32.to_le_bytes());
        bytes.extend(2u16.to_le_bytes());
        bytes.extend(16u16.to_le_bytes());
        bytes.extend(b"data");
        bytes.extend(0u32.to_le_bytes());
        bytes
    }

    /// A minimal MP4 `ftyp` box: the ISO base media signature.
    fn mp4_bytes() -> Vec<u8> {
        let mut bytes = 24u32.to_be_bytes().to_vec();
        bytes.extend(b"ftypisom");
        bytes.extend(0x200u32.to_be_bytes());
        bytes.extend(b"isomiso2mp41");
        bytes
    }

    /// A fake expansion seam: WAV names yield one audio block, video names
    /// yield a text label plus one frame and its audio, and `broken.wav`
    /// yields a refusal. No Python or `PyAV` is involved.
    struct FakeExpander;

    impl MediaExpander for FakeExpander {
        fn expand<'a>(
            &'a self,
            request: &'a pa_core::media_attach::MediaAttachRequest,
        ) -> MediaExpandFuture<'a> {
            Box::pin(async move {
                let name = request
                    .path
                    .file_name()
                    .and_then(std::ffi::OsStr::to_str)
                    .unwrap_or_default()
                    .to_string();
                if name == "broken.wav" {
                    return Err("[Audio refused: the fake cannot decode it.]".to_string());
                }
                let is_wav =
                    request.path.extension().and_then(std::ffi::OsStr::to_str) == Some("wav");
                if is_wav {
                    return Ok(pa_core::media_attach::AttachedMedia {
                        text: String::new(),
                        images: Vec::new(),
                        audios: vec![AudioContent {
                            data: "UklGRg==".to_string(),
                            mime_type: "audio/wav".to_string(),
                            rest: JsonMap::new(),
                        }],
                    });
                }
                Ok(pa_core::media_attach::AttachedMedia {
                    text: format!(
                        "<file name=\"{}\">[video frames 0.0-1.0s]</file>",
                        request.path.display()
                    ),
                    images: vec![ImageContent {
                        data: "ZnJhbWU=".to_string(),
                        mime_type: "image/jpeg".to_string(),
                        rest: JsonMap::new(),
                    }],
                    audios: vec![AudioContent {
                        data: "YXVkaW8=".to_string(),
                        mime_type: "audio/wav".to_string(),
                        rest: JsonMap::new(),
                    }],
                })
            })
        }
    }

    #[test]
    fn text_files_embed_in_file_blocks() {
        let (_guard, dir) = temp_dir();
        let file = dir.join("notes.md");
        std::fs::write(&file, "the content").expect("write fixture");
        let processed = process_file_arguments(&[file.to_string_lossy().to_string()], &dir, true)
            .expect("process");
        assert_eq!(processed.images, Vec::new());
        assert_eq!(
            processed.text,
            format!(
                "<file name=\"{}\">\nthe content\n</file>\n",
                file.to_string_lossy()
            )
        );
    }

    #[test]
    fn relative_paths_resolve_against_the_cwd() {
        let (_guard, dir) = temp_dir();
        std::fs::write(dir.join("a.txt"), "relative").expect("write fixture");
        let processed =
            process_file_arguments(&["a.txt".to_string()], &dir, true).expect("process");
        assert!(processed.text.contains("relative"));
        assert!(processed.text.contains(&format!(
            "<file name=\"{}\">",
            dir.join("a.txt").to_string_lossy()
        )));
    }

    #[test]
    fn missing_file_fails_with_the_ts_error() {
        let (_guard, dir) = temp_dir();
        let missing = dir.join("nope.txt").to_string_lossy().to_string();
        let error = process_file_arguments(std::slice::from_ref(&missing), &dir, true).unwrap_err();
        assert_eq!(error.message, format!("Error: File not found: {missing}"));
    }

    #[test]
    fn empty_files_are_skipped() {
        let (_guard, dir) = temp_dir();
        let file = dir.join("empty.txt");
        std::fs::write(&file, "").expect("write fixture");
        let processed = process_file_arguments(&[file.to_string_lossy().to_string()], &dir, true)
            .expect("process");
        assert_eq!(processed, ProcessedFiles::default());
    }

    #[test]
    fn images_attach_as_base64_content() {
        let (_guard, dir) = temp_dir();
        // A minimal 1x1 PNG (the magic prefix the sniffer matches).
        let png: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
        ];
        let file = dir.join("pixel.png");
        std::fs::write(&file, png).expect("write fixture");
        let processed = process_file_arguments(&[file.to_string_lossy().to_string()], &dir, true)
            .expect("process");
        assert_eq!(processed.images.len(), 1);
        assert_eq!(processed.images[0].mime_type, "image/png");
        assert!(processed.text.contains(&format!(
            "<file name=\"{}\"></file>",
            file.to_string_lossy()
        )));
    }

    #[test]
    fn oversized_images_under_auto_resize_get_the_omitted_note() {
        let (_guard, dir) = temp_dir();
        // A PNG-magic payload whose base64 exceeds the 4.5MB limit.
        let mut png = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        png.extend(std::iter::repeat_n(0u8, 4_000_000));
        let file = dir.join("huge.png");
        std::fs::write(&file, &png).expect("write fixture");
        let processed = process_file_arguments(&[file.to_string_lossy().to_string()], &dir, true)
            .expect("process");
        assert_eq!(processed.images, Vec::new());
        assert!(processed
            .text
            .contains("[Image omitted: could not be resized below the inline image size limit.]"));
    }

    #[test]
    fn non_utf8_files_embed_lossily() {
        let (_guard, dir) = temp_dir();
        let file = dir.join("blob.bin");
        std::fs::write(&file, [0xff, 0xfe, b'x']).expect("write fixture");
        let processed = process_file_arguments(&[file.to_string_lossy().to_string()], &dir, true)
            .expect("process");
        assert!(processed.text.contains('x'));
        assert!(processed.text.contains('\u{fffd}'));
        assert_eq!(processed.images, Vec::new());
    }

    #[test]
    fn auto_resize_off_attaches_the_raw_payload() {
        let (_guard, dir) = temp_dir();
        let mut png = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        png.extend(std::iter::repeat_n(0u8, 4_000_000));
        let file = dir.join("huge.png");
        std::fs::write(&file, &png).expect("write fixture");
        let processed = process_file_arguments(&[file.to_string_lossy().to_string()], &dir, false)
            .expect("process");
        assert_eq!(processed.images.len(), 1);
    }

    #[tokio::test]
    async fn a_wav_argument_becomes_a_media_path_and_expands_to_audio() {
        let (_guard, dir) = temp_dir();
        let file = dir.join("tone.wav");
        std::fs::write(&file, wav_bytes()).expect("write fixture");
        let processed = process_file_arguments(&[file.to_string_lossy().to_string()], &dir, true)
            .expect("process");
        assert_eq!(processed.media_paths, vec![file.clone()]);
        assert_eq!(processed.text, "");
        assert!(processed.images.is_empty());

        let expanded = expand_media_paths(&processed.media_paths, true, true, &FakeExpander).await;
        assert_eq!(
            expanded.audios,
            vec![AudioContent {
                data: "UklGRg==".to_string(),
                mime_type: "audio/wav".to_string(),
                rest: JsonMap::new(),
            }]
        );
        assert!(expanded.images.is_empty());
    }

    #[tokio::test]
    async fn an_mp4_argument_never_embeds_binary_and_expands_to_frames_and_audio() {
        let (_guard, dir) = temp_dir();
        let file = dir.join("clip.mp4");
        std::fs::write(&file, mp4_bytes()).expect("write fixture");
        let processed = process_file_arguments(&[file.to_string_lossy().to_string()], &dir, true)
            .expect("process");
        assert_eq!(processed.media_paths, vec![file.clone()]);
        assert_eq!(processed.text, "", "container bytes never enter the prompt");
        assert!(processed.images.is_empty());

        let expanded = expand_media_paths(&processed.media_paths, true, true, &FakeExpander).await;
        assert!(expanded.text.contains("video frames 0.0-1.0s"));
        assert_eq!(expanded.images.len(), 1);
        assert_eq!(expanded.images[0].mime_type, "image/jpeg");
        assert_eq!(expanded.audios.len(), 1);
        assert!(!expanded.text.contains("ftyp"));
    }

    #[test]
    fn the_first_prompt_appends_media_text_after_the_file_text() {
        assert_eq!(
            initial_prompt_with_media(Some("read this"), "frames").as_deref(),
            Some("read this\n\nframes")
        );
        assert_eq!(
            initial_prompt_with_media(None, "frames").as_deref(),
            Some("frames")
        );
        assert_eq!(
            initial_prompt_with_media(Some("read this"), "").as_deref(),
            Some("read this")
        );
        assert_eq!(initial_prompt_with_media(None, ""), None);
    }

    #[tokio::test]
    async fn a_media_refusal_is_a_named_file_block() {
        let (_guard, dir) = temp_dir();
        let file = dir.join("broken.wav");
        std::fs::write(&file, wav_bytes()).expect("write fixture");
        let processed = process_file_arguments(&[file.to_string_lossy().to_string()], &dir, true)
            .expect("process");
        let expanded = expand_media_paths(&processed.media_paths, true, true, &FakeExpander).await;
        assert_eq!(
            expanded.text,
            format!(
                "<file name=\"{}\">[Audio refused: the fake cannot decode it.]</file>\n",
                file.display()
            )
        );
        assert!(expanded.images.is_empty());
        assert!(expanded.audios.is_empty());
    }

    #[test]
    fn images_and_media_paths_stay_separate() {
        let (_guard, dir) = temp_dir();
        let png: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
        ];
        let image = dir.join("pixel.png");
        let audio = dir.join("tone.wav");
        std::fs::write(&image, png).expect("write image fixture");
        std::fs::write(&audio, wav_bytes()).expect("write audio fixture");
        let processed = process_file_arguments(
            &[
                image.to_string_lossy().to_string(),
                audio.to_string_lossy().to_string(),
            ],
            &dir,
            true,
        )
        .expect("process");
        assert_eq!(processed.images.len(), 1);
        assert_eq!(processed.images[0].mime_type, "image/png");
        assert_eq!(processed.media_paths, vec![audio]);
    }
}
