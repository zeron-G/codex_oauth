# Rust migration from d912420

## Deliverables and ownership

The Cargo package supplies the primary CLI and async Rust library. The existing Python distribution continues to serve callers that import its classes or inject an httpx transport. The two installations expose the same command name. Use `cargo run --locked --` or `python -m codex_oauth.cli` to select one explicitly.

| Component | Rust responsibility | Compatibility check |
| --- | --- | --- |
| Library and CLI | Explicit provider selection, normalized model, content, usage, function calls, raw response, stdin and output modes | Compare JSON from both executables against identical local provider fixtures |
| Codex | Nested and flat auth files, environment precedence, JWT refresh, account header, Responses input and SSE | Check mixed system and tool messages, streamed deltas, terminal output and rotated credentials |
| Grok | Scoped OIDC, nested and flat caches, expiry and rotation, Chat Completions, model discovery | Exercise refresh and one 401 replay, reject malformed completions and truncated streams, preserve other accounts |
| Cursor | Own the Node child, browser login, model listing and a pending tool call across turns | Run the actual bundled bridge against a fake SDK and complete two concurrent vendor tool requests |

## Implementation order

1. Freeze the merged Python implementation and run its offline suite. Use its CLI output and provider request shapes as the reference.
2. Define a Rust request, normalized result and explicit provider configuration. Keep provider-native events and raw JSON accessible for callers that need fields outside the shared types.
3. Port file-backed authentication and transport together. Refresh before sending expired credentials. Retry a rejected bearer once, before consuming a response stream. Preserve unrelated cache fields and detect another login before replacing a cache.
4. Port Cursor process ownership separately. Keep the vendor JavaScript SDK in its own process. The Rust caller executes proposed tools and resumes the same run with the matching ID. Drop or close the child on cancellation, timeout or terminal events.
5. Switch the documented default installation to Cargo. Verify formatting, lint, tests, the installed executable, and the packaged bridge. Exercise the Rust build on Linux, macOS and Windows in CI.

## Acceptance and rollback

Use synthetic credentials, a loopback HTTP server and a fake Cursor SDK for repeatable offline checks. Real account access, upstream model availability and quota require separate live verification. The original Python distribution and the merged Git revision provide a rollback path for existing integrations. No token file format migration is required.
