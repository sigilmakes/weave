"""JSON stdin/stdout entry point for host-side prompt expansion.

Reads one JSON object with the `expand_for_prompt` keyword fields, writes
exactly one JSON object to stdout, and sends diagnostics to stderr only.
"""

from __future__ import annotations

import json
import sys
from typing import Any

from .video import expand_for_prompt


def _optional_number(payload: dict[str, Any], name: str) -> float | None:
    value = payload.get(name)
    if value is None:
        return None
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise TypeError(f"{name} must be a number or null")
    return float(value)


def _optional_int(payload: dict[str, Any], name: str, default: int) -> int:
    value = payload.get(name)
    if value is None:
        return default
    if isinstance(value, bool) or not isinstance(value, int):
        raise TypeError(f"{name} must be an integer")
    return value


def _optional_bool(payload: dict[str, Any], name: str, default: bool) -> bool:
    value = payload.get(name)
    if value is None:
        return default
    if not isinstance(value, bool):
        raise TypeError(f"{name} must be a bool")
    return value


def _optional_float(payload: dict[str, Any], name: str, default: float) -> float:
    value = payload.get(name)
    if value is None:
        return default
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise TypeError(f"{name} must be a number")
    return float(value)


def _main() -> int:
    try:
        payload = json.loads(sys.stdin.read())
        if not isinstance(payload, dict):
            raise TypeError("expected a JSON object on stdin")
        path = payload.get("path")
        if not isinstance(path, str) or not path:
            raise ValueError("path must be a non-empty string")
        result = expand_for_prompt(
            path,
            start=_optional_number(payload, "start"),
            end=_optional_number(payload, "end"),
            fps=_optional_float(payload, "fps", 1.0),
            max_frames=_optional_int(payload, "max_frames", 12),
            max_dimension=_optional_int(payload, "max_dimension", 768),
            audio=_optional_bool(payload, "audio", True),
            accepts_audio=_optional_bool(payload, "accepts_audio", True),
            accepts_images=_optional_bool(payload, "accepts_images", True),
        )
    except Exception as error:  # noqa: BLE001 - the CLI converts any failure to one object
        print(str(error), file=sys.stderr)
        json.dump({"error": str(error)}, sys.stdout)
        sys.stdout.write("\n")
        return 1

    json.dump(result, sys.stdout)
    sys.stdout.write("\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(_main())
