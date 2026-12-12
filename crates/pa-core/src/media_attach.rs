//! Host-side media attachment: bounded, already-decoded prompt media.
//!
//! Video paths expand through the `read_video.expand` Python module in the
//! session's kernel interpreter; audio paths are decoded here. Every bundle
//! is bounded before it reaches a user message: frame count, per-image and
//! total decoded bytes, and text size. The expander's diagnostics ride
//! stderr; a failed run is an error with the bounded stderr tail, never a
//! silently empty attachment.

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use base64::Engine as _;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use pa_agent::types::{AudioContent, ImageContent};

/// Default frame budget for a video attachment.
const DEFAULT_MAX_FRAMES: usize = 12;
/// Hard frame ceiling; callers cannot raise it.
const MAX_FRAMES: usize = 24;
/// Default long-edge limit for extracted frames.
const DEFAULT_MAX_DIMENSION: u32 = 768;
/// Maximum decoded size of one frame.
const MAX_IMAGE_BYTES: usize = 1024 * 1024;
/// Maximum decoded size of the attached audio track.
const MAX_AUDIO_BYTES: usize = 25 * 1024 * 1024;
/// Maximum decoded size of the whole bundle (frames plus audio).
const MAX_TOTAL_DECODED_BYTES: usize = 32 * 1024 * 1024;
/// Maximum prompt text the expander may add.
const MAX_TEXT_BYTES: usize = 16 * 1024;
/// Maximum expander stdout; a larger response is refused.
const MAX_STDOUT_BYTES: usize = 32 * 1024 * 1024;
/// Maximum retained expander stderr (the tail, for error messages).
const MAX_STDERR_BYTES: usize = 64 * 1024;
/// Bytes inspected when sniffing a file's container.
const SNIFF_BYTES: usize = 64 * 1024;
/// Default wall-clock bound for one expansion.
const EXPAND_TIMEOUT: Duration = Duration::from_secs(60);

/// One media expansion request.
#[derive(Debug, Clone)]
pub struct MediaAttachRequest {
    pub path: PathBuf,
    /// Video interval start in seconds.
    pub start: Option<f64>,
    /// Video interval end in seconds.
    pub end: Option<f64>,
    /// Frames per second to sample.
    pub fps: f64,
    /// Maximum number of frames; capped at [`MAX_FRAMES`].
    pub max_frames: usize,
    /// Long-edge limit for extracted frames.
    pub max_dimension: u32,
    /// Whether to attach the video's audio track.
    pub audio: bool,
    /// Whether the target model accepts image input.
    pub accepts_images: bool,
    /// Whether the target model accepts audio input.
    pub accepts_audio: bool,
}

impl Default for MediaAttachRequest {
    fn default() -> Self {
        Self {
            path: PathBuf::new(),
            start: None,
            end: None,
            fps: 1.0,
            max_frames: DEFAULT_MAX_FRAMES,
            max_dimension: DEFAULT_MAX_DIMENSION,
            audio: true,
            accepts_images: true,
            accepts_audio: true,
        }
    }
}

/// The bounded media bundle an expansion produced.
#[derive(Debug, Default, Clone)]
pub struct AttachedMedia {
    pub text: String,
    pub images: Vec<ImageContent>,
    pub audios: Vec<AudioContent>,
}

/// A user-facing attachment refusal. Display is the whole message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaAttachError {
    message: String,
}

impl MediaAttachError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for MediaAttachError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for MediaAttachError {}

/// The Python interpreter that hosts `read_video.expand`.
///
/// Resolution order: a non-empty `PRIME_AGENT_KERNEL_PYTHON`, then the
/// kernel venv interpreter when it exists. The venv bootstraps on the first
/// Python session, so a missing venv names both remedies.
///
/// # Errors
///
/// Returns a refusal when neither interpreter exists.
pub(crate) fn media_python() -> Result<PathBuf, MediaAttachError> {
    let override_python = std::env::var("PRIME_AGENT_KERNEL_PYTHON").ok();
    let venv_python = crate::kernel::kernel_venv_python(&crate::kernel::kernel_venv_dir());
    select_media_python(override_python.as_deref(), &venv_python)
}

fn select_media_python(
    override_python: Option<&str>,
    venv_python: &Path,
) -> Result<PathBuf, MediaAttachError> {
    if let Some(value) = override_python.filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(value));
    }
    if venv_python.is_file() {
        return Ok(venv_python.to_path_buf());
    }
    Err(MediaAttachError::new(format!(
        "media attachments need the Python kernel runtime: open a Python session once to bootstrap it, or set PRIME_AGENT_KERNEL_PYTHON to a Python with prime-agent-runtime installed (looked for {})",
        venv_python.display()
    )))
}

/// Whether a bounded prefix names a supported audio or video container.
/// This is the one container classifier; CLI attachment and the host expander
/// must not disagree about which files are media.
#[must_use]
pub fn is_media_container(prefix: &[u8]) -> bool {
    !matches!(sniff_media(prefix), MediaKind::Unknown)
}

/// Whether expanding this path needs the Python video reader rather than the
/// native audio path. Missing or unreadable files return `false`: expansion
/// reports the real error without paying for a kernel warm-up.
#[must_use]
pub fn requires_kernel(path: &Path) -> bool {
    read_prefix(path, 512).is_ok_and(|prefix| matches!(sniff_media(&prefix), MediaKind::Video))
}

/// Expand one media path into prompt content.
///
/// WAV, MP3, M4A, OGG, `WebM`, and FLAC files attach as one audio block; a
/// video container expands into frames (and its audio track when the model
/// accepts audio). Anything else is refused. Audio is never silently
/// dropped: a model that cannot accept it receives explicit omission text.
///
/// # Errors
///
/// Returns the refusal for an unsupported file, an unbounded file, a missing
/// interpreter, a failed expander, or a malformed response.
pub async fn expand_media_path(
    req: &MediaAttachRequest,
) -> Result<AttachedMedia, MediaAttachError> {
    let prefix = read_prefix(&req.path, SNIFF_BYTES)?;
    match sniff_media(&prefix) {
        MediaKind::Audio(format) => expand_audio(req, format),
        MediaKind::Video => expand_video(req).await,
        MediaKind::Unknown => Err(MediaAttachError::new(format!(
            "unsupported media file {}: expected a video (mp4, mov, webm, mkv, avi) or audio (wav, mp3, m4a, ogg, flac)",
            display_name(&req.path)
        ))),
    }
}

/// Expand a video path into bounded frames plus its audio track.
///
/// # Errors
///
/// Returns the refusal for a model without image input, a missing
/// interpreter, a failed expander, or a malformed response.
pub(crate) async fn expand_video(
    req: &MediaAttachRequest,
) -> Result<AttachedMedia, MediaAttachError> {
    if !req.accepts_images {
        return Err(MediaAttachError::new(format!(
            "video attachment {} needs a model that accepts image input",
            display_name(&req.path)
        )));
    }
    let python = media_python()?;
    expand_video_with_python(&python, req, EXPAND_TIMEOUT).await
}

async fn expand_video_with_python(
    python: &Path,
    req: &MediaAttachRequest,
    timeout: Duration,
) -> Result<AttachedMedia, MediaAttachError> {
    let path = req.path.to_str().ok_or_else(|| {
        MediaAttachError::new(format!(
            "media attachment path is not valid UTF-8: {}",
            req.path.display()
        ))
    })?;
    let max_frames = req.max_frames.clamp(1, MAX_FRAMES);
    let max_dimension = req.max_dimension.max(1);
    let fps = if req.fps.is_finite() && req.fps > 0.0 {
        req.fps
    } else {
        1.0
    };
    let request = serde_json::json!({
        "path": path,
        "start": req.start,
        "end": req.end,
        "fps": fps,
        "max_frames": max_frames,
        "max_dimension": max_dimension,
        "audio": req.audio,
        "accepts_audio": req.accepts_audio,
        "accepts_images": req.accepts_images,
    });
    let mut request_bytes = serde_json::to_vec(&request)
        .map_err(|error| MediaAttachError::new(format!("media request encode failed: {error}")))?;
    request_bytes.push(b'\n');

    let mut child = Command::new(python)
        .arg("-m")
        .arg("read_video.expand")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| {
            MediaAttachError::new(format!(
                "media attachment needs the Python kernel runtime at {}: {error}; open a Python session once to bootstrap it, or set PRIME_AGENT_KERNEL_PYTHON",
                python.display()
            ))
        })?;

    let exchange = tokio::time::timeout(timeout, async {
        let Some(mut stdin) = child.stdin.take() else {
            return Err(MediaAttachError::new(
                "media expander stdin was not captured",
            ));
        };
        stdin.write_all(&request_bytes).await.map_err(|error| {
            MediaAttachError::new(format!("media expander request write failed: {error}"))
        })?;
        stdin.shutdown().await.map_err(|error| {
            MediaAttachError::new(format!("media expander request close failed: {error}"))
        })?;
        drop(stdin);
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| MediaAttachError::new("media expander stdout was not captured"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| MediaAttachError::new("media expander stderr was not captured"))?;
        let (stdout, stderr) = tokio::try_join!(
            read_capped(stdout, MAX_STDOUT_BYTES),
            read_tail(stderr, MAX_STDERR_BYTES)
        )
        .map_err(|error| {
            MediaAttachError::new(format!("media expander output read failed: {error}"))
        })?;
        let status = child.wait().await.map_err(|error| {
            MediaAttachError::new(format!("media expander wait failed: {error}"))
        })?;
        Ok::<_, MediaAttachError>((stdout, stderr, status))
    })
    .await;

    let (stdout, stderr, status) = match exchange {
        Err(_) => {
            let _ = child.kill().await;
            return Err(MediaAttachError::new(format!(
                "read_video.expand timed out after {:.1}s",
                timeout.as_secs_f64()
            )));
        }
        Ok(Err(error)) => {
            let _ = child.kill().await;
            return Err(error);
        }
        Ok(Ok(parts)) => parts,
    };
    let stderr_tail = bounded_stderr_tail(&stderr);
    if !status.success() {
        return Err(MediaAttachError::new(expander_exit_error(
            status,
            &stderr_tail,
        )));
    }
    parse_response(&stdout, &req.path, max_frames)
}

fn expander_exit_error(status: std::process::ExitStatus, stderr_tail: &str) -> String {
    let detail = if stderr_tail.is_empty() {
        "no diagnostics on stderr".to_string()
    } else {
        format!("stderr: {stderr_tail}")
    };
    format!("read_video.expand failed ({status}): {detail}")
}

fn bounded_stderr_tail(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr).trim_end().to_string()
}

#[derive(Debug, Deserialize)]
struct ExpandResponse {
    #[serde(default)]
    text: String,
    #[serde(default)]
    images: Vec<RawImage>,
    #[serde(default)]
    audios: Vec<RawAudio>,
    #[serde(default)]
    omitted: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct RawImage {
    #[serde(rename = "mimeType")]
    mime_type: String,
    data: String,
    #[serde(default)]
    #[allow(dead_code)]
    label: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawAudio {
    #[serde(rename = "mimeType")]
    mime_type: String,
    data: String,
}

fn parse_response(
    stdout: &[u8],
    path: &Path,
    max_frames: usize,
) -> Result<AttachedMedia, MediaAttachError> {
    let response: ExpandResponse = serde_json::from_slice(stdout).map_err(|error| {
        MediaAttachError::new(format!(
            "read_video.expand returned malformed JSON for {}: {error}",
            display_name(path)
        ))
    })?;
    let mut total_decoded = 0_usize;
    let mut images = Vec::new();
    let requested_frames = max_frames.min(MAX_FRAMES);
    for (index, raw) in response.images.iter().take(requested_frames).enumerate() {
        let content = decode_image(raw, index)?;
        total_decoded = total_decoded.saturating_add(decoded_len(&content.data));
        if total_decoded > MAX_TOTAL_DECODED_BYTES {
            return Err(MediaAttachError::new(format!(
                "read_video.expand returned more than {} MiB of decoded media",
                MAX_TOTAL_DECODED_BYTES / (1024 * 1024)
            )));
        }
        images.push(content);
    }
    if response.images.len() > MAX_FRAMES {
        return Err(MediaAttachError::new(format!(
            "read_video.expand returned {} frames; the hard limit is {MAX_FRAMES}",
            response.images.len()
        )));
    }
    if response.audios.len() > 1 {
        return Err(MediaAttachError::new(format!(
            "read_video.expand returned {} audio tracks; at most one is allowed",
            response.audios.len()
        )));
    }
    let mut audios = Vec::new();
    for raw in &response.audios {
        let content = decode_audio(raw)?;
        total_decoded = total_decoded.saturating_add(decoded_len(&content.data));
        if total_decoded > MAX_TOTAL_DECODED_BYTES {
            return Err(MediaAttachError::new(format!(
                "read_video.expand returned more than {} MiB of decoded media",
                MAX_TOTAL_DECODED_BYTES / (1024 * 1024)
            )));
        }
        audios.push(content);
    }
    let mut text = response.text;
    if text.trim().is_empty() && (!images.is_empty() || !audios.is_empty()) {
        text = format!("[video attached: {}]", display_name(path));
    }
    for reason in &response.omitted {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(reason);
    }
    Ok(AttachedMedia {
        text: truncate_text(text, MAX_TEXT_BYTES),
        images,
        audios,
    })
}

fn decode_image(raw: &RawImage, index: usize) -> Result<ImageContent, MediaAttachError> {
    if raw.mime_type != "image/jpeg" && raw.mime_type != "image/png" {
        return Err(MediaAttachError::new(format!(
            "read_video.expand returned image {index} with unsupported mime type {}",
            raw.mime_type
        )));
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(&raw.data)
        .map_err(|error| {
            MediaAttachError::new(format!(
                "read_video.expand returned invalid base64 in image {index}: {error}"
            ))
        })?;
    if decoded.len() > MAX_IMAGE_BYTES {
        return Err(MediaAttachError::new(format!(
            "read_video.expand returned image {index} of {} bytes; the limit is {} MiB",
            decoded.len(),
            MAX_IMAGE_BYTES / (1024 * 1024)
        )));
    }
    Ok(ImageContent {
        data: raw.data.clone(),
        mime_type: raw.mime_type.clone(),
        rest: session_media_rest(),
    })
}

/// A host-expanded video frame is session media, so the session store moves
/// its bytes out of the JSONL just like a `read_video` frame.
fn session_media_rest() -> serde_json::Map<String, serde_json::Value> {
    let mut rest = serde_json::Map::new();
    rest.insert(
        crate::session::media::SESSION_MEDIA.to_string(),
        serde_json::Value::Bool(true),
    );
    rest
}

fn decode_audio(raw: &RawAudio) -> Result<AudioContent, MediaAttachError> {
    if raw.mime_type != "audio/wav" {
        return Err(MediaAttachError::new(format!(
            "read_video.expand returned audio with unsupported mime type {} (expected audio/wav)",
            raw.mime_type
        )));
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(&raw.data)
        .map_err(|error| {
            MediaAttachError::new(format!(
                "read_video.expand returned invalid base64 in its audio track: {error}"
            ))
        })?;
    if decoded.len() > MAX_AUDIO_BYTES {
        return Err(MediaAttachError::new(format!(
            "read_video.expand returned {} MiB of audio; the limit is {} MiB",
            decoded.len() / (1024 * 1024),
            MAX_AUDIO_BYTES / (1024 * 1024)
        )));
    }
    Ok(AudioContent {
        data: raw.data.clone(),
        mime_type: raw.mime_type.clone(),
        rest: serde_json::Map::new(),
    })
}

fn decoded_len(base64_data: &str) -> usize {
    base64::engine::general_purpose::STANDARD
        .decode(base64_data)
        .map_or(usize::MAX, |decoded| decoded.len())
}

fn truncate_text(mut text: String, limit: usize) -> String {
    if text.len() <= limit {
        return text;
    }
    let mut boundary = limit;
    while boundary > 0 && !text.is_char_boundary(boundary) {
        boundary -= 1;
    }
    text.truncate(boundary);
    text.push_str("\n[media text truncated]");
    text
}

async fn read_capped<R>(mut reader: R, cap: usize) -> std::io::Result<Vec<u8>>
where
    R: AsyncRead + Unpin,
{
    let mut collected = Vec::new();
    let mut chunk = [0_u8; 8192];
    loop {
        let read = reader.read(&mut chunk).await?;
        if read == 0 {
            return Ok(collected);
        }
        if collected.len() + read > cap {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("expander output exceeded {cap} bytes"),
            ));
        }
        collected.extend_from_slice(&chunk[..read]);
    }
}

async fn read_tail<R>(mut reader: R, cap: usize) -> std::io::Result<Vec<u8>>
where
    R: AsyncRead + Unpin,
{
    let mut collected = Vec::new();
    let mut chunk = [0_u8; 8192];
    loop {
        let read = reader.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        collected.extend_from_slice(&chunk[..read]);
        if collected.len() > cap {
            let excess = collected.len() - cap;
            collected.drain(..excess);
        }
    }
    Ok(collected)
}

fn read_prefix(path: &Path, limit: usize) -> Result<Vec<u8>, MediaAttachError> {
    use std::io::Read as _;
    let file = std::fs::File::open(path).map_err(|error| {
        MediaAttachError::new(format!(
            "media attachment {} could not be opened: {error}",
            display_name(path)
        ))
    })?;
    let mut prefix = Vec::new();
    file.take(limit as u64)
        .read_to_end(&mut prefix)
        .map_err(|error| {
            MediaAttachError::new(format!(
                "media attachment {} could not be read: {error}",
                display_name(path)
            ))
        })?;
    Ok(prefix)
}

fn read_bounded(path: &Path, limit: usize) -> Result<Vec<u8>, MediaAttachError> {
    let metadata = std::fs::metadata(path).map_err(|error| {
        MediaAttachError::new(format!(
            "media attachment {} could not be inspected: {error}",
            display_name(path)
        ))
    })?;
    if !metadata.is_file() {
        return Err(MediaAttachError::new(format!(
            "media attachment {} is not a regular file",
            display_name(path)
        )));
    }
    if metadata.len() > limit as u64 {
        return Err(MediaAttachError::new(format!(
            "media attachment {} is {} MiB; the audio limit is {} MiB",
            display_name(path),
            metadata.len() / (1024 * 1024),
            limit / (1024 * 1024)
        )));
    }
    std::fs::read(path).map_err(|error| {
        MediaAttachError::new(format!(
            "media attachment {} could not be read: {error}",
            display_name(path)
        ))
    })
}

fn expand_audio(
    req: &MediaAttachRequest,
    format: AudioFormat,
) -> Result<AttachedMedia, MediaAttachError> {
    let name = display_name(&req.path);
    if !req.audio {
        return Ok(AttachedMedia {
            text: format!("[audio omitted: {name}: audio attachment was not requested]"),
            images: Vec::new(),
            audios: Vec::new(),
        });
    }
    if !req.accepts_audio {
        return Ok(AttachedMedia {
            text: format!("[audio omitted: {name}: the current model does not accept audio input]"),
            images: Vec::new(),
            audios: Vec::new(),
        });
    }
    let bytes = read_bounded(&req.path, MAX_AUDIO_BYTES)?;
    let data = base64::engine::general_purpose::STANDARD.encode(bytes);
    Ok(AttachedMedia {
        text: format!("[audio attached: {name}]"),
        images: Vec::new(),
        audios: vec![AudioContent {
            data,
            mime_type: format.mime().to_string(),
            rest: serde_json::Map::new(),
        }],
    })
}

fn display_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaKind {
    Audio(AudioFormat),
    Video,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioFormat {
    Wav,
    Mp3,
    M4a,
    Ogg,
    Webm,
    Flac,
}

impl AudioFormat {
    fn mime(self) -> &'static str {
        match self {
            AudioFormat::Wav => "audio/wav",
            AudioFormat::Mp3 => "audio/mpeg",
            AudioFormat::M4a => "audio/mp4",
            AudioFormat::Ogg => "audio/ogg",
            AudioFormat::Webm => "audio/webm",
            AudioFormat::Flac => "audio/flac",
        }
    }
}

fn sniff_media(prefix: &[u8]) -> MediaKind {
    if prefix.len() >= 12 && &prefix[0..4] == b"RIFF" {
        match &prefix[8..12] {
            b"WAVE" => return MediaKind::Audio(AudioFormat::Wav),
            b"AVI " => return MediaKind::Video,
            _ => {}
        }
    }
    if prefix.starts_with(b"fLaC") {
        return MediaKind::Audio(AudioFormat::Flac);
    }
    if prefix.starts_with(b"OggS") {
        return if contains(prefix, b"theora") || contains(prefix, b"V_THEORA") {
            MediaKind::Video
        } else {
            MediaKind::Audio(AudioFormat::Ogg)
        };
    }
    if prefix.starts_with(b"ID3") || is_mp3_frame(prefix) {
        return MediaKind::Audio(AudioFormat::Mp3);
    }
    if prefix.len() >= 12 && &prefix[4..8] == b"ftyp" {
        let brand = &prefix[8..12];
        if brand == b"M4A " || brand == b"M4B " {
            return MediaKind::Audio(AudioFormat::M4a);
        }
        let video_markers: [&[u8]; 6] = [b"avc1", b"hvc1", b"hev1", b"vp09", b"av01", b"mp4v"];
        let has_video = video_markers.iter().any(|marker| contains(prefix, marker));
        if !has_video && contains(prefix, b"mp4a") {
            return MediaKind::Audio(AudioFormat::M4a);
        }
        return MediaKind::Video;
    }
    if prefix.len() >= 4 && prefix[0..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        let video_markers: [&[u8]; 5] = [
            b"V_VP8",
            b"V_VP9",
            b"V_AV1",
            b"V_MPEG4/ISO/AVC",
            b"V_MPEGH/ISO/HEVC",
        ];
        let has_video = video_markers.iter().any(|marker| contains(prefix, marker));
        if !has_video && (contains(prefix, b"A_OPUS") || contains(prefix, b"A_VORBIS")) {
            return MediaKind::Audio(AudioFormat::Webm);
        }
        return MediaKind::Video;
    }
    if prefix.starts_with(b"FLV") || prefix.starts_with(&[0x00, 0x00, 0x01, 0xBA]) {
        return MediaKind::Video;
    }
    if prefix.len() >= 188 * 2 && prefix[0] == 0x47 && prefix[188] == 0x47 {
        return MediaKind::Video;
    }
    MediaKind::Unknown
}

fn is_mp3_frame(prefix: &[u8]) -> bool {
    matches!(
        prefix,
        [0xFF, high, ..] if high & 0xE0 == 0xE0 && *high != 0xFE && *high != 0xFF
    )
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tempfile::TempDir;

    fn base_request(path: PathBuf) -> MediaAttachRequest {
        MediaAttachRequest {
            path,
            ..MediaAttachRequest::default()
        }
    }

    #[cfg(unix)]
    fn fake_python(dir: &TempDir, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let path = dir
            .path()
            .join(format!("fake-python-{}", uuid::Uuid::new_v4()));
        std::fs::write(&path, format!("#!/bin/sh\ncat >/dev/null\n{body}\n")).expect("script");
        let mut permissions = std::fs::metadata(&path).expect("metadata").permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&path, permissions).expect("chmod");
        path
    }

    fn text_png_request(dir: &TempDir) -> MediaAttachRequest {
        let path = dir.path().join("clip.mp4");
        std::fs::write(
            &path,
            b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00isomiso2avc1mp41",
        )
        .expect("video");
        base_request(path)
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn success_maps_text_images_audio_and_omitted_reasons() {
        let dir = tempfile::tempdir().expect("temp dir");
        let python = fake_python(
            &dir,
            r#"printf '%s' '{"text":"two frames","images":[{"mimeType":"image/png","data":"QUJD","label":"0.0s"}],"audios":[{"mimeType":"audio/wav","data":"UklGRg=="}],"omitted":["[audio omitted: no audio track]"]}'"#,
        );
        let request = text_png_request(&dir);
        let attached = expand_video_with_python(&python, &request, Duration::from_secs(5))
            .await
            .expect("expand");
        assert_eq!(attached.text, "two frames\n[audio omitted: no audio track]");
        assert_eq!(
            attached.images,
            vec![ImageContent {
                data: "QUJD".to_string(),
                mime_type: "image/png".to_string(),
                rest: session_media_rest(),
            }]
        );
        assert_eq!(
            attached.audios,
            vec![AudioContent {
                data: "UklGRg==".to_string(),
                mime_type: "audio/wav".to_string(),
                rest: serde_json::Map::new(),
            }]
        );
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn malformed_json_is_a_named_error() {
        let dir = tempfile::tempdir().expect("temp dir");
        let python = fake_python(&dir, "printf 'not json'");
        let error =
            expand_video_with_python(&python, &text_png_request(&dir), Duration::from_secs(5))
                .await
                .expect_err("malformed response");
        assert!(
            error.to_string().contains("malformed JSON"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn an_oversized_frame_is_refused() {
        let dir = tempfile::tempdir().expect("temp dir");
        let python = fake_python(
            &dir,
            "printf '{\"text\":\"\",\"images\":[{\"mimeType\":\"image/png\",\"data\":\"'\n\
             dd if=/dev/zero bs=1024 count=1025 2>/dev/null | base64 | tr -d '\\n'\n\
             printf '\"}]}'",
        );
        let error =
            expand_video_with_python(&python, &text_png_request(&dir), Duration::from_secs(5))
                .await
                .expect_err("oversized image");
        assert!(
            error.to_string().contains("limit is 1 MiB"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn a_nonzero_exit_carries_the_stderr_tail() {
        let dir = tempfile::tempdir().expect("temp dir");
        let python = fake_python(&dir, "echo 'ModuleNotFoundError: read_video' >&2\nexit 3");
        let error =
            expand_video_with_python(&python, &text_png_request(&dir), Duration::from_secs(5))
                .await
                .expect_err("nonzero exit");
        let message = error.to_string();
        assert!(message.contains("read_video.expand failed"), "{message}");
        assert!(message.contains("ModuleNotFoundError"), "{message}");
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn a_missing_interpreter_is_an_error_not_an_empty_bundle() {
        let dir = tempfile::tempdir().expect("temp dir");
        let missing = dir.path().join("no-such-python");
        let error =
            expand_video_with_python(&missing, &text_png_request(&dir), Duration::from_secs(5))
                .await
                .expect_err("missing interpreter");
        assert!(
            error
                .to_string()
                .contains("needs the Python kernel runtime"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn a_slow_expander_times_out_and_is_killed() {
        let dir = tempfile::tempdir().expect("temp dir");
        let python = fake_python(&dir, "sleep 5");
        let started = std::time::Instant::now();
        let error =
            expand_video_with_python(&python, &text_png_request(&dir), Duration::from_millis(100))
                .await
                .expect_err("timeout");
        assert!(
            error.to_string().contains("timed out"),
            "unexpected error: {error}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "the kill must not wait out the child"
        );
    }

    fn write_wav(dir: &TempDir) -> PathBuf {
        let path = dir.path().join("clip.wav");
        let mut bytes = b"RIFF\x24\x00\x00\x00WAVEfmt ".to_vec();
        bytes.extend_from_slice(&[0_u8; 32]);
        std::fs::write(&path, bytes).expect("wav");
        path
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn an_audio_path_attaches_one_wav_block() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = write_wav(&dir);
        let attached = expand_media_path(&base_request(path)).await.expect("audio");
        assert_eq!(attached.text, "[audio attached: clip.wav]");
        assert!(attached.images.is_empty());
        assert_eq!(attached.audios.len(), 1);
        assert_eq!(attached.audios[0].mime_type, "audio/wav");
        assert!(!attached.audios[0].data.is_empty());
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn an_audio_path_without_model_support_reports_the_omission() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = write_wav(&dir);
        let mut request = base_request(path);
        request.accepts_audio = false;
        let attached = expand_media_path(&request).await.expect("audio");
        assert!(attached.audios.is_empty());
        assert!(
            attached.text.contains("audio omitted: clip.wav"),
            "unexpected text: {}",
            attached.text
        );
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn an_unknown_file_is_refused() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("clip.gif");
        std::fs::write(&path, b"GIF89a\x01\x00\x01\x00").expect("gif");
        let error = expand_media_path(&base_request(path))
            .await
            .expect_err("unsupported");
        assert!(
            error.to_string().contains("unsupported media file"),
            "unexpected error: {error}"
        );
    }

    #[test]
    #[pa_test_scratch::pa_test]
    fn only_a_video_container_pays_for_the_kernel() {
        let dir = tempfile::tempdir().expect("temp dir");
        let video = dir.path().join("clip.mp4");
        std::fs::write(
            &video,
            b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00isomiso2avc1mp41\x00\x00\x00\x08free",
        )
        .expect("video");
        assert!(requires_kernel(&video));
        let audio = dir.path().join("clip.wav");
        std::fs::write(
            &audio,
            b"RIFF\x24\x00\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00\x44\xac\x00\x00\x88X\x01\x00\x02\x00\x10\x00data\x00\x00\x00\x00",
        )
        .expect("audio");
        assert!(!requires_kernel(&audio));
        assert!(!requires_kernel(&dir.path().join("missing.mp4")));
        assert!(is_media_container(b"RIFF\x10\x00\x00\x00AVI LIST"));
        assert!(is_media_container(b"FLV\x01\x05\x00\x00\x00\x09"));
        let mut transport_stream = vec![0_u8; 376];
        transport_stream[0] = 0x47;
        transport_stream[188] = 0x47;
        assert!(is_media_container(&transport_stream));
        assert!(!is_media_container(b"plain text"));
        assert!(!is_media_container(&[0xff, 0xfe, b'x']));
    }

    #[tokio::test]
    #[pa_test_scratch::pa_test]
    async fn a_video_path_on_an_image_less_model_is_refused() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("clip.mp4");
        std::fs::write(
            &path,
            b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00isomiso2avc1mp41",
        )
        .expect("video");
        let mut request = base_request(path);
        request.accepts_images = false;
        let error = expand_media_path(&request).await.expect_err("refusal");
        assert!(
            error
                .to_string()
                .contains("needs a model that accepts image input"),
            "unexpected error: {error}"
        );
    }

    #[test]
    #[pa_test_scratch::pa_test]
    fn interpreter_resolution_prefers_the_nonempty_override() {
        let venv = Path::new("/definitely/not/a/venv/python");
        assert_eq!(
            select_media_python(Some("/override/python"), venv).expect("override"),
            PathBuf::from("/override/python")
        );
        let error = select_media_python(Some(""), venv).expect_err("empty override falls through");
        assert!(error.to_string().contains("open a Python session once"));
    }

    #[test]
    #[pa_test_scratch::pa_test]
    fn text_is_truncated_on_a_character_boundary() {
        let text = "é".repeat(MAX_TEXT_BYTES);
        let truncated = truncate_text(text, MAX_TEXT_BYTES);
        assert!(truncated.len() <= MAX_TEXT_BYTES + "\n[media text truncated]".len());
        assert!(truncated.ends_with("[media text truncated]"));
        assert!(truncated.is_char_boundary(truncated.len()));
    }
}
