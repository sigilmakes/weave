"""Tests for host-side prompt expansion and its JSON protocol."""

from __future__ import annotations

import asyncio
import base64
import json
import os
import subprocess
import sys
import types
import unittest
from pathlib import Path

import read_video

from . import support

PACKAGE_ROOT = Path(__file__).resolve().parents[1]


def expand(*args, **kwargs):
    return read_video.expand_for_prompt(*args, **kwargs)


def json_cli(payload: dict) -> subprocess.CompletedProcess:
    env = dict(os.environ)
    env["PYTHONPATH"] = str(PACKAGE_ROOT / "src")
    return subprocess.run(
        [sys.executable, "-m", "read_video.expand"],
        input=json.dumps(payload),
        text=True,
        capture_output=True,
        cwd=str(PACKAGE_ROOT),
        env=env,
        timeout=180,
        check=False,
    )


class ExpandTests(unittest.TestCase):
    def test_expand_matches_run(self) -> None:
        path = support.fixture("plain", duration=2.0, fps=10, size=(160, 90))
        with support.fake_rlm(support.image_only_model()) as fake:
            asyncio.run(read_video.run(str(path), fps=2.0, max_frames=4, audio=False))
        result = expand(str(path), fps=2.0, max_frames=4, audio=False)
        self.assertEqual(
            [frame["label"] for frame in result["images"]],
            [item["label"] for item in support.image_attachments(fake)],
        )
        self.assertEqual(
            [frame["data"] for frame in result["images"]],
            [item["data"] for item in support.image_attachments(fake)],
        )
        self.assertEqual(result["audios"], [])
        self.assertEqual(result["omitted"], ["audio: audio=False was requested"])
        self.assertIn("frames: 4 JPEG (160x90)", result["text"])

    def test_audio_acceptance_comes_from_the_host(self) -> None:
        path = support.fixture("tone", duration=3.0, fps=10, audio=True, tone_start=1.0)
        refused = expand(str(path), start=0.2, end=0.7, accepts_audio=False)
        self.assertEqual(refused["audios"], [])
        self.assertIn("audio: the host did not offer audio input", refused["omitted"])
        self.assertGreaterEqual(len(refused["images"]), 1)

        accepted = expand(str(path), start=0.2, end=0.7, accepts_audio=True)
        self.assertEqual(len(accepted["audios"]), 1)
        self.assertEqual(accepted["audios"][0]["label"], "[audio 0.2-0.7s]")
        self.assertEqual(accepted["audios"][0]["mimeType"], "audio/wav")
        self.assertNotIn("audio:", " ".join(accepted["omitted"]))

    def test_image_refusal_is_explicit(self) -> None:
        path = support.fixture("plain", duration=2.0, fps=10, size=(160, 90))
        result = expand(str(path), accepts_images=False, audio=False)
        self.assertEqual(result["images"], [])
        self.assertEqual(result["audios"], [])
        self.assertIn(
            "images: omitted (the host did not offer image input)", result["text"]
        )
        self.assertIn("image: the host did not offer image input", result["omitted"])

    def test_expand_never_queries_model_info(self) -> None:
        path = support.fixture("plain", duration=2.0, fps=10, size=(160, 90))
        bomb = types.ModuleType("rlm")

        def _boom(*args, **kwargs):
            raise AssertionError("expand_for_prompt must not call rlm")

        bomb.host_request = _boom
        bomb.emit = _boom
        previous = sys.modules.get("rlm")
        sys.modules["rlm"] = bomb
        try:
            result = expand(str(path), fps=1.0, audio=False)
        finally:
            if previous is None:
                sys.modules.pop("rlm", None)
            else:
                sys.modules["rlm"] = previous
        self.assertEqual(len(result["images"]), 2)

    def test_json_protocol_writes_one_object(self) -> None:
        path = support.fixture("plain", duration=2.0, fps=10, size=(160, 90))
        completed = json_cli(
            {
                "path": str(path),
                "fps": 1.0,
                "max_frames": 4,
                "audio": False,
            }
        )
        self.assertEqual(completed.returncode, 0, completed.stderr)
        result = json.loads(completed.stdout)
        self.assertEqual(set(result), {"text", "images", "audios", "omitted"})
        self.assertEqual(len(result["images"]), 2)
        self.assertEqual(result["images"][0]["mimeType"], "image/jpeg")
        self.assertTrue(
            base64.b64decode(result["images"][0]["data"]).startswith(b"\xff\xd8\xff")
        )
        self.assertEqual(result["audios"], [])

    def test_json_protocol_explains_audio_omission(self) -> None:
        path = support.fixture("tone", duration=3.0, fps=10, audio=True, tone_start=1.0)
        completed = json_cli(
            {"path": str(path), "start": 0.2, "end": 0.7, "accepts_audio": False}
        )
        self.assertEqual(completed.returncode, 0, completed.stderr)
        result = json.loads(completed.stdout)
        self.assertEqual(result["audios"], [])
        self.assertGreaterEqual(len(result["images"]), 1)
        self.assertEqual(
            result["omitted"], ["audio: the host did not offer audio input"]
        )

    def test_json_protocol_explains_image_omission(self) -> None:
        path = support.fixture("plain", duration=2.0, fps=10, size=(160, 90))
        completed = json_cli(
            {"path": str(path), "accepts_images": False, "audio": False}
        )
        self.assertEqual(completed.returncode, 0, completed.stderr)
        result = json.loads(completed.stdout)
        self.assertEqual(result["images"], [])
        self.assertEqual(result["audios"], [])
        self.assertIn("image: the host did not offer image input", result["omitted"])

    def test_json_protocol_reports_errors_as_one_object(self) -> None:
        completed = json_cli({"path": str(support.temp_dir() / "missing.mp4")})
        self.assertEqual(completed.returncode, 1)
        result = json.loads(completed.stdout)
        self.assertIn("error", result)
        self.assertIn("not an existing regular file", result["error"])

    def test_json_protocol_requires_an_object(self) -> None:
        env = dict(os.environ)
        env["PYTHONPATH"] = str(PACKAGE_ROOT / "src")
        completed = subprocess.run(
            [sys.executable, "-m", "read_video.expand"],
            input="[]",
            text=True,
            capture_output=True,
            cwd=str(PACKAGE_ROOT),
            env=env,
            timeout=180,
            check=False,
        )
        self.assertEqual(completed.returncode, 1)
        self.assertIn("expected a JSON object", json.loads(completed.stdout)["error"])
