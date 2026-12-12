"""Tests for read_audio: local decoding, bounded ranges, and context emission."""

from __future__ import annotations

import asyncio
import base64
import io
import math
import struct
import sys
import types
import wave
from pathlib import Path

import av
import pytest

_SKILLS_ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(_SKILLS_ROOT / "read-audio" / "src"))

from read_audio import AudioInfo, decode_audio_range, probe_audio, run  # noqa: E402

_DISPLAY_MIME = "application/vnd.prime-agent.attachment+json"

_PNG_1PX = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="
)


def _install_fake_rlm(
    monkeypatch,
    *,
    input_modalities=("text", "audio"),
    tool_output_media=("text", "audio"),
    api="openai-codex-responses",
    model_id="fake-audio",
):
    emitted = []
    module = types.ModuleType("rlm")

    async def host_request(request):
        assert request == "model.info"
        return {
            "id": model_id,
            "provider": "faux",
            "api": api,
            "input": list(input_modalities),
            "toolOutputMedia": list(tool_output_media),
        }

    module.host_request = host_request
    module.emit = emitted.append
    monkeypatch.setitem(sys.modules, "rlm", module)
    return emitted


def _write_wav(path: Path, *, seconds: float, rate: int = 8_000, channels: int = 1, impulse_at=None):
    sample_count = int(seconds * rate)
    data = bytearray(sample_count * channels * 2)
    if impulse_at is not None:
        index = int(impulse_at * rate)
        data[2 * index : 2 * index + 2] = struct.pack("<h", 20_000)
    with wave.open(str(path), "wb") as wav:
        wav.setparams((channels, 2, rate, sample_count, "NONE", "NONE"))
        wav.writeframes(bytes(data))


def _write_mp3(path: Path, *, seconds: float = 1.0, rate: int = 8_000):
    sample_count = int(seconds * rate)
    try:
        with av.open(str(path), mode="w", format="mp3") as container:
            stream = container.add_stream("libmp3lame", rate=rate)
            stream.codec_context.layout = "mono"
            for base in range(0, sample_count, 1024):
                count = min(1024, sample_count - base)
                samples = b"".join(
                    struct.pack(
                        "<h",
                        int(12_000 * math.sin(2 * math.pi * 440 * (base + index) / rate)),
                    )
                    for index in range(count)
                )
                frame = av.AudioFrame(format="s16", layout="mono", samples=count)
                frame.sample_rate = rate
                frame.planes[0].update(samples)
                for packet in stream.encode(frame):
                    container.mux(packet)
            for packet in stream.encode(None):
                container.mux(packet)
    except av.FFmpegError as error:
        pytest.skip(f"this PyAV build cannot encode MP3 fixtures: {error}")


def _write_video_only(path: Path):
    try:
        with av.open(str(path), mode="w", format="mp4") as container:
            stream = container.add_stream("mpeg4", rate=1)
            stream.codec_context.width = 16
            stream.codec_context.height = 16
            stream.codec_context.pix_fmt = "yuv420p"
            frame = av.VideoFrame(16, 16, "yuv420p")
            for packet in stream.encode(frame):
                container.mux(packet)
            for packet in stream.encode(None):
                container.mux(packet)
    except av.FFmpegError as error:
        pytest.skip(f"this PyAV build cannot encode an MP4 fixture: {error}")


def _decode_wav(data: bytes):
    with wave.open(io.BytesIO(data)) as wav:
        return wav.getparams(), wav.readframes(wav.getnframes())


def test_probe_reads_the_public_codec_context_on_a_synthetic_wav(tmp_path):
    path = tmp_path / "probe.wav"
    _write_wav(path, seconds=0.5, rate=8_000)

    info = probe_audio(str(path))

    assert info == AudioInfo(
        duration_seconds=0.5,
        sample_rate=8_000,
        channels=1,
        codec_name="pcm_s16le",
        has_audio=True,
    )


def test_probe_and_decode_wav_roundtrip(tmp_path):
    path = tmp_path / "tone.wav"
    _write_wav(path, seconds=2.0)

    info = probe_audio(str(path))
    assert info.has_audio
    assert info.duration_seconds == pytest.approx(2.0)
    assert info.sample_rate == 8_000
    assert info.channels == 1
    assert info.codec_name == "pcm_s16le"

    wav_bytes, start, end = decode_audio_range(str(path))
    assert (start, end) == (0.0, pytest.approx(2.0))
    params, frames = _decode_wav(wav_bytes)
    assert params.nchannels == 1
    assert params.sampwidth == 2
    assert params.framerate == 24_000
    assert len(frames) // 2 == 48_000


def test_range_trim_keeps_source_timestamps(tmp_path):
    path = tmp_path / "impulse.wav"
    _write_wav(path, seconds=3.0, impulse_at=1.0)

    wav_bytes, start, end = decode_audio_range(str(path), 0.5, 1.5)
    assert (start, end) == (0.5, 1.5)
    params, frames = _decode_wav(wav_bytes)
    samples = struct.unpack(f"<{params.nframes}h", frames)
    peak = max(range(len(samples)), key=lambda index: abs(samples[index]))
    assert abs(peak - 12_000) <= 2, "the 1.0s impulse must land at 0.5s inside the clip"


def test_decode_clamps_to_duration_and_max_seconds(tmp_path):
    path = tmp_path / "tone.wav"
    _write_wav(path, seconds=10.0)

    _wav, start, end = decode_audio_range(str(path), 0.5, 999.0)
    assert (start, end) == (0.5, 10.0)

    _wav, start, end = decode_audio_range(str(path), 1.0, 9.0, max_seconds=2.0)
    assert (start, end) == (1.0, 3.0)


def test_decode_defaults_to_first_120_seconds(tmp_path):
    path = tmp_path / "long.wav"
    _write_wav(path, seconds=125.0)

    wav_bytes, start, end = decode_audio_range(str(path))
    assert start == 0.0
    assert end == pytest.approx(120.0)
    params, frames = _decode_wav(wav_bytes)
    assert params.nframes == 2_880_000
    assert len(frames) // 2 == 2_880_000


def test_run_emits_one_labeled_attachment(tmp_path, monkeypatch):
    emitted = _install_fake_rlm(monkeypatch)
    path = tmp_path / "meeting.wav"
    _write_wav(path, seconds=3.0)

    result = asyncio.run(run(str(path), 0.5, 1.5))

    assert len(emitted) == 1
    event = emitted[0]
    assert set(event) == {_DISPLAY_MIME, "text/plain"}
    payload = event[_DISPLAY_MIME]
    assert payload["mime_type"] == "audio/wav"
    assert payload["path"] == str(path)
    assert payload["label"] == "[audio 0.5-1.5s]"
    assert payload["session_media"] is True
    decoded = base64.b64decode(payload["data"])
    assert decoded[:4] == b"RIFF"
    params, _frames = _decode_wav(decoded)
    assert params.nframes == 24_000
    assert "source duration: 3.00s" in result
    assert "selected range: 0.50-1.50s (1.00s)" in result
    assert "Audio was not trimmed." in result


def test_run_reports_truncation_for_oversized_range(tmp_path, monkeypatch):
    emitted = _install_fake_rlm(monkeypatch)
    path = tmp_path / "long.wav"
    _write_wav(path, seconds=125.0)

    result = asyncio.run(run(str(path), 0.0, 200.0))

    payload = emitted[0][_DISPLAY_MIME]
    assert payload["label"] == "[audio 0.0-120.0s]"
    assert "audio was trimmed to the 120s limit" in result
    assert "end was clamped to the source duration (125.00s)" in result
    params, _frames = _decode_wav(base64.b64decode(payload["data"]))
    assert params.nframes == 2_880_000


def test_run_decodes_and_trims_compressed_audio(tmp_path, monkeypatch):
    emitted = _install_fake_rlm(monkeypatch)
    path = tmp_path / "compressed.mp3"
    _write_mp3(path, seconds=1.0)

    result = asyncio.run(run(str(path), 0.2, 0.5))

    assert "Loaded audio into context" in result
    payload = emitted[0][_DISPLAY_MIME]
    assert payload["mime_type"] == "audio/wav"
    assert payload["label"] == "[audio 0.2-0.5s]"
    params, _frames = _decode_wav(base64.b64decode(payload["data"]))
    assert params.framerate == 24_000
    assert params.nframes == 7_200


def test_extension_is_not_trusted(tmp_path, monkeypatch):
    emitted = _install_fake_rlm(monkeypatch)
    path = tmp_path / "recording.txt"
    _write_wav(path, seconds=1.0)

    result = asyncio.run(run(str(path)))

    assert "Loaded audio into context" in result
    payload = emitted[0][_DISPLAY_MIME]
    assert payload["label"] == "[audio 0.0-1.0s]"


def test_image_named_as_audio_is_rejected_helpfully(tmp_path, monkeypatch):
    emitted = _install_fake_rlm(monkeypatch)
    path = tmp_path / "picture.wav"
    path.write_bytes(_PNG_1PX)

    with pytest.raises(ValueError) as caught:
        asyncio.run(run(str(path)))

    message = str(caught.value)
    assert "PNG" in message
    assert "read_image" in message
    assert emitted == []


def test_undecodable_file_names_the_fix(tmp_path, monkeypatch):
    emitted = _install_fake_rlm(monkeypatch)
    path = tmp_path / "notes.wav"
    path.write_bytes(b"this is not an audio container")

    with pytest.raises(ValueError, match="Re-encode it to WAV"):
        asyncio.run(run(str(path)))
    assert emitted == []


def test_container_without_audio_is_rejected(tmp_path, monkeypatch):
    emitted = _install_fake_rlm(monkeypatch)
    path = tmp_path / "silent.mp4"
    _write_video_only(path)

    info = probe_audio(str(path))
    assert not info.has_audio
    assert info.codec_name == ""

    with pytest.raises(ValueError, match="has no audio stream"):
        asyncio.run(run(str(path)))
    assert emitted == []


def test_model_without_audio_input_is_rejected(tmp_path, monkeypatch):
    emitted = _install_fake_rlm(
        monkeypatch,
        input_modalities=("text",),
        tool_output_media=("text",),
        model_id="text-only",
    )
    path = tmp_path / "tone.wav"
    _write_wav(path, seconds=1.0)

    with pytest.raises(RuntimeError, match="text-only does not accept audio input"):
        asyncio.run(run(str(path)))
    assert emitted == []


def test_transport_without_tool_output_audio_is_rejected(tmp_path, monkeypatch):
    emitted = _install_fake_rlm(
        monkeypatch,
        input_modalities=("text", "audio"),
        tool_output_media=("text",),
        api="openai-responses",
        model_id="audio-model",
    )
    path = tmp_path / "tone.wav"
    _write_wav(path, seconds=1.0)

    with pytest.raises(RuntimeError) as caught:
        asyncio.run(run(str(path)))

    message = str(caught.value)
    assert "audio-model accepts audio input" in message
    assert "openai-responses" in message
    assert "openai-codex" in message
    assert emitted == []


@pytest.mark.parametrize(
    ("start", "end", "match"),
    [
        (-0.1, None, "start must be 0 or greater"),
        (1.0, 0.5, "must be greater than start"),
        (float("nan"), None, "start must be a finite number"),
        (0.0, float("inf"), "end must be a finite number"),
        (3.5, None, "at or past the end"),
    ],
)
def test_invalid_ranges_are_rejected(tmp_path, start, end, match):
    path = tmp_path / "tone.wav"
    _write_wav(path, seconds=3.0)

    with pytest.raises(ValueError, match=match):
        decode_audio_range(str(path), start, end)


def test_non_positive_max_seconds_is_rejected(tmp_path):
    path = tmp_path / "tone.wav"
    _write_wav(path, seconds=1.0)

    with pytest.raises(ValueError, match="max_seconds must be a positive finite number"):
        decode_audio_range(str(path), max_seconds=0.0)


def test_oversized_source_is_rejected_before_decoding(tmp_path):
    path = tmp_path / "huge.wav"
    with path.open("wb") as handle:
        handle.truncate(512 * 1024 * 1024 + 1)

    with pytest.raises(ValueError, match="reads files up to 512 MB"):
        probe_audio(str(path))


def test_missing_file_names_the_path(tmp_path):
    with pytest.raises(FileNotFoundError, match="not an existing regular file"):
        probe_audio(str(tmp_path / "missing.wav"))
