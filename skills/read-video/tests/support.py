"""Synthetic local media fixtures and fake kernel helpers for read_video tests."""

from __future__ import annotations

import atexit
import contextlib
import math
import sys
import tempfile
import types
from array import array
from fractions import Fraction
from pathlib import Path

import av
from PIL import Image, ImageDraw


def _frame_image(
    size: tuple[int, int], index: int, *, marker: bool, noise: bool
) -> Image.Image:
    width, height = size
    if noise:
        image = Image.effect_noise(size, 64).convert("RGB")
        draw = ImageDraw.Draw(image)
        draw.rectangle([0, 0, 8, 8], fill=(255, 255, 255))
        return image
    image = Image.new("RGB", size, (18, 24, 48))
    draw = ImageDraw.Draw(image)
    if marker:
        # Storage-space corners: red top-left, green top-right, blue bottom-left.
        draw.rectangle([0, 0, 19, 19], fill=(255, 0, 0))
        draw.rectangle([width - 20, 0, width - 1, 19], fill=(0, 255, 0))
        draw.rectangle([0, height - 20, 19, height - 1], fill=(0, 0, 255))
    bar = 8
    left = (index * bar) % max(1, width - bar)
    draw.rectangle(
        [left, height // 3, left + bar, height // 3 + bar], fill=(250, 250, 250)
    )
    return image


def _pcm_chunk(
    first: int,
    count: int,
    rate: int,
    *,
    tone_start: float,
    tone_freq: float,
    amplitude: int,
) -> bytes:
    samples = bytearray()
    for offset in range(count):
        seconds = (first + offset) / rate
        value = (
            int(amplitude * math.sin(2 * math.pi * tone_freq * seconds))
            if seconds >= tone_start
            else 0
        )
        samples += value.to_bytes(2, "little", signed=True)
    return bytes(samples)


def write_video(
    path: str | Path,
    *,
    duration: float = 2.0,
    fps: int = 10,
    size: tuple[int, int] = (160, 90),
    rotation: int = 0,
    audio: bool = False,
    audio_only: bool = False,
    tone_start: float = 0.0,
    tone_freq: float = 440.0,
    tone_amplitude: int = 8000,
    marker: bool = False,
    noise: bool = False,
) -> Path:
    """Write a short synthetic video (optionally with a muxed tone track)."""
    path = Path(path)
    container = av.open(str(path), "w")
    try:
        video = None
        audio_stream = None
        if not audio_only:
            video = container.add_stream("libx264", rate=Fraction(fps))
            video.cctx.width, video.cctx.height = size
            video.cctx.pix_fmt = "yuv420p"
            if rotation:
                video.set_display_rotation(rotation)
        if audio or audio_only:
            audio_stream = container.add_stream("aac", rate=48_000)
            audio_stream.cctx.layout = "mono"

        if video is not None:
            for index in range(max(1, round(duration * fps))):
                picture = av.VideoFrame.from_image(
                    _frame_image(size, index, marker=marker, noise=noise)
                )
                picture.pts = index
                picture.time_base = Fraction(1, fps)
                for packet in video.encode(picture):
                    container.mux(packet)

        if audio_stream is not None:
            rate = 48_000
            chunk = 4_800
            total = round(duration * rate)
            for first in range(0, total, chunk):
                count = min(chunk, total - first)
                frame = av.AudioFrame(format="s16", layout="mono", samples=count)
                frame.sample_rate = rate
                frame.planes[0].update(
                    _pcm_chunk(
                        first,
                        count,
                        rate,
                        tone_start=tone_start,
                        tone_freq=tone_freq,
                        amplitude=tone_amplitude,
                    )
                )
                frame.pts = first
                frame.time_base = Fraction(1, rate)
                for packet in audio_stream.encode(frame):
                    container.mux(packet)
            for packet in audio_stream.encode(None):
                container.mux(packet)

        if video is not None:
            for packet in video.encode(None):
                container.mux(packet)
    finally:
        container.close()
    return path


class FakeRLM(types.ModuleType):
    """A minimal `rlm` module: model info plus a display-event recorder."""

    def __init__(self, info: dict):
        super().__init__("rlm")
        self.info = info
        self.emitted: list[dict] = []

    async def host_request(
        self, request_type: str, payload: dict | None = None
    ) -> dict:
        if request_type != "model.info":
            raise AssertionError(f"unexpected host request: {request_type}")
        return dict(self.info)

    def emit(self, data: dict) -> None:
        self.emitted.append(data)


@contextlib.contextmanager
def fake_rlm(info: dict):
    module = FakeRLM(info)
    previous = sys.modules.get("rlm")
    sys.modules["rlm"] = module
    try:
        yield module
    finally:
        if previous is None:
            sys.modules.pop("rlm", None)
        else:
            sys.modules["rlm"] = previous


def image_only_model() -> dict:
    return {
        "id": "fake-vision",
        "input": ["text", "image"],
        "toolOutputMedia": ["text", "image"],
    }


def text_only_model() -> dict:
    return {"id": "fake-text", "input": ["text"], "toolOutputMedia": ["text"]}


def full_media_model() -> dict:
    return {
        "id": "fake-media",
        "input": ["text", "image", "audio"],
        "toolOutputMedia": ["text", "image", "audio"],
    }


def audio_input_only_model() -> dict:
    return {
        "id": "fake-audio-input",
        "input": ["text", "image", "audio"],
        "toolOutputMedia": ["text", "image"],
    }


def attachments(fake: FakeRLM) -> list[dict]:
    from read_video.video import _ATTACHMENT_DISPLAY_MIME

    return [
        event[_ATTACHMENT_DISPLAY_MIME]
        for event in fake.emitted
        if _ATTACHMENT_DISPLAY_MIME in event
    ]


def image_attachments(fake: FakeRLM) -> list[dict]:
    return [item for item in attachments(fake) if item["mime_type"] == "image/jpeg"]


def audio_attachments(fake: FakeRLM) -> list[dict]:
    return [item for item in attachments(fake) if item["mime_type"] == "audio/wav"]


def wav_samples(wav_bytes: bytes) -> tuple[tuple[int, int, int, int], list[int]]:
    import io
    import wave

    with wave.open(io.BytesIO(wav_bytes), "rb") as handle:
        params = (
            handle.getnchannels(),
            handle.getsampwidth(),
            handle.getframerate(),
            handle.getnframes(),
        )
        data = handle.readframes(handle.getnframes())
    return params, list(array("h", data))


def rms(samples: list[int]) -> float:
    if not samples:
        return 0.0
    return math.sqrt(sum(value * value for value in samples) / len(samples))


_TEMP: tempfile.TemporaryDirectory | None = None
_FIXTURES: dict[str, Path] = {}


def temp_dir() -> Path:
    global _TEMP
    if _TEMP is None:
        _TEMP = tempfile.TemporaryDirectory()
    return Path(_TEMP.name)


def fixture(name: str, suffix: str = ".mp4", **kwargs) -> Path:
    """Write (once) and return a named synthetic fixture."""
    if name not in _FIXTURES:
        _FIXTURES[name] = write_video(temp_dir() / f"{name}{suffix}", **kwargs)
    return _FIXTURES[name]


def _cleanup() -> None:
    global _TEMP
    if _TEMP is not None:
        _TEMP.cleanup()
        _TEMP = None


atexit.register(_cleanup)
