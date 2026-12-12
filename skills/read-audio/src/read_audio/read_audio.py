"""Load a bounded local audio range into the model's context."""

from __future__ import annotations

import base64
from pathlib import Path

from .audio import MAX_RANGE_SECONDS, decode_audio_range, probe_audio

# Keep in sync with ATTACHMENT_DISPLAY_MIME in crates/pa-core/src/kernel/shared.rs.
_ATTACHMENT_DISPLAY_MIME = "application/vnd.prime-agent.attachment+json"

# The kernel rejects attachment payloads above 10 million base64 characters.
# 120 seconds of mono 24 kHz s16 audio is 7.68 million characters, so this
# ceiling leaves room for the WAV header under that hard limit.
_MAX_ATTACHMENT_DATA_CHARS = 8_000_000


async def run(path: str, start: float | None = None, end: float | None = None) -> str:
    """Load a bounded range of a local audio file into the model's context.

    The audio is decoded locally with PyAV, resampled to mono 24 kHz signed
    16-bit PCM, and emitted as one labeled WAV attachment. Internal timeline
    gaps are preserved as silence so the attachment stays aligned with the
    source.

    Args:
        path: Path to a local audio file. Relative, absolute, or `~`-prefixed.
            The container is detected from its bytes, not its extension.
        start: First second to include. Defaults to the start of the file.
        end: Second to stop at. Defaults to the end of the file. The selected
            range is capped at 120 seconds.

    Returns:
        A summary with the source duration, selected range, emitted duration
        and size, and whether the audio was trimmed.

    Raises:
        FileNotFoundError: If the path does not exist or is not a regular file.
        ValueError: If the file is not decodable audio, has no audio stream,
            exceeds the source size limit, or the range is invalid.
        RuntimeError: If the model cannot accept audio, or its transport
            cannot carry audio in a tool result.
    """
    from rlm import emit, host_request

    model = await host_request("model.info")
    model_id = model.get("id") or "The current model"
    if "audio" not in model.get("input", []):
        raise RuntimeError(
            f"{model_id} does not accept audio input. Switch to a model with audio "
            "input to load audio into context."
        )
    if "audio" not in model.get("toolOutputMedia", []):
        api = model.get("api") or "the current transport"
        raise RuntimeError(
            f"{model_id} accepts audio input, but its transport ({api}) cannot carry "
            "audio in a tool result. Switch to a transport that can, such as "
            "openai-codex (openai-codex-responses)."
        )

    filepath = Path(path).expanduser()
    info = probe_audio(str(filepath))
    if not info.has_audio:
        raise ValueError(
            f"{filepath} has no audio stream. Pass a file that contains an audio track."
        )

    wav_bytes, actual_start, actual_end = decode_audio_range(str(filepath), start, end)
    data = base64.b64encode(wav_bytes).decode("ascii")
    if len(data) > _MAX_ATTACHMENT_DATA_CHARS:
        raise ValueError(
            f"The decoded {actual_start:.2f}-{actual_end:.2f}s range is {len(data)} "
            f"base64 characters, over the {_MAX_ATTACHMENT_DATA_CHARS} character "
            "attachment limit. Choose a shorter range with start and end."
        )

    label = f"[audio {actual_start:.1f}-{actual_end:.1f}s]"
    emit(
        {
            _ATTACHMENT_DISPLAY_MIME: {
                "mime_type": "audio/wav",
                "data": data,
                "path": str(filepath),
                "label": label,
                "session_media": True,
            },
            "text/plain": f"Loaded audio into context: {filepath} {label}",
        }
    )

    requested_start = 0.0 if start is None else float(start)
    requested_end = info.duration_seconds if end is None else float(end)
    clamped_end = min(requested_end, info.duration_seconds)
    notes = []
    if requested_end > info.duration_seconds:
        notes.append(
            f"end was clamped to the source duration ({info.duration_seconds:.2f}s)"
        )
    if clamped_end - actual_end > 0.0005:
        notes.append(
            f"audio was trimmed to the {MAX_RANGE_SECONDS:.0f}s limit "
            f"(requested {clamped_end - requested_start:.2f}s)"
        )

    lines = [
        f"Loaded audio into context: {filepath}",
        f"source duration: {info.duration_seconds:.2f}s",
        (
            f"selected range: {actual_start:.2f}-{actual_end:.2f}s "
            f"({actual_end - actual_start:.2f}s)"
        ),
        (
            f"emitted WAV: {len(wav_bytes)} bytes ({len(data)} base64 chars; "
            "24 kHz mono s16)"
        ),
        f"label: {label}",
    ]
    if notes:
        lines.append("Notes: " + "; ".join(notes) + ".")
    else:
        lines.append("Audio was not trimmed.")
    return "\n".join(lines)
