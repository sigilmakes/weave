"""Behavior tests for the read_video skill."""

from __future__ import annotations

import asyncio
import base64
import io
import re
import unittest
from pathlib import Path

from PIL import Image

import read_video
from read_video import audio as audio_module
from read_video import video as video_module

from . import support

_FRAME_LABEL = re.compile(r"^\[frame at ([\d.]+)s\]$")


def fixture(name: str, suffix: str = ".mp4", **kwargs) -> Path:
    return support.fixture(name, suffix, **kwargs)


def run_skill(*args, **kwargs):
    return asyncio.run(read_video.run(*args, **kwargs))


def frame_labels(fake: support.FakeRLM) -> list[str]:
    return [item["label"] for item in support.image_attachments(fake)]


def frame_timestamps(fake: support.FakeRLM) -> list[float]:
    stamps = []
    for label in frame_labels(fake):
        match = _FRAME_LABEL.match(label)
        if match is None:
            raise AssertionError(f"unexpected frame label: {label!r}")
        stamps.append(float(match.group(1)))
    return stamps


def jpeg(attachment: dict) -> Image.Image:
    return Image.open(io.BytesIO(base64.b64decode(attachment["data"]))).convert("RGB")


class FrameTests(unittest.TestCase):
    def test_default_window_and_timestamps(self) -> None:
        path = fixture("plain", duration=2.0, fps=10, size=(160, 90))
        with support.fake_rlm(support.image_only_model()) as fake:
            text = run_skill(str(path), audio=False)
        self.assertIn(f"video: {path}", text)
        self.assertIn("duration: 2.00s", text)
        self.assertIn("range: 0.0-2.0s at 1.0 fps", text)
        self.assertEqual(len(support.image_attachments(fake)), 2)
        for actual, expected in zip(frame_timestamps(fake), [0.0, 1.0]):
            self.assertAlmostEqual(actual, expected, delta=0.11)
        self.assertIn("frames: 2 JPEG (160x90)", text)
        self.assertEqual(frame_labels(fake), ["[frame at 0.0s]", "[frame at 1.0s]"])

    def test_fps_and_max_frames_shape_the_window(self) -> None:
        path = fixture("plain", duration=2.0, fps=10, size=(160, 90))
        with support.fake_rlm(support.image_only_model()) as fake:
            run_skill(str(path), fps=2.0, max_frames=4, audio=False)
        self.assertEqual(len(support.image_attachments(fake)), 4)
        for actual, expected in zip(frame_timestamps(fake), [0.0, 0.5, 1.0, 1.5]):
            self.assertAlmostEqual(actual, expected, delta=0.11)

    def test_explicit_range_is_honored(self) -> None:
        path = fixture("plain", duration=2.0, fps=10, size=(160, 90))
        with support.fake_rlm(support.image_only_model()) as fake:
            text = run_skill(
                str(path), start=0.5, end=1.6, fps=1.0, max_frames=4, audio=False
            )
        stamps = frame_timestamps(fake)
        self.assertEqual(len(stamps), 2)
        self.assertAlmostEqual(stamps[0], 0.5, delta=0.11)
        self.assertAlmostEqual(stamps[1], 1.5, delta=0.11)
        self.assertIn("range: 0.5-1.6s at 1.0 fps", text)

    def test_sparse_read_preserves_source_timestamps(self) -> None:
        path = fixture("long", duration=8.0, fps=10, size=(160, 90))
        with support.fake_rlm(support.image_only_model()) as fake:
            run_skill(str(path), start=6.0, end=8.0, fps=1.0, audio=False)
        stamps = frame_timestamps(fake)
        self.assertEqual(len(stamps), 2)
        self.assertAlmostEqual(stamps[0], 6.0, delta=0.11)
        self.assertAlmostEqual(stamps[1], 7.0, delta=0.11)

    def test_source_timestamps_are_not_resampled(self) -> None:
        path = fixture("plain", duration=2.0, fps=10, size=(160, 90))
        with support.fake_rlm(support.image_only_model()) as fake:
            run_skill(str(path), start=0.0, end=1.0, fps=3.0, max_frames=4, audio=False)
        stamps = frame_timestamps(fake)
        self.assertEqual(len(stamps), 3)
        for actual, expected in zip(stamps, [0.0, 0.3, 0.6]):
            self.assertAlmostEqual(actual, expected, delta=0.11)
        for stamp in stamps:
            ticks = round(stamp * 10)
            self.assertAlmostEqual(stamp, ticks / 10, delta=0.001)

    def test_range_end_clamped_to_duration(self) -> None:
        path = fixture("plain", duration=2.0, fps=10, size=(160, 90))
        with support.fake_rlm(support.image_only_model()) as fake:
            text = run_skill(str(path), end=100.0, audio=False)
        self.assertIn("clamped to the 2.00s duration", text)
        self.assertIn("range: 0.0-2.0s", text)
        self.assertEqual(len(support.image_attachments(fake)), 2)

    def test_wide_range_reports_frame_truncation(self) -> None:
        path = fixture("long", duration=8.0, fps=10, size=(160, 90))
        with support.fake_rlm(support.image_only_model()) as fake:
            text = run_skill(str(path), end=8.0, fps=2.0, max_frames=4, audio=False)
        self.assertEqual(len(support.image_attachments(fake)), 4)
        self.assertIn("wider than 4 frames", text)
        self.assertIn("sampled the first 4 frames", text)

    def test_rotation_normalizes_dimensions_and_orientation(self) -> None:
        path = fixture("rotated", duration=2.0, fps=10, rotation=90, marker=True)
        with support.fake_rlm(support.image_only_model()) as fake:
            text = run_skill(str(path), fps=1.0, max_frames=2, audio=False)
        image = jpeg(support.image_attachments(fake)[0])
        self.assertEqual(image.size, (90, 160))
        self.assertIn("rotation 90°", text)
        self.assertIn("resolution: 90x160", text)
        width, height = image.size
        top_left = image.getpixel((5, 5))
        bottom_left = image.getpixel((5, height - 6))
        bottom_right = image.getpixel((width - 6, height - 6))
        self.assertGreater(top_left[1], 140, top_left)  # green was storage top-right
        self.assertGreater(bottom_left[0], 140, bottom_left)  # red was storage top-left
        self.assertGreater(
            bottom_right[2], 140, bottom_right
        )  # blue was storage bottom-left

    def test_max_dimension_downscales_preserving_aspect(self) -> None:
        path = fixture("wide", duration=2.0, fps=10, size=(320, 180))
        with support.fake_rlm(support.image_only_model()) as fake:
            text = run_skill(str(path), max_dimension=128, audio=False)
        image = jpeg(support.image_attachments(fake)[0])
        self.assertEqual(image.size, (128, 72))
        self.assertIn("frames: 2 JPEG (128x72)", text)

    def test_frames_stay_under_per_jpeg_cap(self) -> None:
        path = fixture("noise", duration=1.0, fps=5, size=(640, 360), noise=True)
        with support.fake_rlm(support.image_only_model()) as fake:
            run_skill(str(path), fps=1.0, max_frames=2, max_dimension=1280, audio=False)
        for attachment in support.image_attachments(fake):
            self.assertLessEqual(len(base64.b64decode(attachment["data"])), 1024 * 1024)

    def test_total_emitted_frames_stay_capped(self) -> None:
        path = fixture("long", duration=8.0, fps=10, size=(160, 90))
        with support.fake_rlm(support.image_only_model()) as fake:
            run_skill(str(path), end=8.0, fps=8.0, max_frames=24, audio=False)
        self.assertEqual(len(support.image_attachments(fake)), 24)

    def test_summary_is_emitted_once_after_the_attachments(self) -> None:
        path = fixture("plain", duration=2.0, fps=10, size=(160, 90))
        with support.fake_rlm(support.image_only_model()) as fake:
            text = run_skill(str(path), fps=1.0, max_frames=2, audio=False)
        summaries = [event for event in fake.emitted if "text/plain" in event]
        self.assertEqual(len(summaries), 1)
        self.assertIs(summaries[0], fake.emitted[-1])
        self.assertEqual(summaries[0]["text/plain"], text)
        self.assertTrue(all(item["label"] for item in support.image_attachments(fake)))

    def test_mkv_container_is_supported(self) -> None:
        path = fixture("matroska", suffix=".mkv", duration=2.0, fps=10)
        with support.fake_rlm(support.image_only_model()) as fake:
            run_skill(str(path), fps=1.0, audio=False)
        self.assertGreaterEqual(len(support.image_attachments(fake)), 2)

    def test_empty_range_has_no_frame(self) -> None:
        path = fixture("plain", duration=2.0, fps=10, size=(160, 90))
        with (
            support.fake_rlm(support.image_only_model()),
            self.assertRaisesRegex(ValueError, "No decodable video frame"),
        ):
            run_skill(str(path), start=1.999, end=2.0, audio=False)


class AudioTests(unittest.TestCase):
    def test_audio_range_matches_frames_and_sync(self) -> None:
        path = fixture(
            "tone", duration=3.0, fps=10, audio=True, tone_start=1.0, marker=False
        )
        with support.fake_rlm(support.full_media_model()) as fake:
            text = run_skill(str(path), start=0.2, end=0.7, fps=1.0, max_frames=4)
        audio = support.audio_attachments(fake)
        self.assertEqual(len(audio), 1)
        self.assertEqual(audio[0]["label"], "[audio 0.2-0.7s]")
        self.assertAlmostEqual(audio[0]["audio_start_seconds"], 0.2)
        self.assertAlmostEqual(audio[0]["audio_end_seconds"], 0.7)
        self.assertIn("audio: included 0.2-0.7s mono 24 kHz WAV", text)
        params, samples = support.wav_samples(base64.b64decode(audio[0]["data"]))
        self.assertEqual(params, (1, 2, 24_000, 12_000))
        self.assertLess(support.rms(samples), 200.0)

        with support.fake_rlm(support.full_media_model()) as loud:
            run_skill(str(path), start=1.2, end=1.7, fps=1.0, max_frames=4)
        loud_audio = support.audio_attachments(loud)
        self.assertEqual(loud_audio[0]["label"], "[audio 1.2-1.7s]")
        _, loud_samples = support.wav_samples(base64.b64decode(loud_audio[0]["data"]))
        self.assertGreater(support.rms(loud_samples), 1_500.0)

    def test_audio_budget_truncates_the_clip(self) -> None:
        path = fixture("tone", duration=3.0, fps=10, audio=True, tone_start=1.0)
        source = video_module._probe(str(path))
        self.assertIsNotNone(source.audio_position)
        budget = 100_000
        decoded = audio_module._decode_audio_range(
            open_container=lambda: video_module._open_container(source.path),
            audio_position=source.audio_position,
            origin=source.origin,
            start=0.2,
            end=2.7,
            max_base64_chars=budget,
        )
        self.assertTrue(decoded.truncated)
        expected_seconds = ((budget * 3 // 4 - 44) // 2) / 24_000
        self.assertAlmostEqual(decoded.end - decoded.start, expected_seconds, places=6)
        self.assertLessEqual(len(base64.b64encode(decoded.wav)), budget)
        params, _ = support.wav_samples(decoded.wav)
        self.assertEqual(params[3], round((decoded.end - decoded.start) * 24_000))

    def test_audio_false_is_omitted_explicitly(self) -> None:
        path = fixture("tone", duration=3.0, fps=10, audio=True, tone_start=1.0)
        with support.fake_rlm(support.full_media_model()) as fake:
            text = run_skill(str(path), audio=False)
        self.assertEqual(support.audio_attachments(fake), [])
        self.assertIn("audio omitted", text.replace(":", ""))
        self.assertIn("audio=False was requested", text)

    def test_video_without_audio_stream_says_so(self) -> None:
        path = fixture("plain", duration=2.0, fps=10, size=(160, 90))
        with support.fake_rlm(support.full_media_model()) as fake:
            text = run_skill(str(path))
        self.assertEqual(support.audio_attachments(fake), [])
        self.assertIn("the file has no audio stream", text)

    def test_image_only_model_keeps_frames_and_omits_audio(self) -> None:
        path = fixture("tone", duration=3.0, fps=10, audio=True, tone_start=1.0)
        with support.fake_rlm(support.image_only_model()) as fake:
            text = run_skill(str(path))
        self.assertGreaterEqual(len(support.image_attachments(fake)), 1)
        self.assertEqual(support.audio_attachments(fake), [])
        self.assertIn("does not accept audio input", text)

    def test_audio_input_without_tool_output_omits_audio(self) -> None:
        path = fixture("tone", duration=3.0, fps=10, audio=True, tone_start=1.0)
        with support.fake_rlm(support.audio_input_only_model()) as fake:
            text = run_skill(str(path))
        self.assertEqual(support.audio_attachments(fake), [])
        self.assertIn("transport cannot carry audio in a tool result", text)

    def test_audio_is_attached_when_model_and_transport_allow_it(self) -> None:
        path = fixture("tone", duration=3.0, fps=10, audio=True, tone_start=1.0)
        with support.fake_rlm(support.full_media_model()) as fake:
            run_skill(str(path), fps=1.0, max_frames=2)
        attachments = support.attachments(fake)
        self.assertTrue(any(item["mime_type"] == "audio/wav" for item in attachments))
        audio = support.audio_attachments(fake)[0]
        self.assertIs(audio["session_media"], True)
        self.assertEqual(audio["path"], str(path))

    def test_text_only_model_refuses(self) -> None:
        path = fixture("plain", duration=2.0, fps=10, size=(160, 90))
        with (
            support.fake_rlm(support.text_only_model()) as fake,
            self.assertRaisesRegex(RuntimeError, "vision-capable"),
        ):
            run_skill(str(path))
        self.assertEqual(fake.emitted, [])


class BoundTests(unittest.TestCase):
    def setUp(self) -> None:
        self.path = fixture("plain", duration=2.0, fps=10, size=(160, 90))

    def test_rejects_bad_times(self) -> None:
        with support.fake_rlm(support.image_only_model()):
            for kwargs in (
                {"start": -0.5},
                {"start": 1.0, "end": 1.0},
                {"start": 1.5, "end": 0.5},
                {"start": 100.0},
                {"start": float("nan")},
                {"end": float("inf")},
            ):
                with self.subTest(kwargs=kwargs), self.assertRaises(ValueError):
                    run_skill(str(self.path), **kwargs)

    def test_rejects_bad_fps(self) -> None:
        with support.fake_rlm(support.image_only_model()):
            for fps in (0.01, 9.0, float("nan")):
                with self.subTest(fps=fps), self.assertRaises(ValueError):
                    run_skill(str(self.path), fps=fps)

    def test_rejects_bad_frame_and_dimension_caps(self) -> None:
        with support.fake_rlm(support.image_only_model()):
            for kwargs in (
                {"max_frames": 0},
                {"max_frames": 25},
                {"max_dimension": 64},
                {"max_dimension": 2000},
            ):
                with self.subTest(kwargs=kwargs), self.assertRaises(ValueError):
                    run_skill(str(self.path), **kwargs)

    def test_selected_range_cap(self) -> None:
        with self.assertRaisesRegex(ValueError, "read at most 600s"):
            video_module._select_range(800.0, 0.0, 700.0, 1.0, 12)
        selected = video_module._select_range(1000.0, None, None, 1.0, 12)
        self.assertEqual(selected.end, 12.0)
        selected = video_module._select_range(1000.0, None, None, 0.05, 24)
        self.assertEqual(selected.end, 30.0)
        selected = video_module._select_range(1000.0, 4.0, None, 1.0, 24)
        self.assertEqual(selected.end, 28.0)

    def test_missing_file(self) -> None:
        with (
            support.fake_rlm(support.image_only_model()),
            self.assertRaises(FileNotFoundError),
        ):
            run_skill(str(support.temp_dir() / "no-such-video.mp4"))

    def test_unreadable_file(self) -> None:
        path = support.temp_dir() / "broken.mp4"
        path.write_bytes(b"this is not a video" * 64)
        with (
            support.fake_rlm(support.image_only_model()),
            self.assertRaisesRegex(ValueError, "Cannot decode"),
        ):
            run_skill(str(path))

    def test_audio_only_file_has_no_video_stream(self) -> None:
        path = fixture("audioonly", duration=2.0, audio_only=True)
        with (
            support.fake_rlm(support.image_only_model()),
            self.assertRaisesRegex(ValueError, "no video stream"),
        ):
            run_skill(str(path))

    def test_oversized_source_is_rejected(self) -> None:
        path = support.temp_dir() / "huge.mp4"
        with path.open("wb") as handle:
            handle.truncate(2 * 1024**3 + 1)
        with (
            support.fake_rlm(support.image_only_model()),
            self.assertRaisesRegex(ValueError, "2 GiB"),
        ):
            run_skill(str(path))

    def test_non_right_angle_rotation_is_rejected(self) -> None:
        path = fixture("skewed", duration=1.0, fps=5, rotation=45)
        with (
            support.fake_rlm(support.image_only_model()),
            self.assertRaisesRegex(ValueError, "display rotation"),
        ):
            run_skill(str(path))
