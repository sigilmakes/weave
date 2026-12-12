---
name: read-video
description: Decode a bounded interval of a local video (MP4, MOV, MKV, WebM, AVI, MPEG-TS, OGG) into timestamped JPEG frames plus synchronized mono audio, so the model can watch and hear the clip instead of reading a description. Use when the user points at a video file or asks what happens in one. Requires a vision-capable model; audio needs a model and transport that accept audio tool output.
---

# Read Video

`read_video` decodes a bounded interval of a local video into model-facing
attachments: one labeled JPEG per sampled frame and one labeled mono WAV clip
covering the same interval. The kernel turns each label into a text block next
to its media, so the model sees which moment each frame belongs to.

## When to use this

- The user points at a video file and asks what happens, what is said, or
  whether something appears in it.
- You need to inspect a few seconds of footage — a scene, a sign, a gesture.
- You need the soundtrack of a clip, not just its frames.

## Usage

```python
print(await read_video("clip.mp4"))
print(await read_video("clip.mp4", start=12.0, end=18.0, fps=2, max_frames=8))
print(await read_video("clip.mp4", start=30.0, end=34.0, audio=False))
```

Arguments:

- `path`: local video file. Remote URLs and playlists are not accepted.
- `start` / `end`: seconds. The default window starts at 0 and covers
  `min(30s, max_frames / fps)`.
- `fps`: sampled frames per second, 0.05 to 8 (default 1).
- `max_frames`: frame cap, 1 to 24 (default 12).
- `max_dimension`: longest frame edge in pixels, 128 to 1280 (default 768).
- `audio`: include the same interval as audio (default on).

The result is a short text summary: source path, duration, selected range, the
actual frame timestamps, output resolution, whether audio was included, and
anything truncated or omitted. Omissions are always stated, never silent.

## Bounds

The reader refuses inputs it cannot present faithfully: files over 2 GiB,
selected ranges over 600 s, no video stream, no decodable frames, non-finite
times, `start < 0`, `start >= end`, and display rotations that are not 0, 90,
180, or 270 degrees. Frames are JPEG quality 80, at most 1 MiB each.

Audio is included only when the live model lists `audio` in its input
modalities **and** the transport can carry audio in a tool result. Frames still
attach on an image-only model; the summary says why audio was omitted. A model
with no image input raises `RuntimeError` instead of attaching nothing.

## When NOT to use this

For programmatic analysis — measuring motion, extracting every frame, reading
metadata, computing hashes — open the file with PyAV in the kernel instead.
This skill exists to put media in the model's context, not to transcode files.

## Host expansion

Hosts that ingest a user-supplied video path into a prompt use the sync
`read_video.expand_for_prompt(...)` (or `python -m read_video.expand` with one
JSON object on stdin). It runs the same bounded decoder, takes capabilities
from the host instead of `model.info`, and returns
`{"text", "images", "audios", "omitted"}` without touching the kernel display
stream.
