"""Decode a bounded interval of a local video into model-facing media attachments."""

from __future__ import annotations

import asyncio
import base64
import io
import math
from collections.abc import Iterator
from dataclasses import dataclass, field
from fractions import Fraction
from itertools import chain
from pathlib import Path
from typing import Any

try:
    import av
    from av.stream import Disposition
except ImportError:  # pragma: no cover - the kernel installs the declared deps
    av = None
    Disposition = None

from .audio import AudioRange, _decode_audio_range

# Keep in sync with ATTACHMENT_DISPLAY_MIME in crates/pa-core/src/kernel/shared.rs.
_ATTACHMENT_DISPLAY_MIME = "application/vnd.prime-agent.attachment+json"
_FORMAT_WHITELIST = "mov,mp4,m4a,3gp,3g2,mj2,matroska,webm,avi,mpegts,ogg"
_CONTAINER_OPTIONS = {
    "protocol_whitelist": "file",
    "format_whitelist": _FORMAT_WHITELIST,
}

_MAX_SOURCE_BYTES = 2 * 1024**3
_MAX_FRAMES = 24
_MIN_FPS = 0.05
_MAX_FPS = 8.0
_MIN_DIMENSION = 128
_MAX_DIMENSION = 1280
_DEFAULT_DIMENSION = 768
_DEFAULT_MAX_FRAMES = 12
_MAX_SELECTED_SECONDS = 600.0
_DEFAULT_WINDOW_SECONDS = 30.0
_JPEG_QUALITY = 80
_MAX_JPEG_BYTES = 1024 * 1024


def _require_media() -> None:
    if av is None:
        raise RuntimeError(
            "read_video needs PyAV (av>=14) and Pillow (pillow>=10); "
            "install them in the kernel environment."
        )
    try:
        from PIL import Image  # noqa: F401
    except ImportError as error:
        raise RuntimeError(
            "read_video needs Pillow (pillow>=10) to encode video frames."
        ) from error


def _number(name: str, value: Any) -> float:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise TypeError(f"{name} must be a number, not {type(value).__name__}")
    number = float(value)
    if not math.isfinite(number):
        raise ValueError(f"{name} must be finite, not {value!r}")
    return number


def _integer(name: str, value: Any) -> int:
    if isinstance(value, bool) or not isinstance(value, int):
        raise TypeError(f"{name} must be an integer, not {type(value).__name__}")
    return value


def _flag(name: str, value: Any) -> bool:
    if not isinstance(value, bool):
        raise TypeError(f"{name} must be a bool, not {type(value).__name__}")
    return value


def _seconds(value: float) -> str:
    """Format a timestamp with at least one decimal and no trailing zeros."""
    text = f"{value:.3f}".rstrip("0")
    if text.endswith("."):
        text += "0"
    return text


@dataclass(frozen=True)
class VideoSource:
    """Facts about a readable video container."""

    path: Path
    duration: float
    width: int
    height: int
    source_width: int
    source_height: int
    rotation: int
    source_fps: float
    has_audio: bool
    video_position: int
    audio_position: int | None
    origin: Fraction


@dataclass(frozen=True)
class DecodedFrame:
    """One sampled frame as encoded JPEG bytes."""

    timestamp: float
    jpeg: bytes
    width: int
    height: int

    @property
    def label(self) -> str:
        return f"[frame at {_seconds(self.timestamp)}s]"


@dataclass
class DecodeResult:
    """A decoded clip plus the reasons anything was left out."""

    source: VideoSource
    start: float
    end: float
    fps: float
    frames: list[DecodedFrame] = field(default_factory=list)
    audio: AudioRange | None = None
    image_omission: str | None = None
    audio_omission: str | None = None
    notes: list[str] = field(default_factory=list)

    def render_text(self) -> str:
        source = self.source
        source_fps = (
            f"{source.source_fps:.2f} fps" if source.source_fps > 0 else "unknown"
        )
        lines = [
            f"video: {source.path}",
            f"duration: {source.duration:.2f}s",
            f"range: {_seconds(self.start)}-{_seconds(self.end)}s at {_seconds(self.fps)} fps",
            (
                f"resolution: {source.width}x{source.height} "
                f"(source {source.source_width}x{source.source_height}, "
                f"rotation {source.rotation}°, source {source_fps})"
            ),
        ]
        if self.frames:
            stamps = ", ".join(f"{_seconds(frame.timestamp)}s" for frame in self.frames)
            first = self.frames[0]
            lines.append(
                f"frames: {len(self.frames)} JPEG ({first.width}x{first.height}) at {stamps}"
            )
        if self.image_omission:
            lines.append(f"images: omitted ({self.image_omission})")
        if self.audio is not None:
            audio = self.audio
            lines.append(
                f"audio: included {_seconds(audio.start)}-{_seconds(audio.end)}s "
                f"mono {audio.sample_rate // 1000} kHz WAV"
            )
        elif self.audio_omission:
            lines.append(f"audio: omitted ({self.audio_omission})")
        for note in self.notes:
            lines.append(f"note: {note}")
        return "\n".join(lines)


@dataclass(frozen=True)
class _SelectedRange:
    start: float
    end: float
    truncated: bool
    notes: tuple[str, ...]


def _open_container(path: Path):
    return av.open(str(path), options=_CONTAINER_OPTIONS)


def _pick_stream(streams: list[Any]) -> Any:
    return next(
        (stream for stream in streams if stream.disposition & Disposition.default),
        streams[0],
    )


def _probe(path: str) -> VideoSource:
    _require_media()
    filepath = Path(path).expanduser()
    if not filepath.is_file():
        raise FileNotFoundError(f"{path} is not an existing regular file")
    size = filepath.stat().st_size
    if size > _MAX_SOURCE_BYTES:
        raise ValueError(
            f"{filepath} is {size} bytes; read_video reads source files up to 2 GiB."
        )

    try:
        with _open_container(filepath) as container:
            videos = [
                stream
                for stream in container.streams.video
                if not stream.disposition & Disposition.attached_pic
            ]
            if not videos:
                raise ValueError(
                    f"{filepath} has no video stream; read_video only reads video files."
                )
            video = _pick_stream(videos)
            audios = list(container.streams.audio)
            audio = _pick_stream(audios) if audios else None

            origin = Fraction(container.start_time or 0, av.time_base)
            duration = float(container.duration or 0) / av.time_base
            if duration <= 0 and video.duration and video.time_base:
                duration = float(video.duration * video.time_base)
            if not math.isfinite(duration) or duration <= 0:
                raise ValueError(f"{filepath} has no usable duration.")

            first = next(container.decode(video), None)
            if first is None:
                raise ValueError(f"{filepath} has no decodable video frames.")
            rotation = round(first.rotation or 0) % 360
            if rotation not in (0, 90, 180, 270):
                raise ValueError(
                    f"{filepath} uses a {rotation}° display rotation; "
                    "read_video supports 0, 90, 180, and 270."
                )

            aspect = video.sample_aspect_ratio
            scale = float(aspect) if aspect and float(aspect) > 0 else 1.0
            source_width = max(1, round(first.width * scale))
            source_height = first.height
            if rotation % 180:
                width, height = source_height, source_width
            else:
                width, height = source_width, source_height

            rate = video.average_rate or video.guessed_rate or video.base_rate
            source_fps = float(rate) if rate else 0.0
            return VideoSource(
                path=filepath,
                duration=duration,
                width=width,
                height=height,
                source_width=source_width,
                source_height=source_height,
                rotation=rotation,
                source_fps=source_fps,
                has_audio=audio is not None,
                video_position=list(container.streams.video).index(video),
                audio_position=audios.index(audio) if audio is not None else None,
                origin=origin,
            )
    except av.FFmpegError as error:
        raise ValueError(
            f"Cannot decode {filepath} as a supported video "
            "(MP4, MOV, MKV, WebM, AVI, MPEG-TS, or OGG)."
        ) from error


def _select_range(
    duration: float,
    start: float | None,
    end: float | None,
    fps: float,
    max_frames: int,
) -> _SelectedRange:
    notes: list[str] = []
    begin = 0.0 if start is None else _number("start", start)
    if begin < 0:
        raise ValueError(f"start must be at least 0, not {_seconds(begin)}s")
    if begin >= duration:
        raise ValueError(
            f"start {_seconds(begin)}s is at or past the video duration {duration:.2f}s"
        )

    if end is None:
        window = min(_DEFAULT_WINDOW_SECONDS, max_frames / fps)
        stop = min(duration, begin + window)
    else:
        stop = _number("end", end)
        if stop > duration:
            notes.append(
                f"range end {_seconds(stop)}s clamped to the {duration:.2f}s duration"
            )
            stop = duration
    if begin >= stop:
        raise ValueError(
            f"start {_seconds(begin)}s must be before end {_seconds(stop)}s"
        )
    selected = stop - begin
    if selected > _MAX_SELECTED_SECONDS:
        raise ValueError(
            f"selected range is {selected:.1f}s; read at most "
            f"{_MAX_SELECTED_SECONDS:.0f}s per call"
        )

    truncated = selected * fps > max_frames + 1e-9
    if truncated:
        notes.append(
            f"range is {selected:.2f}s at {_seconds(fps)} fps, wider than "
            f"{max_frames} frames; sampled the first {max_frames} frames "
            f"({_seconds(begin)}-{_seconds(begin + max_frames / fps)}s)"
        )
    return _SelectedRange(
        start=begin, end=stop, truncated=truncated, notes=tuple(notes)
    )


def _frame_seconds(frame: Any) -> Fraction:
    if frame.pts is None or frame.time_base is None:
        raise ValueError("The decoder could not identify a frame timestamp.")
    return frame.pts * frame.time_base


def _sample_frames(
    path: Path,
    video_position: int,
    origin: Fraction,
    start: float,
    end: float,
    fps: float,
    max_frames: int,
) -> Iterator[tuple[float, Any]]:
    """Yield (timestamp, frame) at `fps` inside `[start, end)`.

    Seeks to a keyframe for sparse reads and falls back to sequential decoding
    when a seek overshoots the target, like the OpenAI client-side reference.
    """
    rate = Fraction(str(fps))
    begin = Fraction(str(start))
    stop = Fraction(str(end))
    container = _open_container(path)
    try:
        stream = container.streams.video[video_position]
        time_base = stream.time_base
        decoder = container.decode(stream)
        can_seek = time_base is not None and time_base > 0
        last = -math.inf
        index = 0
        emitted = 0
        while emitted < max_frames:
            target = begin + index / rate
            if target >= stop:
                return
            if can_seek and target > 0 and float(target) - last > 2.0:
                offset = math.floor((origin + target) / time_base)
                container.seek(offset, stream=stream)
                decoder = container.decode(stream)
                first = next(decoder, None)
                if first is None or _frame_seconds(first) > origin + target:
                    # MPEG-TS and similar demuxers can seek past the target.
                    # Reopen and decode sequentially from the beginning.
                    container.close()
                    container = _open_container(path)
                    stream = container.streams.video[video_position]
                    time_base = stream.time_base
                    decoder = container.decode(stream)
                    can_seek = False
                else:
                    decoder = chain((first,), decoder)
            for picture in decoder:
                timestamp = _frame_seconds(picture) - origin
                stamp = float(timestamp)
                if stamp >= end:
                    return
                tolerance = time_base / 2 if time_base else 0
                if stamp < start or stamp <= last or timestamp + tolerance < target:
                    continue
                yield stamp, picture
                emitted += 1
                last = stamp
                # Jump over targets that fall in a gap without repeating frames.
                index = max(index + 1, math.floor((timestamp - begin) * rate) + 1)
                break
            else:
                return
    finally:
        container.close()


def _fit(image: Any, max_dimension: int) -> Any:
    from PIL import Image

    width, height = image.size
    if max(width, height) <= max_dimension:
        return image
    scale = max_dimension / max(width, height)
    return image.resize(
        (max(1, round(width * scale)), max(1, round(height * scale))),
        Image.Resampling.LANCZOS,
    )


def _encode_jpeg(image: Any) -> tuple[bytes, int]:
    for quality in (_JPEG_QUALITY, 72, 64, 56, 48):
        buffer = io.BytesIO()
        image.save(buffer, format="JPEG", quality=quality)
        data = buffer.getvalue()
        if len(data) <= _MAX_JPEG_BYTES:
            return data, quality
    raise ValueError(
        f"A {image.width}x{image.height} frame cannot be encoded under 1 MiB; "
        "lower max_dimension."
    )


def _encode_frame(
    frame: Any,
    *,
    timestamp: float,
    rotation: int,
    unrotated: tuple[int, int],
    max_dimension: int,
) -> tuple[DecodedFrame, int]:
    from PIL import Image

    image = frame.to_image()
    if image.size != unrotated:
        image = image.resize(unrotated, Image.Resampling.BILINEAR)
    if rotation:
        # PIL rotates counterclockwise, which matches the display matrix that
        # ffmpeg applies for a positive `rotation`.
        image = image.rotate(rotation, expand=True)
    image = _fit(image.convert("RGB"), max_dimension)
    jpeg, quality = _encode_jpeg(image)
    decoded = DecodedFrame(
        timestamp=timestamp,
        jpeg=jpeg,
        width=image.width,
        height=image.height,
    )
    return decoded, quality


def _decode_clip(
    path: str,
    *,
    start: float | None = None,
    end: float | None = None,
    fps: float = 1.0,
    max_frames: int = _DEFAULT_MAX_FRAMES,
    max_dimension: int = _DEFAULT_DIMENSION,
    want_images: bool = True,
    want_audio: bool = True,
    image_omission: str | None = None,
    audio_omission: str | None = None,
) -> DecodeResult:
    """Decode a bounded clip; capability decisions belong to the caller."""
    _require_media()
    fps_value = _number("fps", fps)
    frames_value = _integer("max_frames", max_frames)
    dimension_value = _integer("max_dimension", max_dimension)
    if not _MIN_FPS <= fps_value <= _MAX_FPS:
        raise ValueError(
            f"fps must be between {_MIN_FPS} and {_MAX_FPS}, not {_seconds(fps_value)}"
        )
    if not 1 <= frames_value <= _MAX_FRAMES:
        raise ValueError(f"max_frames must be between 1 and {_MAX_FRAMES}")
    if not _MIN_DIMENSION <= dimension_value <= _MAX_DIMENSION:
        raise ValueError(
            f"max_dimension must be between {_MIN_DIMENSION} and {_MAX_DIMENSION}"
        )

    source = _probe(path)
    selected = _select_range(source.duration, start, end, fps_value, frames_value)
    notes = list(selected.notes)

    frames: list[DecodedFrame] = []
    if want_images:
        unrotated = (source.source_width, source.source_height)
        samples = _sample_frames(
            source.path,
            source.video_position,
            source.origin,
            selected.start,
            selected.end,
            fps_value,
            frames_value,
        )
        low_quality = False
        try:
            for timestamp, picture in samples:
                decoded, quality = _encode_frame(
                    picture,
                    timestamp=timestamp,
                    rotation=source.rotation,
                    unrotated=unrotated,
                    max_dimension=dimension_value,
                )
                frames.append(decoded)
                low_quality = low_quality or quality < _JPEG_QUALITY
        except av.FFmpegError as error:
            raise ValueError(
                f"Cannot decode frames from {source.path}; the file may be truncated or corrupt."
            ) from error
        finally:
            samples.close()
        if not frames:
            raise ValueError(
                f"No decodable video frame falls inside "
                f"{_seconds(selected.start)}-{_seconds(selected.end)}s; "
                "try a wider range or a lower fps."
            )
        if low_quality:
            notes.append(
                "some frames were encoded below JPEG quality "
                f"{_JPEG_QUALITY} to stay under the 1 MiB per-frame cap"
            )
    else:
        image_omission = image_omission or "images were not requested"

    audio: AudioRange | None = None
    if want_audio:
        if source.audio_position is None:
            audio_omission = "the file has no audio stream"
        else:
            audio_end = (
                min(selected.end, selected.start + frames_value / fps_value)
                if selected.truncated
                else selected.end
            )
            try:
                audio = _decode_audio_range(
                    open_container=lambda: _open_container(source.path),
                    audio_position=source.audio_position,
                    origin=source.origin,
                    start=selected.start,
                    end=audio_end,
                )
            except av.FFmpegError as error:
                raise ValueError(
                    f"Cannot decode the audio track of {source.path}; "
                    "retry with audio=False to read only frames."
                ) from error
            if audio.truncated:
                notes.append(
                    f"audio truncated to {_seconds(audio.start)}-"
                    f"{_seconds(audio.end)}s to stay under 8 MB base64"
                )
    elif audio_omission is None:
        audio_omission = "audio was not requested"

    return DecodeResult(
        source=source,
        start=selected.start,
        end=selected.end,
        fps=fps_value,
        frames=frames,
        audio=audio,
        image_omission=image_omission,
        audio_omission=audio_omission,
        notes=notes,
    )


def _audio_capability_reason(
    model_id: str,
    has_audio_input: bool,
    has_audio_tool_output: bool,
) -> str:
    if not has_audio_input and not has_audio_tool_output:
        return (
            f"{model_id} does not accept audio input, and its transport cannot "
            "carry audio in a tool result"
        )
    if not has_audio_input:
        return f"{model_id} does not accept audio input"
    return "this model's transport cannot carry audio in a tool result"


def _emit_attachments(result: DecodeResult, emit: Any) -> None:
    summary = result.render_text()
    path = str(result.source.path)
    payloads: list[dict[str, Any]] = []
    for frame in result.frames:
        payloads.append(
            {
                _ATTACHMENT_DISPLAY_MIME: {
                    "mime_type": "image/jpeg",
                    "data": base64.b64encode(frame.jpeg).decode("ascii"),
                    "path": path,
                    "label": frame.label,
                    "session_media": True,
                }
            }
        )
    if result.audio is not None:
        audio = result.audio
        payloads.append(
            {
                _ATTACHMENT_DISPLAY_MIME: {
                    "mime_type": "audio/wav",
                    "data": base64.b64encode(audio.wav).decode("ascii"),
                    "path": path,
                    "label": f"[audio {_seconds(audio.start)}-{_seconds(audio.end)}s]",
                    "session_media": True,
                    "audio_start_seconds": audio.start,
                    "audio_end_seconds": audio.end,
                }
            }
        )
    if not payloads:
        emit({"text/plain": summary})
        return
    for position, payload in enumerate(payloads):
        if position == len(payloads) - 1:
            payload["text/plain"] = summary
        emit(payload)


async def run(
    path: str,
    start: float | None = None,
    end: float | None = None,
    fps: float = 1.0,
    max_frames: int = _DEFAULT_MAX_FRAMES,
    max_dimension: int = _DEFAULT_DIMENSION,
    audio: bool = True,
) -> str:
    """Read one bounded interval of a local video into the model's context.

    Frames are attached as labeled JPEG images and the same interval is
    attached as one mono 24 kHz WAV clip, so the model sees and hears the clip
    instead of reading a transcript of it.

    Args:
        path: Local path to an MP4, MOV, MKV, WebM, AVI, MPEG-TS, or OGG video.
        start: First second to read (default 0).
        end: Last second to read (default: a bounded window from `start`).
        fps: Frames sampled per second, 0.05 to 8 (default 1).
        max_frames: Frame cap, 1 to 24 (default 12).
        max_dimension: Longest frame edge in pixels, 128 to 1280 (default 768).
        audio: Include the same interval as audio when the model can take it.

    Returns:
        A summary of the source, selected range, frames, audio, and omissions.
    """
    audio_requested = _flag("audio", audio)
    from rlm import emit, host_request

    info = await host_request("model.info")
    inputs = info.get("input") or []
    tool_output_media = info.get("toolOutputMedia") or []
    model_id = info.get("id") or "the current model"
    if "image" not in inputs:
        raise RuntimeError(
            f"{model_id} cannot accept images, and read_video attaches video frames as images. "
            "Switch to a vision-capable model, or decode the video with PyAV in the kernel instead."
        )

    want_audio = audio_requested
    audio_omission: str | None = None
    if audio_requested:
        has_audio_input = "audio" in inputs
        has_audio_tool_output = "audio" in tool_output_media
        if not (has_audio_input and has_audio_tool_output):
            want_audio = False
            audio_omission = _audio_capability_reason(
                model_id, has_audio_input, has_audio_tool_output
            )
    else:
        audio_omission = "audio=False was requested"

    result = await asyncio.to_thread(
        _decode_clip,
        path,
        start=start,
        end=end,
        fps=fps,
        max_frames=max_frames,
        max_dimension=max_dimension,
        want_images=True,
        want_audio=want_audio,
        audio_omission=audio_omission,
    )
    _emit_attachments(result, emit)
    return result.render_text()


def expand_for_prompt(
    path: str,
    *,
    start: float | None = None,
    end: float | None = None,
    fps: float = 1.0,
    max_frames: int = _DEFAULT_MAX_FRAMES,
    max_dimension: int = _DEFAULT_DIMENSION,
    audio: bool = True,
    accepts_audio: bool = True,
    accepts_images: bool = True,
) -> dict[str, Any]:
    """Decode a bounded clip for the host's prompt expansion.

    Same decoder as `run`, but capabilities come from the host instead of a
    live model lookup, and nothing is emitted to a kernel display stream.
    """
    audio_requested = _flag("audio", audio)
    accepts_audio_value = _flag("accepts_audio", accepts_audio)
    accepts_images_value = _flag("accepts_images", accepts_images)

    image_omission: str | None = None
    if not accepts_images_value:
        image_omission = "the host did not offer image input"

    want_audio = audio_requested and accepts_audio_value
    audio_omission: str | None = None
    if audio_requested and not accepts_audio_value:
        audio_omission = "the host did not offer audio input"
    elif not audio_requested:
        audio_omission = "audio=False was requested"

    result = _decode_clip(
        path,
        start=start,
        end=end,
        fps=fps,
        max_frames=max_frames,
        max_dimension=max_dimension,
        want_images=accepts_images_value,
        want_audio=want_audio,
        image_omission=image_omission,
        audio_omission=audio_omission,
    )

    images = [
        {
            "mimeType": "image/jpeg",
            "data": base64.b64encode(frame.jpeg).decode("ascii"),
            "label": frame.label,
        }
        for frame in result.frames
    ]
    audios = []
    if result.audio is not None:
        audio_range = result.audio
        audios.append(
            {
                "mimeType": "audio/wav",
                "data": base64.b64encode(audio_range.wav).decode("ascii"),
                "label": f"[audio {_seconds(audio_range.start)}-{_seconds(audio_range.end)}s]",
            }
        )
    omitted = []
    if result.image_omission:
        omitted.append(f"image: {result.image_omission}")
    if result.audio_omission:
        omitted.append(f"audio: {result.audio_omission}")
    return {
        "text": result.render_text(),
        "images": images,
        "audios": audios,
        "omitted": omitted,
    }
