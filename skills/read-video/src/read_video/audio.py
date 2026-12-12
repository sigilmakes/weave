"""Decode one audio range from a video container into a mono WAV clip.

Self-contained for now: `read_audio.audio` will take over this concern once the
audio skill lands, so keep this module's public function replaceable — it takes
the container opener as an argument instead of owning file handling.
"""

from __future__ import annotations

import io
import math
import wave
from collections.abc import Callable
from dataclasses import dataclass
from fractions import Fraction
from typing import Any

try:
    import av
except ImportError:  # pragma: no cover - the kernel installs the declared deps
    av = None

AUDIO_RATE = 24_000
MAX_AUDIO_BASE64_CHARS = 8_000_000
_WAV_HEADER_BYTES = 44
_BYTES_PER_SAMPLE = 2
_MIN_SAMPLES = 300


@dataclass(frozen=True)
class AudioRange:
    """One decoded WAV clip and the source interval it covers."""

    wav: bytes
    start: float
    end: float
    sample_rate: int
    truncated: bool


def _max_audio_seconds(
    sample_rate: int = AUDIO_RATE,
    max_base64_chars: int = MAX_AUDIO_BASE64_CHARS,
) -> float:
    """Longest mono s16 clip whose base64 form stays inside the budget."""
    raw_bytes = max_base64_chars * 3 // 4
    samples = (raw_bytes - _WAV_HEADER_BYTES) // _BYTES_PER_SAMPLE
    return samples / sample_rate


def _frame_seconds(frame: Any) -> Fraction:
    if frame.pts is None or frame.time_base is None:
        raise ValueError("The decoder could not identify an audio timestamp.")
    return frame.pts * frame.time_base


def _decode_audio_range(
    *,
    open_container: Callable[[], Any],
    audio_position: int,
    origin: Fraction,
    start: float,
    end: float,
    sample_rate: int = AUDIO_RATE,
    max_base64_chars: int = MAX_AUDIO_BASE64_CHARS,
) -> AudioRange:
    """Decode `[start, end)` of one audio stream to mono s16 WAV.

    Preserves source-timeline gaps as silence and trims samples outside the
    range. When the range is longer than the base64 budget allows, the clip is
    truncated at the front of the range and flagged.
    """
    if av is None:
        raise RuntimeError(
            "read_video needs PyAV to decode audio; install av>=14 in the kernel environment."
        )
    if not math.isfinite(start) or not math.isfinite(end) or start >= end:
        raise ValueError("Audio range needs finite start and end with start < end.")

    limit = _max_audio_seconds(sample_rate, max_base64_chars)
    truncated = (end - start) > limit
    if truncated:
        end = start + limit
    samples = round((end - start) * sample_rate)
    if samples < _MIN_SAMPLES:
        raise ValueError(
            f"Select at least {_MIN_SAMPLES / sample_rate:.3f}s of audio per read."
        )

    pcm = bytearray()
    written = 0

    def pad_to(sample_index: int) -> None:
        nonlocal written
        if sample_index > written:
            pcm.extend(bytes(_BYTES_PER_SAMPLE * (sample_index - written)))
            written = sample_index

    def write_frame(frame: Any) -> None:
        nonlocal written
        offset = round((float(_frame_seconds(frame) - origin) - start) * sample_rate)
        lo = max(written, offset)
        hi = min(samples, offset + frame.samples)
        if hi <= lo:
            return
        pad_to(lo)
        plane = bytes(frame.planes[0])
        pcm.extend(
            plane[_BYTES_PER_SAMPLE * (lo - offset) : _BYTES_PER_SAMPLE * (hi - offset)]
        )
        written = hi

    with open_container() as container:
        stream = container.streams.audio[audio_position]
        if stream.time_base is None:
            raise ValueError("The decoder could not identify the audio time base.")
        # Seeking to zero can drop AAC priming packets and silence the first
        # samples, so only seek when the range starts away from the beginning.
        if start > 0.1:
            seek_seconds = origin + Fraction(str(start)) - Fraction(1, 10)
            container.seek(math.floor(seek_seconds / stream.time_base), stream=stream)
        resampler = av.AudioResampler(format="s16", layout="mono", rate=sample_rate)
        for frame in container.decode(stream):
            if float(_frame_seconds(frame) - origin) >= end + 0.1:
                break
            for converted in resampler.resample(frame):
                write_frame(converted)
        for converted in resampler.resample(None):
            write_frame(converted)

    pad_to(samples)
    del pcm[samples * _BYTES_PER_SAMPLE :]

    recording = io.BytesIO()
    with wave.open(recording, "wb") as wav:
        wav.setnchannels(1)
        wav.setsampwidth(_BYTES_PER_SAMPLE)
        wav.setframerate(sample_rate)
        wav.writeframes(bytes(pcm))

    return AudioRange(
        wav=recording.getvalue(),
        start=start,
        end=end,
        sample_rate=sample_rate,
        truncated=truncated,
    )
