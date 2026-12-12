"""Tests for the read_image reader alias."""

from __future__ import annotations

import asyncio
import base64
import sys
import types
from pathlib import Path

import pytest

_SKILLS_ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(_SKILLS_ROOT / "read-image" / "src"))
sys.path.insert(0, str(_SKILLS_ROOT / "attach-image" / "src"))

import attach_image  # noqa: E402
import read_image  # noqa: E402

_DISPLAY_MIME = "application/vnd.prime-agent.attachment+json"

_PNG_1PX = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="
)


def _install_fake_rlm(monkeypatch, emitted, input_modalities=("text", "image")):
    module = types.ModuleType("rlm")

    async def host_request(request):
        assert request == "model.info"
        return {
            "id": "fake-vision",
            "provider": "faux",
            "api": "faux",
            "input": list(input_modalities),
            "toolOutputMedia": list(input_modalities),
        }

    module.host_request = host_request
    module.emit = emitted.append
    monkeypatch.setitem(sys.modules, "rlm", module)


def test_run_delegates_to_attach_image(monkeypatch):
    calls = []

    async def fake_run(*paths):
        calls.append(paths)
        return "delegated"

    monkeypatch.setattr(attach_image, "run", fake_run)

    result = asyncio.run(read_image.run("first.png", "second.jpg"))

    assert result == "delegated"
    assert calls == [("first.png", "second.jpg")]


def test_multiple_paths_emit_one_attachment_each(tmp_path, monkeypatch):
    emitted = []
    _install_fake_rlm(monkeypatch, emitted)
    first = tmp_path / "first.png"
    second = tmp_path / "second.png"
    first.write_bytes(_PNG_1PX)
    second.write_bytes(_PNG_1PX)

    result = asyncio.run(read_image.run(str(first), str(second)))

    assert "Loaded 2 image(s) into context" in result
    assert len(emitted) == 2
    payloads = [event[_DISPLAY_MIME] for event in emitted]
    assert [payload["path"] for payload in payloads] == [str(first), str(second)]
    assert [payload["mime_type"] for payload in payloads] == ["image/png", "image/png"]


def test_vision_check_still_runs(tmp_path, monkeypatch):
    emitted = []
    _install_fake_rlm(monkeypatch, emitted, input_modalities=("text",))
    path = tmp_path / "image.png"
    path.write_bytes(_PNG_1PX)

    with pytest.raises(RuntimeError, match="does not support vision"):
        asyncio.run(read_image.run(str(path)))
    assert emitted == []
