# Media readers

Weave reads local images, audio, and video without sending the original file to a provider. The readers are prepared Python kernel skills, so a model can call them directly, and the CLI/TUI use the same decoding rules for files a user attaches.

## Readers

| Reader | What it loads | Defaults and bounds |
| --- | --- | --- |
| `read_image(*paths)` | PNG, JPEG, GIF, or WebP into the model's context | 20 MB / 36 MP per image; large images are downscaled to JPEG. `attach_image` remains an alias. |
| `read_audio(path, start=None, end=None)` | A local audio range as mono 24 kHz WAV | First 120 s by default; 120 s maximum per call; 512 MB source. |
| `read_video(path, start=None, end=None, fps=1.0, max_frames=12, max_dimension=768, audio=True)` | Timestamped JPEG frames plus the synchronized audio range | 1-24 frames, 0.05-8 fps, 128-1280 px, 600 s selected range, 2 GiB source, 1 MiB per frame. |

`read_video` uses PyAV locally. It never sends a native video block, and it does not transcribe audio. Frames are sampled at the requested rate with source timestamps and are labeled `[frame at 1.5s]`; audio is labeled `[audio 1.5-4.0s]`.

Audio and video decoding run in the Python kernel environment. The first Python session installs the declared `av` and `pillow` dependencies. Set `PRIME_AGENT_KERNEL_PYTHON` to use an existing interpreter instead.

## Attaching files

- CLI: `wv @recording.wav`, `wv @clip.mp4`, or `wv @note.md`. Images attach as inline image blocks; audio and video are expanded after the model is resolved. Files that are not media keep the existing text-embed behavior.
- TUI: type `@path` in the prompt, including `@"path with spaces"`. Audio and video extensions are resolved from the working directory and sent to the daemon, which expands them with the same rules. Images and other files stay ordinary prompt text. A path that names a directory is not treated as media. There is no file picker.

A model without image input refuses a video attachment. A model that accepts audio input through a transport that cannot carry audio in a tool result gets the frames (or the text) plus an explicit omission note. Nothing is silently dropped.

## Transport support

| API | User audio | Tool-result audio | Images |
| --- | --- | --- | --- |
| `openai-responses` | `input_audio` with an `audio_url` data URL | explicit omission text | carried |
| `openai-codex-responses` | `input_audio` with an `audio_url` data URL | `input_audio` with an `audio_url` data URL for WAV/MP3; explicit omission otherwise | carried |
| `azure-openai-responses` | same as `openai-responses` | explicit omission text | carried |
| `openai-completions` | explicit omission text | explicit omission text | carried when the model accepts images |
| `google-generative-ai`, `google-vertex` | `inlineData` with the audio MIME type | explicit omission text | carried |
| `anthropic-messages` | explicit omission text (the Messages API has no audio part) | explicit omission text | carried |
| `bedrock-converse-stream` | explicit omission text in this build | explicit omission text | carried |
| `mistral` | explicit omission text | explicit omission text | carried when the model accepts images |

An omission is always a text block in the same message, never a dropped part. The Bedrock Converse API itself has an audio block, but this build does not send it; that remains a transport limit, not a model capability.

## Capability truth

`model.info` reports:

- `input`: the modalities the live model accepts (`"audio"` appears when the model accepts it; video is decoded to images and has no modality of its own).
- `toolOutputMedia`: the media a tool result can carry on this transport. `openai-codex-responses` carries `audio`; other transports report text and image only.

`read_audio` requires `"audio"` in both lists. `read_video` requires `"image"` in `input`; it includes audio only when both audio facts are present. The system prompt's environment line is built when the session is assembled, so it can be stale after `/model`; the readers read `model.info` live.

## Session storage

All audio blocks and video-frame images marked `sessionMedia` are stored outside the JSONL:

```
session-artifacts/<session-id>/media/<sha256>.<extension>
```

The row keeps an empty `data` and `"media": "<session-id>/media/<name>"`. In memory the row stays hydrated, so providers, exports, forks, and the TUI see the base64 they already expect. A missing file becomes `[media unavailable: <mime> (session media file missing)]`. Inline images from `attach_image` and the CLI remain inline, so older sessions and builds keep reading them. Host-expanded video frames carry `"sessionMedia": true`, so their bytes are externalized like frames from the `read_video` reader.

## Limits

- No transcription and no native video transport. Video is local frames plus audio.
- A single audio attachment is bounded to 120 s per reader call; longer recordings need multiple calls.
- The TUI has no audio or file picker. Audio arrives through `@path`, and tool results render as `[Audio: <mime>, <bytes>]`.
- Transport audio support is narrower than model audio input. Use `model.info` rather than assuming a model's advertised modalities are enough.
