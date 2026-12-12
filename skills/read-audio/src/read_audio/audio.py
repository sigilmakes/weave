"""Probe and decode bounded audio ranges from local media files with PyAV.

Containers are probed from their bytes, never from the file extension, and
decoding uses PyAV directly rather than an ffmpeg subprocess.
"""

from __future__ import annotations

import io
import math
import wave
from collections.abc import Iterator
from contextlib import contextmanager
from dataclasses import dataclass
from fractions import Fraction
from pathlib import Path

import av
from av.stream import Disposition

# Audio is always delivered as mono 24 kHz signed 16-bit PCM. OpenAI's
# client-side media example uses the same rate and sample format.
_AUDIO_RATE = 24_000
_SAMPLE_WIDTH = 2
_MAX_SOURCE_BYTES = 512 * 1024 * 1024
MAX_RANGE_SECONDS = 120.0
_OPEN_OPTIONS = {"protocol_whitelist": "file"}

_NON_AUDIO_SIGNATURES = (
    (b"\x89PNG\r\n\x1a\n", "a PNG image; load it with read_image"),
    (b"\xff\xd8\xff", "a JPEG image; load it with read_image"),
    (b"GIF87a", "a GIF image; load it with read_image"),
    (b"GIF89a", "a GIF image; load it with read_image"),
    (b"%PDF", "a PDF document; extract or convert its audio first"),
)


@dataclass(frozen=True)
class AudioInfo:
    """What probing learned about a file's first audio stream."""

    duration_seconds: float
    sample_rate: int
    channels: int
    codec_name: str
    has_audio: bool


def _non_audio_kind(head: bytes) -> str | None:
    if head[:4] == b"RIFF" and head[8:12] == b"WEBP":
        return "a WebP image; load it with read_image"
    for prefix, kind in _NON_AUDIO_SIGNATURES:
        if head.startswith(prefix):
            return kind
    return None


def _validate_source(path: str) -> Path:
    filepath = Path(path).expanduser()
    if not filepath.is_file():
        raise FileNotFoundError(
            f"{path} is not an existing regular file. Pass the path to a local audio file."
        )
    size = filepath.stat().st_size
    if size == 0:
        raise ValueError(f"{filepath} is empty. Pass an audio file that contains samples.")
    if size > _MAX_SOURCE_BYTES:
        raise ValueError(
            f"{filepath} is {size // (1024 * 1024)} MB; read_audio reads files up to "
            f"{_MAX_SOURCE_BYTES // (1024 * 1024)} MB. Trim or re-encode the file first."
        )
    with filepath.open("rb") as handle:
        head = handle.read(16)
    kind = _non_audio_kind(head)
    if kind is not None:
        raise ValueError(f"{filepath} is {kind}, not audio. Pass an audio file instead.")
    return filepath


def _container_duration(container: av.container.InputContainer) -> float:
    if not container.duration:
        return 0.0
    return float(Fraction(container.duration, av.time_base))


def _stream_duration(stream: av.AudioStream) -> float:
    if not stream.duration or not stream.time_base:
        return 0.0
    return float(stream.duration * stream.time_base)


def _select_stream(container: av.container.InputContainer) -> av.AudioStream | None:
    streams = container.streams.audio
    if not streams:
        return None
    return next(
        (stream for stream in streams if stream.disposition & Disposition.default),
        streams[0],
    )


@contextmanager
def _open_audio(
    path: str,
) -> Iterator[tuple[av.container.InputContainer, av.AudioStream | None, Fraction, float]]:
    filepath = _validate_source(path)
    try:
        with av.open(str(filepath), options=_OPEN_OPTIONS) as container:
            stream = _select_stream(container)
            origin = Fraction(container.start_time or 0, av.time_base)
            duration = _stream_duration(stream) if stream is not None else 0.0
            if duration <= 0:
                duration = _container_duration(container)
            yield container, stream, origin, duration
    except av.FFmpegError as error:
        raise ValueError(
            f"{filepath} is not decodable audio. Re-encode it to WAV and try again."
        ) from error


def probe_audio(path: str) -> AudioInfo:
    """Inspect the first audio stream without decoding it.

    The container is sniffed from the file's bytes by PyAV, so a misleading
    extension never decides whether the file is audio.
    """
    with _open_audio(path) as (_container, stream, _origin, duration):
        if stream is None:
            return AudioInfo(
                duration_seconds=duration,
                sample_rate=0,
                channels=0,
                codec_name="",
                has_audio=False,
            )
        codec = stream.codec_context
        return AudioInfo(
            duration_seconds=duration,
            sample_rate=codec.rate or 0,
            channels=len(codec.layout.channels) if codec.layout else 0,
            codec_name=codec.name,
            has_audio=True,
        )


def _frame_seconds(frame: av.AudioFrame, origin: Fraction) -> float:
    if frame.pts is None or frame.time_base is None:
        raise ValueError(
            "The decoder could not identify audio timestamps. Re-mux the file to WAV and try again."
        )
    return float(frame.pts * frame.time_base - origin)


def _pad_to(recording: wave.Wave_write, written: int, target: int) -> int:
    if written >= target:
        return written
    recording.writeframesraw(bytes(target - written))
    return target


def _write_samples(
    recording: wave.Wave_write,
    frame: av.AudioFrame,
    frame_seconds: float,
    start: float,
    sample_count: int,
    written: int,
) -> int:
    # Track written WAV bytes ourselves: wave.tell() counts frames in some
    # Python versions, so it cannot anchor byte offsets across versions.
    offset = round((frame_seconds - start) * _AUDIO_RATE) * _SAMPLE_WIDTH
    low = max(written, offset)
    high = min(sample_count * _SAMPLE_WIDTH, offset + frame.samples * _SAMPLE_WIDTH)
    if high <= low:
        return written
    written = _pad_to(recording, written, low)
    plane = memoryview(frame.planes[0])
    data = plane[low - offset : high - offset]
    recording.writeframesraw(data)
    return written + len(data)


def _decode_into(
    container: av.container.InputContainer,
    stream: av.AudioStream,
    origin: Fraction,
    start: float,
    end: float,
    sample_count: int,
    recording: wave.Wave_write,
) -> None:
    # Seeking to zero can drop encoder priming packets, so start slightly
    # before the requested range unless the range begins at the file head.
    if start > 0.1:
        container.seek(math.floor((origin + start - 0.1) / stream.time_base), stream=stream)
    resampler = av.AudioResampler(format="s16", layout="mono", rate=_AUDIO_RATE)
    written = 0
    for frame in container.decode(stream):
        if _frame_seconds(frame, origin) >= end + 0.1:
            break
        for converted in resampler.resample(frame):
            written = _write_samples(
                recording,
                converted,
                _frame_seconds(converted, origin),
                start,
                sample_count,
                written,
            )
    for converted in resampler.resample(None):
        written = _write_samples(
            recording,
            converted,
            _frame_seconds(converted, origin),
            start,
            sample_count,
            written,
        )
    _pad_to(recording, written, sample_count * _SAMPLE_WIDTH)


def _resolve_range(
    path: str,
    start: float | None,
    end: float | None,
    duration: float,
    max_seconds: float,
) -> tuple[float, float]:
    requested_start = 0.0 if start is None else float(start)
    requested_end = duration if end is None else float(end)
    if not math.isfinite(requested_start):
        raise ValueError(f"start must be a finite number of seconds; got {start!r}.")
    if not math.isfinite(requested_end):
        raise ValueError(f"end must be a finite number of seconds; got {end!r}.")
    if requested_start < 0:
        raise ValueError(
            f"start must be 0 or greater; got {requested_start:.3f}s. "
            f"Choose a start inside 0.000-{duration:.3f}s."
        )
    if requested_start >= duration:
        raise ValueError(
            f"start {requested_start:.3f}s is at or past the end of {path} "
            f"({duration:.3f}s). Choose a start below {duration:.3f}s."
        )
    if requested_end <= requested_start:
        raise ValueError(
            f"end ({requested_end:.3f}s) must be greater than start "
            f"({requested_start:.3f}s). Choose a nonempty range."
        )
    return requested_start, min(requested_end, duration, requested_start + max_seconds)


def decode_audio_range(
    path: str,
    start: float | None = None,
    end: float | None = None,
    max_seconds: float = MAX_RANGE_SECONDS,
) -> tuple[bytes, float, float]:
    """Decode ``[start, end)`` to a mono 24 kHz s16 WAV.

    Returns the WAV bytes plus the actual selected start and end in seconds:
    ``end`` is clamped to the source duration and ``start + max_seconds``.
    Timeline gaps become silence, so timestamps stay aligned with the source.
    """
    if not math.isfinite(max_seconds) or max_seconds <= 0:
        raise ValueError(f"max_seconds must be a positive finite number; got {max_seconds!r}.")
    with _open_audio(path) as (container, stream, origin, duration):
        if stream is None:
            raise ValueError(
                f"{path} has no audio stream. Pass a file that contains an audio track."
            )
        if duration <= 0:
            raise ValueError(
                f"{path} does not declare an audio duration, so the range cannot be "
                "clamped. Re-mux it to WAV and try again."
            )
        range_start, range_end = _resolve_range(path, start, end, duration, max_seconds)
        sample_count = round((range_end - range_start) * _AUDIO_RATE)
        recording = io.BytesIO()
        with wave.open(recording, "wb") as wav:
            wav.setparams((1, _SAMPLE_WIDTH, _AUDIO_RATE, sample_count, "NONE", "NONE"))
            _decode_into(container, stream, origin, range_start, range_end, sample_count, wav)
        return recording.getvalue(), range_start, range_end
