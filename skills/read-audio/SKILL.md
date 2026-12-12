---
name: read-audio
description: Load a bounded range of a local audio file into the model's context as a playable attachment so the model can listen to it. Decodes locally with PyAV; requires a model whose input and tool-result transport both carry audio.
---

# Read Audio

Load a range of a local audio file into the model's context as an audio
attachment. The audio is decoded locally, so no external process is spawned
and the original file is left untouched.

## When to use this

- The user points at an audio file and wants you to listen to it.
- You need to understand speech, music, or sound events in a recording.
- A video's soundtrack matters and you only need the audio.

## When NOT to use this

For *programmatic* audio work - measuring loudness, reading waveform samples,
speech-to-text, or slicing files for later processing - open the file with
PyAV in the kernel instead. That path does not put audio in the model's
context.

## Usage

Call the prepared `read_audio` import directly in the Python kernel:

```python
print(await read_audio("meeting.m4a"))
print(await read_audio("meeting.m4a", 30.0, 90.0))
```

`start` and `end` are seconds on the source timeline. With no arguments the
first 120 seconds are loaded. A single call loads at most 120 seconds; longer
requests are trimmed and the result says so. `end` is clamped to the file's
duration, and `start` must be inside the file.

The skill emits one mono 24 kHz signed 16-bit WAV attachment with a label like
`[audio 30.0-90.0s]`, so the model knows which part of the source it hears.
Internal timeline gaps are preserved as silence.

Limits: the source file must be under 512 MB and the emitted attachment is
kept under 8 million base64 characters. Containers are detected from their
bytes, never from the file extension, and must decode with PyAV.

The model must accept audio input *and* its transport must be able to carry
audio in a tool result. If the model has audio input but the transport cannot
carry it, the skill raises an error naming both and suggests a transport that
can (such as `openai-codex`, the `openai-codex-responses` transport) instead of
silently dropping the audio.

Errors name the fix: choose a shorter range, convert the file to WAV, or pass
a file that actually contains an audio track. Images are rejected with a
pointer to `read_image`.
