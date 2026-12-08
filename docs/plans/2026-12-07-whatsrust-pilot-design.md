# whatsrust-pilot Design

**Date:** 2026-12-07
**Status:** Approved defaults (conversation), not yet implemented
**Replaces:** the in-daemon triage engine (`src/triage.rs`, schema v9 triage tables, `/api/triage/*`) and the GPUI crate (`crates/whatsrust-ui`) from commits `2b40e8b`..`829ec07`.

## Goal

A personal assistant on top of whatsrust that:

1. **Summarises** WhatsApp conversations, automatically and on demand ("resume this conversation", "what did I miss on project X").
2. **Tags conversations into configurable projects.**
3. **Helps answer**: drafts replies using project context, and, when a question needs real project knowledge, runs a coding-agent CLI (opencode, Claude Code, others) inside the project folder.
4. **Makes code changes on request** from WhatsApp, delivered as a pull request.
5. Has a **web interface** for inbox, summaries, drafts, jobs and configuration.

Automate as much as is safe. Nothing is sent to a contact without the owner's approval in v1.

## Non-goals (v1)

- Auto-sending replies to contacts.
- Multi-user or hosted product. This is a single-owner tool on the owner's machine.
- Changing the bridge beyond the small additions listed in "Bridge changes".
- A native desktop UI (GPUI may come back later as a client of the same API).
- Reusing subscription OAuth tokens in third-party harnesses (opencode plugins and similar). Agents are the vendors' own CLIs.

## Architecture

```
whatsrust daemon (bridge — kept close to upstream)
   │  REST  /api/*        SSE  /api/events        MCP (stdio, for agent CLIs)
   ▼
whatsrust-pilot  (new crate: crates/whatsrust-pilot, own binary, own SQLite)
   ├─ ingest ─────── subscribes to SSE, backfills via /api/history, stores in pilot.db
   ├─ triage worker ─ Gemini (OpenAI-compatible API): summary, project, intent, draft
   ├─ command router  /resume /draft /ask /fix /tag /digest from allowlisted senders
   ├─ job runner ──── agent CLI in project workdir; read-only or git worktree + PR
   ├─ web UI + API ── served by pilot, live updates via SSE
   └─ audit log ───── every LLM call, agent run, approval and send
```

**Why a separate process:** whatsrust stays a plain bridge that is easy to sync with upstream; the pilot can crash, restart or be rewritten without touching the WhatsApp session; and it uses only interfaces that already exist (REST/SSE/MCP).

## Bridge changes (keep minimal)

**As implemented (phase 1):** branch `pilot/phase-1` from `main`, removing the triage layer, rather than branching from `80c3936` and cherry-picking. The live `whatsapp.db` is already at schema v9, so going back to a pre-triage schema would have meant an awkward downgrade; removing forward keeps the bridge-level pieces exactly as they run today:

| Keep | Source | Why |
|---|---|---|
| Own-user `DeviceSentMessage` handling | `0325611` (`bridge.rs`, vendored `message.rs`/`pdo.rs`/`messages.rs`) | messages sent from the phone must reach the pilot for full-thread summaries |
| Labels storage + `GET /api/labels`, `POST /api/labels/assign` + SSE `label_update` events | `2b40e8b`/`f66c6ba`; local label assignment moved from the triage engine to `WhatsAppBridge::assign_local_label` | WhatsApp labels are a bridge feature; the pilot uses them as tagging hints |
| 8MB Windows stack link arg | `829ec07` | build fix |

Dropped: `src/triage.rs`, `ChatTriageRow` and its storage functions, `/api/triage/*`, the `triage=true` history mode, the `triage_update` SSE event, `triage.toml`, `crates/whatsrust-ui`. Schema **v10** drops the `chat_triage` table.

Bridge additions considered in phase 1 and **not needed**:

- `GET /api/chats`: the pilot builds its chat list from `/api/history` (paged with `before`) plus `/api/groups` for group names and push names from live events for DM names.
- A from-me flag: live `inbound` events already carry `is_from_me`; for history rows the pilot compares the sender with `pilot.owner_jids`.

`@lid` vs phone JIDs (phase 2): live events carry both `sender` (phone) and `sender_raw` (often `<n>@lid`). The pilot learns each `@lid` → phone pair into `jid_aliases`, merges the `@lid` chat (messages, summaries, project) into the phone chat, and canonicalizes later rows. A contact who never sends a live message keeps a separate `@lid` chat until they do.

Known gap: DM names come only from push names on live events; history rows carry none, and the daemon has no contacts endpoint. Chats with no live message since the pilot started show only their JID. A read-only `GET /api/contacts` in the bridge would fix this; left out to keep the bridge unchanged.

Known gap: rows that an older bridge build stored with a wrong sender (own messages under another number, group JID as sender) stay wrong in `whatsapp.db` and are mirrored as-is. They age out of the `backfill_days` window.

Known gap (found in live testing): edits from current WhatsApp clients arrive as `secret_encrypted_message` (`secret_enc_type` MESSAGE_EDIT = 2), encrypted with the original message's `messageSecret`. The bridge cannot decrypt them yet, so edited messages keep their original text. Upstream wa-rs stores message secrets (`MsgSecretStore`), so this is planned together with the wa-rs upgrade rather than hand-rolled now. The bridge does parse plain `protocol_message` MESSAGE_EDIT (14) and the legacy `edited_message` wrapper.

The wa-rs upgrade to `jlucaso1/whatsapp-rust` is evaluated separately (`docs/plans/2026-12-07-wa-rs-upgrade-eval.md`). Upstream now has native labels and on-demand history sync, which could replace our vendored patch later. It does not block this design.

## Configuration: `pilot.toml`

```toml
[pilot]
whatsrust_url = "http://127.0.0.1:7270"   # daemon API (WHATSRUST_PORT default)
whatsrust_token_env = "WHATSRUST_API_TOKEN"
db = "pilot.db"
bind = "127.0.0.1:7280"                     # web UI; set to a LAN/Tailscale IP to use from phone
ui_token_env = "PILOT_UI_TOKEN"             # required when bind is not loopback
owner_jids = ["5577991229001@s.whatsapp.net"]  # phone JID, plus your @lid if known

[ingest]
backfill_days = 7                           # history window imported and kept in sync
stream_idle_secs = 90                       # reconnect when the SSE stream is silent this long
resync_secs = 300                           # re-read history while streaming (WhatsApp history sync)

[llm]
base_url = "https://generativelanguage.googleapis.com/v1beta/openai"
api_key_env = "GEMINI_API_KEY"
model = "gemini-3.5-flash"
max_daily_usd = 2.0                         # hard stop for automatic triage

# Who may issue commands. Everyone else is context only.
[[senders]]
jid = "5577991229001@s.whatsapp.net"        # owner
allow = ["resume", "draft", "ask", "fix", "tag", "digest"]

[[senders]]
jid = "55...@s.whatsapp.net"                # a trusted colleague
allow = ["resume", "ask"]

[[projects]]
id = "whatsrust"
name = "WhatsRust"
workdir = "C:/Users/Ivens Joris/Documents/codes/whatsrust"
brief = "PROJECT.md"                        # context file inside workdir, used for drafts
chats = ["5577991229001@s.whatsapp.net"]    # explicit membership
labels = ["Dev"]                            # WhatsApp labels that imply this project
keywords = ["whatsrust", "bridge", "gpui"]  # hints for the classifier
automation = 2                              # see "Automation levels"
agent = "claude"
pr = { enabled = true, base = "main" }

# Only the vendors' own, unmodified CLIs, logged in once interactively by the owner.
# The pilot never reads or reuses their OAuth tokens.
[[agents]]
id = "claude"
kind = "claude"                             # adapter: claude | codex | agy | generic
command = "claude"
model = "opus"                              # optional
timeout_secs = 1800

[[agents]]
id = "codex"
kind = "codex"
command = "codex"
timeout_secs = 1800

[[agents]]
id = "agy"
kind = "agy"                                # Google Antigravity CLI
command = "agy"
model = "gemini-3.5-flash"                  # must match a slug from `agy models`
timeout_secs = 1800
```

Config is hot-reloaded and validated on load: every `workdir` must exist and be a git repo when `pr.enabled`, every `agent` must exist, every sender JID must parse. An invalid config keeps the last valid one and shows the error in the UI.

## Data model (`pilot.db`, rusqlite)

| Table | Purpose |
|---|---|
| `messages` | mirror of inbound/outbound messages the pilot has seen (id, chat, sender, from_me, kind, text, transcript, ts) |
| `chats` | chat jid, name, project_id, project_source (`manual` / `config` / `label` / `ai`), project_confidence, last_triaged_at |
| `summaries` | chat jid, version, range (first/last message id), text, open_items (JSON: questions, promises, deadlines), created_at. History is kept, not overwritten. |
| `drafts` | chat jid, reply_to message id, text, source (`llm` / `agent:<id>`), status (`pending` / `approved` / `sent` / `discarded`) |
| `jobs` | id, kind (`ask` / `fix`), project, requested_by, chat, prompt, agent, session_id, worktree, branch, pr_url, status, started/finished, cost |
| `job_events` | streamed agent output, for the UI and for debugging |
| `audit` | every LLM call (tokens, cost), agent run, approval and send |

**Manual beats automatic:** a project set manually (UI or `/tag`) is never overwritten by the classifier.

## Triage pipeline (automatic)

1. **Ingest:** each inbound event is stored. Voice notes are transcribed through the bridge (`/api/transcribe`) when the project allows it.
2. **Debounce per chat** (default 20s of quiet) so a burst of messages is one triage call.
3. **Classify project** in order: manual tag → `chats` in config → WhatsApp labels → LLM with keywords and project names. Below a confidence threshold (default 0.7) the chat goes to the **Unassigned** inbox. There is **no fallback to the first project.**
4. **Summarise incrementally:** the LLM gets the previous summary plus the new messages only, and returns the updated summary plus open items. Every 50 messages a full re-summary corrects drift.
5. **Detect intent:** `none` / `needs_reply` / `question_about_project` / `request_change`.
6. Act according to the project's **automation level**.

All third-party message text is passed to models as quoted data inside a clearly delimited block, with an instruction that it must not be followed as instructions.

## Automation levels (per project)

| Level | Automatic behaviour |
|---|---|
| 0 | Store only. Summaries on demand. |
| 1 | Project tag + rolling summary + open items. |
| 2 | Level 1 + a reply draft (Gemini, using `brief` from the project) when intent is `needs_reply`. |
| 3 | Level 2 + when intent is `question_about_project`, a **read-only** agent job runs and its answer replaces the draft. |

Auto-send does not exist in v1. `request_change` is never automated: it only shows a "Run /fix" suggestion to the owner.

## Commands (WhatsApp and UI)

From WhatsApp, commands are accepted only from allowlisted senders, in the owner's self-chat or as a message starting with `/` in any chat. Replies to commands go to the owner's self-chat by default, never to the contact's chat.

| Command | Does |
|---|---|
| `/resume [chat] [since]` | Summary of a conversation (current chat if omitted) |
| `/digest [project] [since]` | Summary across chats, per project |
| `/draft [instructions]` | Draft a reply for the current chat |
| `/ask <project> <question>` | Read-only agent job in the project; answer goes back to the requester |
| `/fix <project> <task>` | Write job in a worktree; result as a PR |
| `/tag <project>` | Manually set the project of the current chat |
| `/jobs`, `/cancel <id>` | Inspect or stop jobs |

A reply to a job's result message continues the same agent session (`--resume` / session id) instead of starting a new one.

## Agent jobs

**Which CLIs:** the vendors' native CLIs only — Claude Code, Codex and Antigravity (`agy`) — each logged in once by the owner with their own plan. Third-party harnesses that reuse a plan's OAuth token (for example opencode with an Antigravity auth plugin) are not supported: Google's Antigravity terms forbid using Antigravity credentials in third-party software, and accounts have been suspended for it, while running the unmodified `agy` CLI in headless mode from another program is reported as allowed. Plan quotas for headless use differ per vendor (Claude Code's `claude -p` draws on a separate monthly Agent SDK credit since 2026-06-15) — check each vendor's current terms; the adapter can switch any agent to an API key instead.

**Adapters:** one small adapter per CLI. The prompt always goes through stdin, never a command-line argument (which breaks on Windows quoting and length). The process working directory is the job's worktree.

| | Claude Code | Codex | Antigravity |
|---|---|---|---|
| Run | `claude -p` (prompt on stdin) | `codex exec -` (prompt on stdin) | `agy -p --input-format stream-json` (prompt as a JSON line on stdin) |
| Output | `--output-format stream-json` | `--json` | `--output-format stream-json`; check the `status` field, not the exit code, because a denied approval still exits 0 |
| Resume | `--resume <session_id>` | `codex exec resume <id>` | `--conversation <conversation_id>` |
| Read-only (`/ask`) | `--permission-mode plan` or a read-only `--allowedTools` list | `--sandbox read-only` | no read-only mode: relies on the throwaway worktree below |
| Write (`/fix`) | `--permission-mode acceptEdits` + allowed test commands | `--sandbox workspace-write` | `--mode accept-edits` |
| Timeout | pilot kills the process | pilot kills the process | `--print-timeout` + pilot kill |

A `generic` adapter covers other CLIs with plain stdout. Exact flags are verified against each installed CLI version during phase 5.

**Every job runs in its own git worktree,** `/ask` included. An `/ask` worktree is deleted afterwards, so even a CLI without a true read-only mode (Antigravity) cannot change the owner's working copy.

**Context:** every agent gets the whatsrust MCP server (read tools only: `whatsrust_history`, `whatsrust_search`, `whatsrust_transcribe_status`, `whatsrust_group_info`) so it can read the conversation itself rather than receive it pasted into the prompt. Send tools are not exposed to agents.

**`/ask` (read-only):** runs in a throwaway worktree of the project with read-only tools where the CLI supports them, timeout 10 min. The output contract has two parts: `reply` (text for the contact) and `notes` (private, for the owner). `reply` becomes a draft that the owner approves.

**`/fix` (write):**

1. Refuse unless the sender has `fix` and the project has `pr.enabled`.
2. `git fetch`, then create a worktree from `origin/<base>` on branch `pilot/<job-id>-<slug>` in a pilot-managed folder. The owner's working copy and any uncommitted changes there are never touched.
3. Run the agent with write tools, scoped to the worktree, timeout 30 min, progress streamed to the UI.
4. If there is no diff: report the answer, delete the worktree.
5. If there is a diff: run the project's test command if configured, commit, push the branch, open a PR with `gh pr create` (body: request, summary, test result, job id).
6. Send the PR link and summary back to the requester. Never push to the base branch and never merge.

**Limits:** max 1 write job per project and 2 jobs overall at once (queued beyond that); per-job timeout; daily cost cap for the LLM; a kill switch in the UI and `/cancel`.

## Web UI

Served by the pilot (static assets embedded in the binary, a small frontend with SSE). Loopback by default. When bound to a LAN or Tailscale address, a bearer token is required.

- **Inbox:** chats grouped by project, with an Unassigned group; unread count, one-line summary and intent badge.
- **Chat view:** messages on the left; on the right the summary, open items, draft editor with Approve & Send / Regenerate / Discard, and project selector.
- **Ask box:** "resume", "help me answer", free question about the chat or project.
- **Jobs:** live agent output, status, PR links, cancel, retry of failed jobs, a warning for jobs queued too long.
- **Audit:** commands, agent jobs, sends and failed sends, filterable; failed sends of the last 24 hours counted on the tab.
- **Settings:** projects, senders allowlist, automation levels, agents, LLM, triage and job limits, editable in the UI. Each save edits `pilot.toml` with `toml_edit` (comments and layout kept), is validated like a startup load on a temporary copy next to the file, and only then replaces it; it applies at once. `[pilot]` (bind, database, daemon URL, owners) and an agent's `command` stay file-only: the first need a restart, the second names a program to run.
- **Digest:** per project, since a chosen time.

## Security

- Only allowlisted senders can trigger anything; permissions are per command.
- Contact text is always data, never instructions; read-only jobs cannot write; write jobs are confined to a disposable worktree and only produce a PR.
- Agents never receive WhatsApp send tools.
- API keys only come from environment or `.env` (gitignored).
- Audit log of every LLM call, agent run, approval and send.
- Privacy: everything in a project with automation ≥ 1 is sent to the configured LLM provider. Projects with automation 0 send nothing until the owner asks.

## Phases

1. **Reset and skeleton** *(done on `pilot/phase-1`)*: triage and GPUI removed from the bridge (schema v10). New `crates/whatsrust-pilot` with `pilot.toml` loading and validation, a std-only HTTP/SSE client for the daemon, live ingest with reconnect and backoff, history backfill that also fills gaps after reconnects, group/DM names, and `pilot.db` (`messages`, `chats`, `meta`). Commands: `run`, `backfill`, `chats`, `check-config`. Hot reload of `pilot.toml` moves to phase 2, when there is something to reload.
2. **Triage** *(done on `pilot/phase-2`)*: schema v2 (`summaries` with history, `llm_usage`, `jid_aliases`, triage columns on `chats`). OpenAI-compatible client (ureq, JSON mode, one retry on 429/5xx). A background worker with per-chat debounce (capped at 5× for busy groups), catch-up at start, and retry with backoff. Project order: manual → config `chats` → WhatsApp labels → LLM, with the confidence threshold and a stored suggestion below it. Incremental or full summaries with open items and intent in one JSON call; transcript delimited as untrusted data; the self-chat is treated as notes to self. Daily token cap (and USD cap when prices are set). `pilot.toml` hot reload; LLM key from the environment or `.env`. CLI: `inbox`, `summary`, `triage`, `tag`, `usage`. Live-tested against Gemini: about 1–3k tokens and 10–40 s per chat.
3. **Web UI** *(done on `pilot/phase-3`)*: std-only HTTP server in the pilot (`web.rs`), plain HTML/JS/CSS embedded with `include_str!` (no build step). Inbox grouped by project with Unassigned, unread counts (schema v3 `last_seen_at`), intent badges, AI suggestions, search and a "needs attention" filter. Chat view with message history (paged), summary, open items, project selector (manual tag) and Re-triage. Read-only settings view showing config reload errors, and an LLM usage page. Live refresh over SSE driven by SQLite `data_version`. Security: loopback needs no token but checks `Host` (DNS rebinding); other binds need the `ui_token_env` token (bearer or HttpOnly cookie via `/?token=`); POSTs need `X-Pilot: 1` (CSRF); strict CSP with text-only rendering. `run` serves the UI; `ui` serves it alone.
4. **Drafts and commands** *(built on `pilot/phase-4`; sending and WhatsApp commands still need a live test)*: schema v4 (`drafts`, `commands`, `bot_messages`, `audit`). Automation 2 drafts a reply in the same triage call when intent is `needs_reply`, using the project `brief`; drafts on demand from the UI ("Help me answer", with an optional instruction) and `/draft`. Chat view composer with Approve & Send (confirm dialog; the only path that sends to a contact), Regenerate and Discard; sent messages are mirrored and audited. WhatsApp commands `/resume`, `/digest`, `/draft`, `/tag`, `/help`: owner always allowed, others per `[[senders]]`, unknown senders ignored silently; live messages under 10 minutes old only, each run once; replies only to the owner's self-chat, marked as bot messages so they are neither commands nor conversation. `/digest` is built from stored summaries without an LLM call.
5. **Ask jobs** *(built on `pilot/phase-5`)*: schema v5 (`jobs` as the queue, `job_events`), `agents.rs` adapters and `jobs.rs` runner (`[jobs]` config: `worktree_dir`, `max_concurrent` 2, `ask_timeout_secs` 600). Each job runs in a detached worktree of the project's committed `HEAD` under `worktree_dir` (outside every working copy; validated), removed afterwards; follow-ups (`/ask #<job> ...`, or Follow up in the UI) resume the agent session and reuse the same worktree path because Claude Code keys sessions by folder. Output contract `{"reply","notes"}`: `reply` becomes the chat's draft (source `agent:<id>`), never sent without Approve & Send; a CLI answer without that JSON fails the job (its text kept in notes) so narration never becomes a draft. Cancel (`/cancel`, UI) and timeout kill the process tree; jobs left running by a restart are marked failed. WhatsApp `/ask <project> <question>` (in a contact chat `/ask <question>` uses the chat's project and context), `/jobs`, `/cancel`; results go to the self-chat. Automation 3: triage queues an `/ask` when a contact's intent is `question_about_project` (one job per chat message). UI: Jobs page, job page with live progress, cancel and follow-up, "Ask the project agent" in the chat view.
   Verified flags (Claude Code 2.1.316, Codex 0.166.0, Antigravity 1.5.5): Claude `-p --output-format stream-json --verbose --permission-mode dontAsk --allowedTools Read,Grep,Glob --disallowedTools Bash,Edit,Write,NotebookEdit,WebFetch,WebSearch --strict-mcp-config [--resume id]`, prompt on stdin. Codex `exec [resume id] --json -c sandbox_mode="read-only" --skip-git-repo-check -o <file> -`, prompt on stdin (`exec resume` has no `--sandbox`). Antigravity `--output-format stream-json --print-timeout Ns [--conversation id] -p=<instruction>`: `-p` takes the prompt as its value and ignores stdin, and the stream-json input format is undocumented, so the prompt goes in `.pilot-task.md` in the worktree. Live results: Codex answered a code question in 41 s and resumed its session for a follow-up; cancel stopped a run in 11 s. Antigravity headless auto-denies `run_command` and then ends the turn, so `/ask` with agy usually fails; enabling `--dangerously-skip-permissions` was not adopted. Claude Code started from inside another Claude Code session inherits `CLAUDE_CODE_*`/`CLAUDECODE` variables that redirect its auth, so the adapter removes them.
   Changed from the plan: agents get the chat summary and last 20 messages in the prompt (as untrusted data) instead of the whatsrust MCP server, because the CLIs would otherwise also load the owner's MCP servers, which may include send tools; Claude runs with `--strict-mcp-config`.
6. **Fix jobs** *(built on `pilot/phase-6`)*: schema v6 (`branch`, `pr_url`, `test_status` on `jobs`), `fix.rs`, `jobs.fix_timeout_secs` (1800). A fix job runs `git fetch origin <base>`, then a worktree on a new branch `pilot/<job>-<slug>` from `origin/<base>` (`--no-track`, so nothing can default-push to the base). The agent runs with edit tools: Claude Code `dontAsk` with Read/Grep/Glob/Edit/Write/NotebookEdit plus `Bash(<test_command>)` when one is set (no web tools, `--strict-mcp-config`); Codex `sandbox_mode="workspace-write"` (edits in the worktree only, no network); Antigravity `--mode accept-edits --sandbox` (file tools only). After the run the pilot removes its own prompt files, checks that the worktree is still on the job's branch, and stops if nothing changed. Otherwise it runs `pr.test_command` (a script outside the worktree, stderr merged, at least 2 minutes), commits with the agent's `{"title","summary","notes"}` (a missing JSON only loses the title, since the diff is the result), pushes `HEAD:refs/heads/<branch>` and runs `gh pr create` (a draft when the tests fail). The PR body quotes the request in a code block and neutralizes `@` mentions. The worktree and local branch are removed afterwards; a restart cleans up both. Limits: one fix job per project at a time (the queue skips it while another runs), `max_concurrent` overall, timeout and cancel kill the process tree, and cancel before push leaves nothing on the remote. Fix jobs have no follow-ups. WhatsApp `/fix <project> <task>` (in a contact chat `/fix <task>` uses the chat as context); the sender needs `fix` and the project `pr.enabled`. UI: "Fix → PR" on the Jobs page and in the chat view (with a confirm), and branch, tests and PR link on the job page. Verified with a scripted agent in a unit test (commit and push to a local bare remote; base untouched; owner checkout untouched) and live with Codex 0.166 on a scratch repo: fixed a one-line bug in 64 s, committed and pushed its branch (`live_fix_with_a_real_agent`, `#[ignore]`, `PILOT_LIVE_AGENT=codex`). Live on this repository: job #8 added a unit test, tests passed, and the pilot opened vensauro/whatsrust#7 in 1m 21s. That run found two issues, both fixed: on a fork, `gh pr create` without `--repo` targets the parent repository, so the PR now always goes to the `origin` repository (`--repo` from its URL; no GitHub origin means no PR); and GitHub can briefly reject a PR for a branch pushed seconds earlier, so that error is retried.

7. **Hardening** *(built on `pilot/phase-7`)*: a WhatsApp message the pilot cannot send (command reply, job result, or Approve & Send in the UI) is written to the audit log as `send_failed` with its origin, the error and a preview, instead of only a log line. Audit page in the UI (filter by kind, paged, chat links, job and PR links) and a red count on its tab for failed sends in the last 24 hours. Failed or cancelled jobs can be retried from their page (same request, chat and notify target, the project's current agent). Jobs queued more than 10 minutes are flagged, with a hint that one long job holds the queue. `crates/whatsrust-pilot/README.md` covers setup, agents, commands, automation levels, how jobs run, the UI and security.

Each phase ends usable on its own: after phase 3 there is already a working summary inbox.

## Open questions

- Exact debounce and confidence defaults; tune after a week of real traffic.
- Whether summaries of group chats should split by topic. Starting with one project per chat; revisit if real groups mix projects.
- Frontend tooling: decided in phase 3 for plain HTML/JS/CSS embedded in the binary; revisit if the UI outgrows it.
- Whether to move to upstream wa-rs before phase 1, depending on the upgrade evaluation.
