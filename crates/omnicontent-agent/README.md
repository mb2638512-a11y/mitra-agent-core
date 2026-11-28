# MITRA OmniContent Agent (Rust)

This is the Rust-first integration area for the feature set documented by
[arpitboss/Omnicontent-AI](https://github.com/arpitboss/Omnicontent-AI).

It is an independent Rust implementation, not a verbatim copy of the upstream
JavaScript/TypeScript source. The upstream README states MIT licensing, but its
referenced LICENSE file was not available when this integration was prepared.
Review the upstream licence before importing any original source files.

## Current implementation

- Local-only Axum service (127.0.0.1 by default).
- Create, list and inspect content-generation jobs.
- Typed job lifecycle with guarded state transitions.
- Requested output types: transcript, summary, blog, short clips, LinkedIn post
  and X thread.
- HTTPS-only source URL validation with local/private literal IP rejection.
- Unit tests for URL policy, job storage and state transitions.

## Run

From this directory:

```bash
cargo test
MITRA_CONTENT_PORT=8788 cargo run
```

PowerShell:

```powershell
$env:MITRA_CONTENT_PORT = "8788"
cargo run
```

## API

- `GET /health`
- `POST /api/v1/content/atomize`
- `GET /api/v1/content`
- `GET /api/v1/content/{id}`

Example request:

```json
{
  "source_url": "https://example.com/video.mp4",
  "outputs": ["transcript", "summary", "blog", "short_clips"],
  "language": "en"
}
```

## Production hardening still required

The current job store is in-memory and the service only creates/inspects jobs.
It does not yet download media, call Gemini, invoke FFmpeg, persist to a database,
or publish to social networks. Those features must be added as explicit MITRA
capability adapters with scoped credentials, bounded timeouts, idempotency,
audit receipts and user approval for external publishing.

Before fetching a URL, the future worker must resolve DNS and reject every
private/reserved address, then pin the validated destination to prevent DNS
rebinding. Do not treat the initial URL parser as complete SSRF protection.
