"""Reader entry point for loading on-disk images into model context."""

from __future__ import annotations

import attach_image


async def run(*paths: str) -> str:
    """Load one or more on-disk images into the model's context as attachments.

    This is the reader name for image input. It delegates to ``attach_image`` so
    the bounded resize, format, and vision-capability checks stay identical;
    ``attach_image`` remains supported and callable on its own.

    Args:
        *paths: One or more image paths. Relative, absolute, or `~`-prefixed.
            Supported formats: PNG, JPEG, GIF, WebP.

    Returns:
        A short confirmation listing the images loaded into context.

    Raises:
        FileNotFoundError: If a path does not exist or is not a regular file.
        ValueError: If a file is not a supported image, is too large, or cannot
            be compressed enough for safe inline rendering and replay.
        RuntimeError: If the current model cannot accept images.
    """
    return await attach_image.run(*paths)
