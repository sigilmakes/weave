"""Decode bounded video intervals into model-facing image and audio attachments."""

from .video import expand_for_prompt, run

__all__ = ["expand_for_prompt", "run"]
