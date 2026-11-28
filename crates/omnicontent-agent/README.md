# MITRA OmniContent Agent (Rust)

Independent Rust implementation of the documented video-to-content feature set
from https://github.com/arpitboss/Omnicontent-AI.
No upstream source files have been copied; verify upstream licensing before
reusing any original source.

## Implemented foundation

- Rust workspace and Axum HTTP service bound to loopback by default.
- SQLite-backed persistent content jobs.
- Create, list and inspect content-generation jobs.
- Typed job lifecycle with guarded and persisted state transitions.
- Output types: transcript, summary, blog, short clips, LinkedIn post and X thread.
- HTTPS source URL validation with local/private literal IP rejection.
- Rust media downloader with DNS resolution and address pinning, private/reserved IP rejection, redirect revalidation, proxy bypass disabled, content-type checks, 512 MiB streaming cap, and generated storage filenames.
- FFmpeg speech-audio extraction through a fixed argv subprocess (no shell), one-hour duration cap, private-storage path checks and 14 MiB audio cap.
- Transcript-grounded AI clip selection and actual MP4 rendering with bounded 5–60 second windows, up to 8 clips, CPU/thread and timeout limits.
- Gemini inline-audio transcription with timestamp validation and language preservation.
- Validated SRT and WebVTT subtitle generation with cue ordering, timestamp and text-size checks.
- Optional Gemini subtitle translation that rejects any response that changes cue count or timestamps.
- Provider-independent AI, media-processing and publishing traits.
- Gemini generateContent adapter using GEMINI_API_KEY from the environment.
- POST generation endpoint that turns supplied transcripts/captions into reviewable content assets.
- Explicit per-job/per-output approval contract before publishing.
- GitHub Actions workflow for formatting, Clippy and Cargo tests.

## Gemini configuration

Set `GEMINI_API_KEY` in the process environment. Install FFmpeg and optionally set `MITRA_FFMPEG_PATH` to its executable path. `GEMINI_MODEL` is optional and defaults to `gemini-2.5-flash`. The API key is sent in the `x-goog-api-key` header and is never stored in the job database.

## Run

From this directory, run cargo test and cargo run.

PowerShell:
$env:MITRA_CONTENT_PORT = "8788"
$env:MITRA_CONTENT_DATABASE_URL = "sqlite://data/omnicontent.db"
cargo run

The service listens on 127.0.0.1:8788 by default. Database URL can be
overridden with MITRA_CONTENT_DATABASE_URL. Media storage defaults to `data/media` and can be changed with `MITRA_CONTENT_MEDIA_DIR`.

## API

- GET /health
- POST /api/v1/content/atomize
- GET /api/v1/content
- GET /api/v1/content/{id}
- POST /api/v1/content/{id}/download (downloads the configured source URL into the private media directory; no path is exposed in the response)
- POST /api/v1/content/{id}/transcribe (extracts speech audio with FFmpeg and returns Gemini timestamped transcript JSON; requires the job to be downloaded)
- POST /api/v1/content/{id}/clips (accepts the `transcript` array returned by transcription, asks Gemini to select highlights, renders MP4 clips with FFmpeg and stores them privately; requires the job to be downloaded)
- POST /api/v1/content/{id}/process (one-call workflow: download → speech transcription → best-effort clip rendering → AI content generation; returns the transcript, rendered clip IDs and review-ready assets)
- POST /api/v1/content/{id}/generate (JSON: `{"source_context":"transcript or captions text"}`)
- POST /api/v1/content/{id}/captions (JSON: `{"format":"srt","transcript":[{"start_ms":0,"end_ms":2500,"text":"Hello"}]}`; use `format: "vtt"` for WebVTT. Add `target_language: "Urdu"` to translate while preserving cue timestamps.)

Example job-creation request:
{
  "source_url": "https://example.com/video.mp4",
  "outputs": ["transcript", "summary", "blog", "short_clips"],
  "language": "en"
}

Clip rendering request after download and transcription:

```json
{ "transcript": [{ "start_ms": 0, "end_ms": 12000, "text": "Example spoken segment" }] }
```

The content-generation endpoint still accepts transcript/captions as text: `{"source_context":"Paste the transcript here."}`.

A successful generation returns the job with generated assets and status `ready_for_review`. The agent does not publish them automatically.

## Not yet implemented

This is not yet a complete video-generation product. A user-facing asset editor, OAuth publishing still requires concrete adapters. Captions are currently returned as text in the API response; a media-file download route and persisted subtitle assets remain future work. Media acquisition, bounded FFmpeg speech-audio extraction, Gemini timestamped transcription, transcript-grounded clip selection and actual FFmpeg MP4 rendering are implemented. The one-call `/process` endpoint orchestrates the core pipeline. Clip rendering is best-effort: if clip selection/rendering fails, the transcript and reviewable text assets can still be returned with a `clip_warning`. Publishing remains manual and approval-gated. Publishing must remain approval-gated, use scoped OAuth credentials,
provider idempotency and audit receipts. Do not expose this local service to
the public internet without MITRA authentication, authorization and rate limits.
