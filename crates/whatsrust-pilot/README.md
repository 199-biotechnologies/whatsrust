# whatsrust-pilot

A companion service for the [whatsrust](../../README.md) WhatsApp bridge. It reads your chats
through the daemon's REST API and adds:

- **Triage**: each chat gets a project, a rolling summary, open items and an intent
  (needs reply, question, change request), using a cheap LLM (Gemini by default).
- **Drafts**: suggested replies you edit and approve in the web UI. Nothing goes to a
  contact without your *Approve & Send*.
- **WhatsApp commands**: `/resume`, `/digest`, `/ask`, `/fix`... sent from your own WhatsApp,
  answered in your own chat ("Message yourself").
- **Agent jobs**: `/ask` runs a coding agent read-only on a project and returns its answer;
  `/fix` lets it change the code on a new branch and opens a pull request.
- **Web UI** on `http://127.0.0.1:7280`: inbox by project, chat view, digest, jobs, LLM usage,
  audit log and settings.

The pilot is a separate binary with its own database (`pilot.db`). It talks to the daemon
only over HTTP and never links the bridge or wa-rs.

## Setup

1. Run the whatsrust daemon and link your phone (see the main README). The pilot expects
   its API on `http://127.0.0.1:7270`.
2. Copy the config and edit it:

   ```sh
   cp crates/whatsrust-pilot/pilot.example.toml pilot.toml
   ```

   At least set `pilot.owner_jids` to your own number (`<digits>@s.whatsapp.net`), and add a
   `[[projects]]` entry per project you want chats sorted into.
3. Put the LLM key in the environment or in a `.env` next to `pilot.toml`, under the name
   given by `llm.api_key_env` (default `GEMINI_API_KEY`). Any OpenAI-compatible endpoint
   works: set `llm.base_url` and `llm.model`.
4. Run it:

   ```sh
   cargo run -p whatsrust-pilot -- --config pilot.toml run
   ```

   It backfills `ingest.backfill_days` of history, follows the daemon's event stream,
   triages chats in the background and serves the UI on `pilot.bind`.

`pilot.toml` is reloaded when it changes; no restart needed. A config with errors is
ignored (the previous one stays in use) and the error shows in the UI.

### Agents (for `/ask` and `/fix`)

Agents are the vendors' own command-line tools, installed and logged in by you:

| kind     | tool                | notes                                                     |
|----------|---------------------|-----------------------------------------------------------|
| `claude` | Claude Code (`claude`) | recommended                                           |
| `codex`  | OpenAI Codex (`codex`) | recommended                                           |
| `agy`    | Antigravity (`agy`) | headless it cannot run commands; answers are often partial |
| `generic`| any command         | gets the prompt on stdin, answer read from stdout          |

Run each tool once in a terminal to log in. The pilot only starts the CLI; it never reads
or reuses its login. Then declare the agent and point a project at it:

```toml
[[agents]]
id = "claude"
kind = "claude"

[[projects]]
id = "shop"
name = "Shop"
workdir = "C:/code/shop"   # a git repository
agent = "claude"
pr = { enabled = true, base = "main", test_command = "npm test" }   # only for /fix
```

`/fix` also needs `git` with push access to `origin` and the GitHub CLI (`gh auth login`).

## Commands

Send them from your own WhatsApp, in any chat. Replies come to your own chat.

| command | what it does |
|---------|--------------|
| `/resume <chat>` | summary and open items of a chat (name or number); in a chat: `/resume` |
| `/digest [project\|unassigned] [24h\|3d]` | what happened, chats that need you first |
| `/draft <chat>: <instruction>` | draft a reply to approve in the UI; in a chat: `/draft <instruction>` |
| `/tag <chat> <project\|none>` | set a chat's project; in a chat: `/tag <project>` |
| `/ask <project> <question>` | read-only agent answer; in a chat the answer is also saved as a draft |
| `/ask #<job> <question>` | follow up on an answer |
| `/fix <project> <change>` | agent changes the code on a new branch and opens a PR |
| `/jobs`, `/cancel <job>` | recent jobs; stop one |
| `/help` | the list |

Other people can run commands only if they are listed in `[[senders]]` with the commands
they may use in `allow`. Messages from anyone else are never treated as commands.

The same actions (ask, fix, drafts, project tags, recap) are available in the web UI.

## Automation levels

Per project, `automation` sets how much happens without you asking:

| level | what runs automatically |
|-------|-------------------------|
| 0 | store messages only |
| 1 | summary, open items and project tag (default) |
| 2 | + a suggested reply draft when a chat needs one |
| 3 | + a read-only agent answer for project questions, saved as a draft |

Drafts are never sent automatically.

## How jobs run

- Every job runs in a throwaway `git worktree` under `jobs.worktree_dir`, never in your
  checkout. `/ask` worktrees are detached at `HEAD`; the agent has read-only access.
- `/fix` creates `pilot/<job>-<slug>` from `origin/<base>`, lets the agent edit it with
  access to the files and to `test_command` only, runs `test_command`, commits, pushes the
  branch and runs `gh pr create`. If the tests fail the PR is a draft. The pilot never
  pushes to the base branch and never merges.
- At most `jobs.max_concurrent` jobs run at once, and one `/fix` per project. A job waiting
  more than 10 minutes is flagged in the UI.
- A failed or cancelled job can be retried from its page; the copy uses the project's
  current agent.

## Web UI

`pilot.bind` defaults to `127.0.0.1:7280`. Without `pilot.ui_token_env` there is no login,
so the UI must stay on loopback. To listen on another address, set `pilot.ui_token_env` to
a variable holding a token and open the UI once with `/?token=<token>`; it then sets a
cookie. The UI rejects requests with a foreign
`Host` header (DNS rebinding) and POSTs without its own header (CSRF).

**Settings** edits projects, senders, agents and the `[llm]`, `[triage]` and `[jobs]`
sections, saving to `pilot.toml` with comments kept. A change is validated before it is
written. `[pilot]` and agent `command` lines can only be changed in the file.

**Audit** lists what the pilot did on your behalf: commands it ran, agent jobs, messages
it sent, and sends that failed. A red count on the *Audit* tab means WhatsApp messages
failed to send in the last 24 hours.

## Security notes

- Contact messages are untrusted text. Prompts mark them as such, and agents only run for
  you or allowlisted senders.
- `/ask` agents have read-only tools; `/fix` agents can edit files and run only the test
  command, inside the job's worktree. Web access is disabled for Claude.
- API keys come from the environment or `.env`, never from `pilot.toml`. The UI never shows
  them.
- `pilot.toml` and `pilot.db` hold your contacts and chat history: both are gitignored.

## CLI

```
whatsrust-pilot [--config <path>] <command>
  run | ui | backfill | chats [N] | messages <jid> [N] | inbox [N]
  summary <jid> | triage <jid> | tag <jid> <project|none> | usage [days] | check-config
```

`RUST_LOG=debug` gives verbose logs. Design notes: `docs/plans/2026-12-07-whatsrust-pilot-design.md`.
