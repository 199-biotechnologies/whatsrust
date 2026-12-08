# whatsrust

Pure Rust WhatsApp bridge. Single binary, no Node.js.

## wa-rs Dependency (Separate Repository)
- **Fork:** `199-biotechnologies/whatsapp-rust` (forked from jlucaso1/whatsapp-rust)
- **Local clone:** `../whatsapp-rust` (sibling directory)
- **Cargo.toml** points at the fork with pinned `rev`. `.cargo/config.toml` (gitignored) patches to local path for dev.
- **DO NOT** modify wa-rs files from this project. If a feature requires wa-rs changes, work in `../whatsapp-rust` instead.
- After pushing wa-rs changes, bump the `rev` in this project's `Cargo.toml`.

## Key Files
- `src/bridge.rs` — core bridge: events, all message types, typing, groups, polls, presence, delivery receipts, group cache, media download
- `src/download.rs` — file download manager: auto-saving inbound media, downloading from message IDs or HTTP URLs
- `src/transcribe.rs` — Whisper audio transcription: single-worker FIFO queue (strictly 1 at a time), OpenAI API, any OpenAI-compatible chat-completions model with audio input (`WHISPER_API_URL` ending in `/chat/completions`, e.g. Gemini) and local CLI backends, ffmpeg conversion; auto-transcriber follows the event bus and transcribes every received audio (off with `WHISPER_AUTO=0`, language via `WHISPER_LANGUAGE`), saves `inbound_messages.transcript` and emits a `transcription` SSE event
- `src/outbound.rs` — typed outbound ops (17 OpKinds), payload structs, execute_job() builds wa::Message + uploads media
- `src/bridge_events.rs` — broadcast event bus: BridgeEvent, OutboundStatusEvent, OutboundJobState, DeliveryStatus
- `src/api.rs` — REST API server (58 endpoints) + SSE streaming + CLI HTTP client
- `src/mcp.rs` — MCP server (33 tools, JSON-RPC over stdio, proxies to HTTP daemon)
- `src/storage.rs` — rusqlite Signal Protocol store + typed outbound queue + inbound history (media_path) + search + WhatsApp/local labels
- `src/polls.rs` — poll crypto (HKDF-SHA256 + AES-256-GCM)
- `src/dedup.rs` — generation-tracked DashMap dedup
- `src/read_receipts.rs` — batched receipt scheduler
- `src/qr.rs` — QR rendering (terminal/PNG/HTML/SVG)
- `src/instance_lock.rs` — single-instance file lock
- `src/lib.rs` — library crate entry: all modules pub (consumed by habb)
- `src/main.rs` — binary: daemon mode (REPL + API) + CLI client (57 commands) + MCP mode
- `crates/whatsrust-pilot/` — companion service (separate binary, own `pilot.db`): history mirror via REST/SSE (`ingest.rs`), LLM triage worker (`triage.rs`, `llm.rs`): project, rolling summary, intent, auto drafts; drafts/digest/chat lookup (`assist.rs`); WhatsApp /commands (`commands.rs`); `/ask` agent jobs: CLI adapters (`agents.rs`), queue + runner in throwaway git worktrees (`jobs.rs`); `/fix` jobs: branch worktree, tests, commit, push, `gh pr create` (`fix.rs`); web UI (`web.rs` + embedded `web/` assets, served on `pilot.bind`); settings editing from the UI saved to `pilot.toml` with `toml_edit`, comments kept (`settings.rs`); audit log page and failed-send records. Setup and usage: `crates/whatsrust-pilot/README.md`. Design: `docs/plans/2026-12-07-whatsrust-pilot-design.md`. Talks to the daemon only over HTTP, never links the bridge or wa-rs

## Running
- `scripts/run-daemon.ps1` builds and runs the daemon with `.env` loaded (`-Restart`, `-NoBuild`, `-Release`). The daemon itself does not read `.env`.

## Patterns
- SQLite-first sends: all 17 ops enqueue to SQLite via `enqueue_job()`, worker executes via `execute_job()`
- `enqueue_and_wait()` subscribes to broadcast BEFORE enqueue for sync send methods
- Whisper transcription queue: single background worker (`concurrency: 1`) ensures strictly serialized processing
- Inbound media auto-save: received media is saved to `downloads/` and tracked in `inbound_messages.media_path`
- `parse_jid()` for JID normalization (phone → @s.whatsapp.net, group → @g.us)
- `parking_lot::Mutex<Connection>` + `spawn_blocking` for SQLite
- `extract_content_inner` recursive descent for inbound message parsing
- Schema migrations via version check in `Store::new()` (currently v11; v11 added `inbound_messages.transcript`)
- Token-bucket rate limiter (burst + sustained rate) for anti-ban pacing
- Chat management ops (pin, mute, archive, mark-read, delete, star) use direct client calls, not the outbound queue
- Status/story sending (text, image, video, revoke) goes through the outbound queue like regular messages

## whatsrust-pilot
- AI features (summaries, project tagging, drafts, coding-agent jobs) live in `crates/whatsrust-pilot`, NOT in the bridge. Keep the bridge a plain WhatsApp bridge so it stays easy to sync with upstream.
- Config: `pilot.toml` (gitignored; template `crates/whatsrust-pilot/pilot.example.toml`). Data: `pilot.db` (gitignored). Schema migrations in `db.rs` (`PRAGMA user_version`, currently v7; v7 added `messages.transcript`: a late transcript makes triage re-summarize the chat from scratch). The LLM key is read from `llm.api_key_env` in the environment or a `.env`; `pilot.toml` hot-reloads. The Settings page edits projects, senders, agents, `[llm]`, `[triage]` and `[jobs]`; `[pilot]` and agent `command` stay file-only.
- Run: `cargo run -p whatsrust-pilot -- --config pilot.toml run` with the daemon running.
- Agents are the vendors' own CLIs (claude, codex, agy) logged in by the owner; never reuse their OAuth tokens in other tools.
- Format the pilot with `rustfmt` using its `crates/whatsrust-pilot/rustfmt.toml` (120 columns); `cargo fmt` at the workspace root would also reformat the bridge.
