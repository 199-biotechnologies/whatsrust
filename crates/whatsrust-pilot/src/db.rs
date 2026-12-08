//! `pilot.db`: the pilot's own SQLite store, separate from the bridge's `whatsapp.db`.
//!
//! v1 mirrors the conversation history and the chat list. v2 adds triage state on chats,
//! versioned summaries, daily LLM usage and `@lid` ↔ phone aliases. Later phases add drafts,
//! jobs and the audit log through further migrations.

use std::path::Path;

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};

const SCHEMA_VERSION: i64 = 7;

const SCHEMA_V1: &str = "
CREATE TABLE IF NOT EXISTS messages (
    message_id   TEXT PRIMARY KEY,
    chat_jid     TEXT NOT NULL,
    sender_jid   TEXT NOT NULL,
    sender_name  TEXT,
    from_me      INTEGER NOT NULL DEFAULT 0,
    kind         TEXT NOT NULL,
    text         TEXT,
    media_path   TEXT,
    timestamp    INTEGER NOT NULL,
    edited       INTEGER NOT NULL DEFAULT 0,
    revoked      INTEGER NOT NULL DEFAULT 0,
    source       TEXT NOT NULL,            -- 'live' (SSE) or 'backfill' (/api/history)
    received_at  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_messages_chat_ts ON messages(chat_jid, timestamp);
CREATE INDEX IF NOT EXISTS idx_messages_ts ON messages(timestamp);

CREATE TABLE IF NOT EXISTS chats (
    chat_jid           TEXT PRIMARY KEY,
    name               TEXT,
    is_group           INTEGER NOT NULL DEFAULT 0,
    last_message_at    INTEGER NOT NULL DEFAULT 0,
    last_message_id    TEXT,
    project_id         TEXT,
    project_source     TEXT,               -- manual | config | label | ai
    project_confidence REAL,
    updated_at         INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_chats_last ON chats(last_message_at DESC);

CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
";

const SCHEMA_V4: &str = "
CREATE TABLE IF NOT EXISTS drafts (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    chat_jid         TEXT NOT NULL,
    reply_to         TEXT,                    -- message the draft answers, if any
    text             TEXT NOT NULL,
    source           TEXT NOT NULL,           -- llm (triage) | llm:ui | llm:command
    instruction      TEXT,                    -- what the owner asked for, if anything
    status           TEXT NOT NULL,           -- pending | sent | discarded | superseded
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL,
    sent_message_id  TEXT,
    sent_at          INTEGER
);
CREATE INDEX IF NOT EXISTS idx_drafts_chat ON drafts(chat_jid, id DESC);

-- WhatsApp commands seen, so each runs once even when its message is replayed.
CREATE TABLE IF NOT EXISTS commands (
    message_id  TEXT PRIMARY KEY,
    chat_jid    TEXT NOT NULL,
    sender_jid  TEXT NOT NULL,
    command     TEXT NOT NULL,
    args        TEXT NOT NULL,
    status      TEXT NOT NULL,                -- running | done | denied | error
    reply       TEXT,
    created_at  INTEGER NOT NULL
);

-- Messages the pilot itself sent as command replies: not conversation, never commands.
CREATE TABLE IF NOT EXISTS bot_messages (
    message_id  TEXT PRIMARY KEY,
    chat_jid    TEXT NOT NULL,
    created_at  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS audit (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    ts        INTEGER NOT NULL,
    kind      TEXT NOT NULL,                  -- send | send_failed | command | agent
    chat_jid  TEXT,
    detail    TEXT NOT NULL                   -- JSON
);
CREATE INDEX IF NOT EXISTS idx_audit_ts ON audit(ts DESC);
";

const SCHEMA_V5: &str = "
-- Agent jobs. Rows are the queue: the runner picks up `queued` jobs, oldest first.
CREATE TABLE IF NOT EXISTS jobs (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    kind             TEXT NOT NULL,           -- ask | fix
    project_id       TEXT NOT NULL,
    agent_id         TEXT NOT NULL,
    chat_jid         TEXT,                    -- chat the question is about; its reply becomes a draft there
    requested_by     TEXT NOT NULL,           -- ui | auto | whatsapp:<jid>
    notify_jid       TEXT,                    -- where the result is sent on WhatsApp (owner's self-chat)
    question         TEXT NOT NULL,
    parent_id        INTEGER,                 -- follow-up of this job (same agent session)
    thread_id        INTEGER,                 -- first job of the conversation with the agent
    session_id       TEXT,                    -- agent CLI session / thread / conversation id
    worktree         TEXT,
    status           TEXT NOT NULL,           -- queued | running | done | failed | cancelled
    cancel_requested INTEGER NOT NULL DEFAULT 0,
    reply            TEXT,                    -- answer for the person who asked
    notes            TEXT,                    -- private notes for the owner
    error            TEXT,
    draft_id         INTEGER,
    created_at       INTEGER NOT NULL,
    started_at       INTEGER,
    finished_at      INTEGER
);
CREATE INDEX IF NOT EXISTS idx_jobs_status ON jobs(status, id);
CREATE INDEX IF NOT EXISTS idx_jobs_chat ON jobs(chat_jid, id DESC);

-- Progress of a job: tool calls, text, process output, for the UI.
CREATE TABLE IF NOT EXISTS job_events (
    id      INTEGER PRIMARY KEY AUTOINCREMENT,
    job_id  INTEGER NOT NULL,
    ts      INTEGER NOT NULL,
    kind    TEXT NOT NULL,                    -- info | tool | text | stderr | error
    text    TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_job_events_job ON job_events(job_id, id);
";

const SCHEMA_V6: &str = "
-- Fix jobs: the branch the agent worked on, the pull request opened from it, the test result.
ALTER TABLE jobs ADD COLUMN branch TEXT;
ALTER TABLE jobs ADD COLUMN pr_url TEXT;
ALTER TABLE jobs ADD COLUMN test_status TEXT;   -- passed | failed | none
";

const SCHEMA_V7: &str = "
-- Whisper transcripts of audio messages, from the daemon.
ALTER TABLE messages ADD COLUMN transcript TEXT;
ALTER TABLE messages ADD COLUMN transcribed_at INTEGER;   -- wall clock when the transcript arrived
";

const SCHEMA_V3: &str = "
ALTER TABLE chats ADD COLUMN last_seen_at INTEGER NOT NULL DEFAULT 0;  -- newest message ts the owner viewed in the UI
-- Chats that existed before the UI start as read.
UPDATE chats SET last_seen_at = last_message_at;
";

const SCHEMA_V2: &str = "
ALTER TABLE chats ADD COLUMN suggested_project_id TEXT;   -- AI guess below the confidence threshold
ALTER TABLE chats ADD COLUMN suggested_confidence REAL;
ALTER TABLE chats ADD COLUMN intent TEXT;                 -- none | needs_reply | question_about_project | request_change
ALTER TABLE chats ADD COLUMN last_triaged_at INTEGER;     -- wall clock of the last triage
ALTER TABLE chats ADD COLUMN last_triaged_ts INTEGER;     -- newest message timestamp that triage saw

CREATE TABLE IF NOT EXISTS summaries (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    chat_jid            TEXT NOT NULL,
    full                INTEGER NOT NULL,        -- 1 = from scratch, 0 = incremental update
    last_message_id     TEXT,
    last_message_ts     INTEGER NOT NULL,
    covered             INTEGER NOT NULL,        -- messages given to the model for this version
    since_full          INTEGER NOT NULL,        -- messages folded in since the last full summary
    text                TEXT NOT NULL,
    open_items          TEXT NOT NULL DEFAULT '[]',  -- JSON array of {kind, text}
    intent              TEXT,
    model               TEXT NOT NULL,
    created_at          INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_summaries_chat ON summaries(chat_jid, id DESC);

CREATE TABLE IF NOT EXISTS llm_usage (
    day                 TEXT PRIMARY KEY,        -- UTC date, YYYY-MM-DD
    calls               INTEGER NOT NULL DEFAULT 0,
    prompt_tokens       INTEGER NOT NULL DEFAULT 0,
    completion_tokens   INTEGER NOT NULL DEFAULT 0,
    usd                 REAL NOT NULL DEFAULT 0
);

-- The same person seen as `<n>@lid` and as `<phone>@s.whatsapp.net`.
CREATE TABLE IF NOT EXISTS jid_aliases (
    alias       TEXT PRIMARY KEY,
    canonical   TEXT NOT NULL,
    learned_at  INTEGER NOT NULL
);
";

/// A message as the pilot stores it.
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub message_id: String,
    pub chat_jid: String,
    pub sender_jid: String,
    pub sender_name: Option<String>,
    pub from_me: bool,
    pub kind: String,
    pub text: Option<String>,
    pub media_path: Option<String>,
    pub timestamp: i64,
    /// Whisper transcript of an audio message, from the daemon.
    pub transcript: Option<String>,
}

impl Message {
    /// The message as the LLM sees it: the text (or the kind) plus the transcript of audio.
    pub fn prompt_text(&self) -> String {
        let base = self.text.as_deref().unwrap_or(match self.kind.as_str() {
            "text" => "",
            other => other,
        });
        match self.transcript.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
            Some(t) => format!("{base} (transcript: {t})"),
            None => base.to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Live,
    Backfill,
    /// Sent by the pilot through the daemon (approved drafts, command replies).
    Pilot,
}

impl Source {
    fn as_str(self) -> &'static str {
        match self {
            Source::Live => "live",
            Source::Backfill => "backfill",
            Source::Pilot => "pilot",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChatSummaryRow {
    pub chat_jid: String,
    pub name: Option<String>,
    pub is_group: bool,
    pub last_message_at: i64,
    pub message_count: i64,
    pub project_id: Option<String>,
}

pub struct Db {
    conn: Connection,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        Self::init(conn)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        // Setting journal_mode counts as a change for other connections' `data_version`
        // even when it is already WAL, which made every web request look like a write.
        let mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            conn.pragma_update(None, "journal_mode", "WAL")?;
        }
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            bail!("pilot.db schema v{version} is newer than this binary supports (v{SCHEMA_VERSION})");
        }
        if version < 1 {
            conn.execute_batch(SCHEMA_V1)?;
        }
        if version < 2 {
            conn.execute_batch(&format!("BEGIN; {SCHEMA_V2} PRAGMA user_version = 2; COMMIT;"))?;
        }
        if version < 3 {
            conn.execute_batch(&format!("BEGIN; {SCHEMA_V3} PRAGMA user_version = 3; COMMIT;"))?;
        }
        if version < 4 {
            conn.execute_batch(&format!("BEGIN; {SCHEMA_V4} PRAGMA user_version = 4; COMMIT;"))?;
        }
        if version < 5 {
            conn.execute_batch(&format!("BEGIN; {SCHEMA_V5} PRAGMA user_version = 5; COMMIT;"))?;
        }
        if version < 6 {
            conn.execute_batch(&format!("BEGIN; {SCHEMA_V6} PRAGMA user_version = 6; COMMIT;"))?;
        }
        if version < 7 {
            conn.execute_batch(&format!("BEGIN; {SCHEMA_V7} PRAGMA user_version = 7; COMMIT;"))?;
        }
        // Only when something changed: writing user_version is a commit that bumps every other
        // connection's `data_version`, which the web UI reads as "the database changed".
        if version != SCHEMA_VERSION {
            conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        Ok(Self { conn })
    }

    /// Insert a message if it is new. Returns `true` when it was inserted.
    /// Also creates or advances the chat row.
    pub fn insert_message(&mut self, m: &Message, source: Source) -> Result<bool> {
        let tx = self.conn.transaction()?;
        let exists: bool =
            tx.query_row("SELECT EXISTS(SELECT 1 FROM messages WHERE message_id = ?1)", params![m.message_id], |r| {
                r.get(0)
            })?;
        if exists {
            // Keep the first copy; only fill fields the first source did not have.
            tx.execute(
                "UPDATE messages SET
                     sender_name = COALESCE(sender_name, ?2),
                     media_path  = COALESCE(media_path, ?3)
                 WHERE message_id = ?1",
                params![m.message_id, m.sender_name, m.media_path],
            )?;
        } else {
            tx.execute(
                "INSERT INTO messages (message_id, chat_jid, sender_jid, sender_name, from_me, kind, text,
                                       media_path, timestamp, source, received_at, transcript, transcribed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, CASE WHEN ?12 IS NULL THEN NULL ELSE ?11 END)",
                params![
                    m.message_id,
                    m.chat_jid,
                    m.sender_jid,
                    m.sender_name,
                    m.from_me,
                    m.kind,
                    m.text,
                    m.media_path,
                    m.timestamp,
                    source.as_str(),
                    now_secs(),
                    m.transcript,
                ],
            )?;
            touch_chat(&tx, &m.chat_jid, None, m.timestamp, Some(&m.message_id))?;
        }
        tx.commit()?;
        Ok(!exists)
    }

    /// Store the transcript of an audio message. Returns the message's chat and timestamp
    /// when the transcript is new or changed, `None` when the message is unknown or already
    /// has it.
    pub fn apply_transcript(&mut self, message_id: &str, transcript: &str) -> Result<Option<(String, i64)>> {
        let transcript = transcript.trim();
        if transcript.is_empty() {
            return Ok(None);
        }
        let changed = self.conn.execute(
            "UPDATE messages SET transcript = ?2, transcribed_at = ?3
             WHERE message_id = ?1 AND transcript IS NOT ?2",
            params![message_id, transcript, now_secs()],
        )? > 0;
        if !changed {
            return Ok(None);
        }
        Ok(self
            .conn
            .query_row("SELECT chat_jid, timestamp FROM messages WHERE message_id = ?1", params![message_id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?)
    }

    /// Whether a transcript arrived after `since` (wall clock) for a message of the chat at or
    /// before `up_to_ts`, i.e. one an earlier summary saw without its transcript.
    pub fn transcribed_since(&self, chat_jid: &str, since: i64, up_to_ts: i64) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM messages
                           WHERE chat_jid = ?1 AND transcribed_at >= ?2 AND timestamp <= ?3)",
            params![chat_jid, since, up_to_ts],
            |r| r.get(0),
        )?)
    }

    /// Apply an edit to a stored message. Returns `false` if the target is unknown.
    pub fn apply_edit(&mut self, target_id: &str, new_text: &str) -> Result<bool> {
        Ok(self
            .conn
            .execute("UPDATE messages SET text = ?2, edited = 1 WHERE message_id = ?1", params![target_id, new_text])?
            > 0)
    }

    /// Mark a stored message as deleted for everyone. Returns `false` if the target is unknown.
    pub fn apply_revoke(&mut self, target_id: &str) -> Result<bool> {
        Ok(self.conn.execute("UPDATE messages SET revoked = 1 WHERE message_id = ?1", params![target_id])? > 0)
    }

    /// Set a chat's display name (creating the chat row if needed).
    pub fn set_chat_name(&mut self, chat_jid: &str, name: &str) -> Result<()> {
        touch_chat(&self.conn, chat_jid, Some(name), 0, None)
    }

    /// Newest message timestamp stored, if any.
    #[cfg(test)]
    pub fn newest_timestamp(&self) -> Result<Option<i64>> {
        Ok(self.conn.query_row("SELECT MAX(timestamp) FROM messages", [], |r| r.get(0))?)
    }

    /// A stored message with its `edited` and `revoked` flags.
    #[cfg(test)]
    pub fn message(&self, message_id: &str) -> Result<Option<(Message, bool, bool)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT message_id, chat_jid, sender_jid, sender_name, from_me, kind, text, media_path,
                        timestamp, edited, revoked, transcript
                 FROM messages WHERE message_id = ?1",
                params![message_id],
                |r| {
                    Ok((
                        Message {
                            message_id: r.get(0)?,
                            chat_jid: r.get(1)?,
                            sender_jid: r.get(2)?,
                            sender_name: r.get(3)?,
                            from_me: r.get(4)?,
                            kind: r.get(5)?,
                            text: r.get(6)?,
                            media_path: r.get(7)?,
                            transcript: r.get("transcript")?,
                            timestamp: r.get(8)?,
                        },
                        r.get(9)?,
                        r.get(10)?,
                    ))
                },
            )
            .optional()?)
    }

    /// The newest `limit` messages of a chat, oldest first, with `edited` and `revoked` flags.
    pub fn recent_messages(&self, chat_jid: &str, limit: usize) -> Result<Vec<(Message, bool, bool)>> {
        let mut stmt = self.conn.prepare(
            "SELECT * FROM (
                 SELECT message_id, chat_jid, sender_jid, sender_name, from_me, kind, text, media_path,
                        timestamp, edited, revoked, rowid, transcript
                 FROM messages WHERE chat_jid = ?1
                 ORDER BY timestamp DESC, rowid DESC LIMIT ?2
             ) ORDER BY timestamp ASC, rowid ASC",
        )?;
        let rows = stmt.query_map(params![chat_jid, limit as i64], |r| {
            Ok((
                Message {
                    message_id: r.get(0)?,
                    chat_jid: r.get(1)?,
                    sender_jid: r.get(2)?,
                    sender_name: r.get(3)?,
                    from_me: r.get(4)?,
                    kind: r.get(5)?,
                    text: r.get(6)?,
                    media_path: r.get(7)?,
                    transcript: r.get("transcript")?,
                    timestamp: r.get(8)?,
                },
                r.get(9)?,
                r.get(10)?,
            ))
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Chats ordered by latest activity, with message counts.
    pub fn list_chats(&self, limit: usize) -> Result<Vec<ChatSummaryRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT c.chat_jid, c.name, c.is_group, c.last_message_at, c.project_id,
                    (SELECT COUNT(*) FROM messages m WHERE m.chat_jid = c.chat_jid)
             FROM chats c
             WHERE c.last_message_at > 0
             ORDER BY c.last_message_at DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| {
            Ok(ChatSummaryRow {
                chat_jid: r.get(0)?,
                name: r.get(1)?,
                is_group: r.get(2)?,
                last_message_at: r.get(3)?,
                project_id: r.get(4)?,
                message_count: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// (messages, chats with messages, messages from the owner)
    pub fn counts(&self) -> Result<(i64, i64, i64)> {
        let (messages, from_me) =
            self.conn.query_row("SELECT COUNT(*), COALESCE(SUM(from_me), 0) FROM messages", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        let chats = self.conn.query_row("SELECT COUNT(*) FROM chats WHERE last_message_at > 0", [], |r| r.get(0))?;
        Ok((messages, chats, from_me))
    }

    // ---- triage state -------------------------------------------------------------------

    pub fn chat(&self, chat_jid: &str) -> Result<Option<ChatRow>> {
        Ok(self
            .conn
            .query_row(&format!("SELECT {CHAT_COLUMNS} FROM chats WHERE chat_jid = ?1"), params![chat_jid], chat_row)
            .optional()?)
    }

    /// Chats with activity after `since_ts`, newest first, with their latest summary.
    pub fn inbox(&self, since_ts: i64, limit: usize) -> Result<Vec<(ChatRow, Option<SummaryRow>)>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {CHAT_COLUMNS} FROM chats
             WHERE last_message_at > ?1 ORDER BY last_message_at DESC LIMIT ?2"
        ))?;
        let chats =
            stmt.query_map(params![since_ts, limit as i64], chat_row)?.collect::<std::result::Result<Vec<_>, _>>()?;
        chats
            .into_iter()
            .map(|c| {
                let s = self.latest_summary(&c.chat_jid)?;
                Ok((c, s))
            })
            .collect()
    }

    /// Chats active after `since_ts` that have messages triage has not seen yet.
    pub fn chats_to_triage(&self, since_ts: i64) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT chat_jid FROM chats
             WHERE last_message_at > ?1
               AND (last_triaged_ts IS NULL OR last_triaged_ts < last_message_at)
             ORDER BY last_message_at DESC",
        )?;
        let rows = stmt.query_map(params![since_ts], |r| r.get(0))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Set (or clear, with `None`) a chat's project. Clearing also clears the source, so the
    /// classifier may assign it again.
    pub fn set_project(
        &mut self,
        chat_jid: &str,
        project_id: Option<&str>,
        source: ProjectSource,
        confidence: Option<f64>,
    ) -> Result<()> {
        touch_chat(&self.conn, chat_jid, None, 0, None)?;
        let source = project_id.map(|_| source.as_str());
        self.conn.execute(
            "UPDATE chats SET project_id = ?2, project_source = ?3, project_confidence = ?4,
                              suggested_project_id = CASE WHEN ?2 IS NULL THEN suggested_project_id END,
                              suggested_confidence = CASE WHEN ?2 IS NULL THEN suggested_confidence END,
                              updated_at = ?5
             WHERE chat_jid = ?1",
            params![chat_jid, project_id, source, confidence, now_secs()],
        )?;
        Ok(())
    }

    /// Record the classifier's below-threshold guess.
    pub fn set_suggestion(&mut self, chat_jid: &str, project_id: Option<&str>, confidence: Option<f64>) -> Result<()> {
        self.conn.execute(
            "UPDATE chats SET suggested_project_id = ?2, suggested_confidence = ?3 WHERE chat_jid = ?1",
            params![chat_jid, project_id, confidence],
        )?;
        Ok(())
    }

    /// Mark a chat as triaged up to `last_ts`, with the detected intent (kept if `None`).
    pub fn finish_triage(&mut self, chat_jid: &str, intent: Option<&str>, last_ts: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE chats SET intent = COALESCE(?2, intent), last_triaged_at = ?3,
                              last_triaged_ts = MAX(COALESCE(last_triaged_ts, 0), ?4)
             WHERE chat_jid = ?1",
            params![chat_jid, intent, now_secs(), last_ts],
        )?;
        Ok(())
    }

    /// Messages of a chat newer than `after_ts`: the newest `limit` (oldest first) and the
    /// total count.
    pub fn messages_after(&self, chat_jid: &str, after_ts: i64, limit: usize) -> Result<(Vec<Message>, i64)> {
        let total: i64 = self.conn.query_row(
            &format!("SELECT COUNT(*) FROM messages WHERE chat_jid = ?1 AND timestamp > ?2 AND {NOT_CONVERSATION}"),
            params![chat_jid, after_ts],
            |r| r.get(0),
        )?;
        let mut stmt = self.conn.prepare(&format!(
            "SELECT * FROM (
                 SELECT message_id, chat_jid, sender_jid, sender_name, from_me, kind,
                        CASE WHEN revoked = 1 THEN '[deleted]' ELSE text END, media_path, timestamp, rowid,
                        CASE WHEN revoked = 1 THEN NULL ELSE transcript END AS transcript
                 FROM messages WHERE chat_jid = ?1 AND timestamp > ?2 AND {NOT_CONVERSATION}
                 ORDER BY timestamp DESC, rowid DESC LIMIT ?3
             ) ORDER BY timestamp ASC, rowid ASC"
        ))?;
        let rows = stmt.query_map(params![chat_jid, after_ts, limit as i64], message_row)?;
        Ok((rows.collect::<std::result::Result<_, _>>()?, total))
    }

    /// Display names for the senders of a chat: their latest push name in any chat, else the
    /// name of their DM chat.
    pub fn sender_names(&self, chat_jid: &str) -> Result<std::collections::HashMap<String, String>> {
        let mut stmt = self.conn.prepare(
            "SELECT s.sender_jid,
                    COALESCE((SELECT n.sender_name FROM messages n
                              WHERE n.sender_jid = s.sender_jid AND n.sender_name IS NOT NULL
                              ORDER BY n.timestamp DESC LIMIT 1),
                             (SELECT c.name FROM chats c WHERE c.chat_jid = s.sender_jid))
             FROM (SELECT DISTINCT sender_jid FROM messages WHERE chat_jid = ?1) s",
        )?;
        let rows =
            stmt.query_map(params![chat_jid], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))?;
        let mut names = std::collections::HashMap::new();
        for row in rows {
            if let (jid, Some(name)) = row? {
                names.insert(jid, name);
            }
        }
        Ok(names)
    }

    pub fn latest_summary(&self, chat_jid: &str) -> Result<Option<SummaryRow>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, chat_jid, full, last_message_id, last_message_ts, covered, since_full, text,
                        open_items, intent, model, created_at
                 FROM summaries WHERE chat_jid = ?1 ORDER BY id DESC LIMIT 1",
                params![chat_jid],
                |r| {
                    Ok(SummaryRow {
                        id: r.get(0)?,
                        chat_jid: r.get(1)?,
                        full: r.get(2)?,
                        last_message_id: r.get(3)?,
                        last_message_ts: r.get(4)?,
                        covered: r.get(5)?,
                        since_full: r.get(6)?,
                        text: r.get(7)?,
                        open_items: r.get(8)?,
                        intent: r.get(9)?,
                        model: r.get(10)?,
                        created_at: r.get(11)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn insert_summary(&mut self, s: &SummaryRow) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO summaries (chat_jid, full, last_message_id, last_message_ts, covered, since_full, text,
                                    open_items, intent, model, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                s.chat_jid,
                s.full,
                s.last_message_id,
                s.last_message_ts,
                s.covered,
                s.since_full,
                s.text,
                s.open_items,
                s.intent,
                s.model,
                now_secs()
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    // ---- web UI ------------------------------------------------------------------------

    /// Messages from others newer than what the owner last viewed.
    pub fn unread_count(&self, chat_jid: &str, last_seen_at: i64) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM messages WHERE chat_jid = ?1 AND timestamp > ?2 AND from_me = 0",
            params![chat_jid, last_seen_at],
            |r| r.get(0),
        )?)
    }

    /// Record that the owner viewed a chat up to `ts`.
    pub fn mark_seen(&mut self, chat_jid: &str, ts: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE chats SET last_seen_at = ?2 WHERE chat_jid = ?1 AND last_seen_at < ?2",
            params![chat_jid, ts],
        )?;
        Ok(())
    }

    /// Up to `limit` messages older than `before` (all when `None`), oldest first, with
    /// `edited` and `revoked` flags.
    pub fn messages_page(
        &self,
        chat_jid: &str,
        before: Option<i64>,
        limit: usize,
    ) -> Result<Vec<(Message, bool, bool)>> {
        let mut stmt = self.conn.prepare(
            "SELECT * FROM (
                 SELECT message_id, chat_jid, sender_jid, sender_name, from_me, kind, text, media_path,
                        timestamp, edited, revoked, rowid, transcript
                 FROM messages WHERE chat_jid = ?1 AND timestamp < ?2
                 ORDER BY timestamp DESC, rowid DESC LIMIT ?3
             ) ORDER BY timestamp ASC, rowid ASC",
        )?;
        let rows = stmt.query_map(params![chat_jid, before.unwrap_or(i64::MAX), limit as i64], |r| {
            Ok((message_row(r)?, r.get(9)?, r.get(10)?))
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn summary_count(&self, chat_jid: &str) -> Result<i64> {
        Ok(self
            .conn
            .query_row("SELECT COUNT(*) FROM summaries WHERE chat_jid = ?1", params![chat_jid], |r| r.get(0))?)
    }

    /// Changes whenever another connection commits (SQLite `PRAGMA data_version`).
    pub fn data_version(&self) -> Result<i64> {
        Ok(self.conn.query_row("PRAGMA data_version", [], |r| r.get(0))?)
    }

    // ---- agent jobs --------------------------------------------------------------------

    /// Queue a job. A follow-up (`parent`) inherits the parent's thread and session.
    pub fn insert_job(&mut self, j: &NewJob) -> Result<i64> {
        let (thread, session) = match j.parent_id {
            Some(p) => {
                let parent = self.job(p)?.with_context(|| format!("unknown job #{p}"))?;
                (Some(parent.thread_id.unwrap_or(parent.id)), parent.session_id)
            }
            None => (None, None),
        };
        self.conn.execute(
            "INSERT INTO jobs (kind, project_id, agent_id, chat_jid, requested_by, notify_jid, question,
                               parent_id, thread_id, session_id, status, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'queued', ?11)",
            params![
                j.kind,
                j.project_id,
                j.agent_id,
                j.chat_jid,
                j.requested_by,
                j.notify_jid,
                j.question,
                j.parent_id,
                thread,
                session,
                now_secs()
            ],
        )?;
        let id = self.conn.last_insert_rowid();
        if thread.is_none() {
            self.conn.execute("UPDATE jobs SET thread_id = id WHERE id = ?1", params![id])?;
        }
        Ok(id)
    }

    pub fn job(&self, id: i64) -> Result<Option<JobRow>> {
        Ok(self
            .conn
            .query_row(&format!("SELECT {JOB_COLUMNS} FROM jobs WHERE id = ?1"), params![id], job_row)
            .optional()?)
    }

    /// Newest jobs first; only those about `chat_jid` when given.
    pub fn jobs(&self, chat_jid: Option<&str>, limit: usize) -> Result<Vec<JobRow>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {JOB_COLUMNS} FROM jobs WHERE ?1 IS NULL OR chat_jid = ?1 ORDER BY id DESC LIMIT ?2"
        ))?;
        let rows = stmt.query_map(params![chat_jid, limit as i64], job_row)?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Claim the oldest queued job: it becomes `running`. A fix job waits while another fix job
    /// of the same project runs (one writer per project).
    pub fn claim_next_job(&mut self) -> Result<Option<JobRow>> {
        let tx = self.conn.transaction()?;
        let id: Option<i64> = tx
            .query_row(
                "SELECT id FROM jobs q WHERE status = 'queued'
                   AND NOT (kind = 'fix' AND EXISTS (SELECT 1 FROM jobs r WHERE r.status = 'running'
                            AND r.kind = 'fix' AND r.project_id = q.project_id))
                 ORDER BY id LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let Some(id) = id else { return Ok(None) };
        tx.execute("UPDATE jobs SET status = 'running', started_at = ?2 WHERE id = ?1", params![id, now_secs()])?;
        tx.commit()?;
        self.job(id)
    }

    /// Jobs left `running` by a pilot that stopped: mark them failed. Returns them.
    pub fn fail_interrupted_jobs(&mut self) -> Result<Vec<JobRow>> {
        let mut stmt = self.conn.prepare(&format!("SELECT {JOB_COLUMNS} FROM jobs WHERE status = 'running'"))?;
        let rows: Vec<JobRow> = stmt.query_map([], job_row)?.collect::<std::result::Result<_, _>>()?;
        drop(stmt);
        self.conn.execute(
            "UPDATE jobs SET status = 'failed', error = 'interrupted: the pilot stopped while the job ran',
                             finished_at = ?1 WHERE status = 'running'",
            params![now_secs()],
        )?;
        Ok(rows)
    }

    pub fn set_job_worktree(&mut self, id: i64, worktree: &str) -> Result<()> {
        self.conn.execute("UPDATE jobs SET worktree = ?2 WHERE id = ?1", params![id, worktree])?;
        Ok(())
    }

    pub fn set_job_branch(&mut self, id: i64, branch: &str) -> Result<()> {
        self.conn.execute("UPDATE jobs SET branch = ?2 WHERE id = ?1", params![id, branch])?;
        Ok(())
    }

    pub fn set_job_session(&mut self, id: i64, session: &str) -> Result<()> {
        self.conn
            .execute("UPDATE jobs SET session_id = ?2 WHERE id = ?1 AND session_id IS NOT ?2", params![id, session])?;
        Ok(())
    }

    /// Record the end of a job. `status`: done | failed | cancelled.
    pub fn finish_job(&mut self, id: i64, status: &str, out: &JobOutcome) -> Result<()> {
        self.conn.execute(
            "UPDATE jobs SET status = ?2, reply = ?3, notes = ?4, error = ?5, draft_id = ?6, finished_at = ?7,
                             pr_url = ?8, test_status = ?9
             WHERE id = ?1",
            params![id, status, out.reply, out.notes, out.error, out.draft_id, now_secs(), out.pr_url, out.test_status],
        )?;
        Ok(())
    }

    /// Ask a job to stop: a queued job is cancelled now, a running one by its runner.
    /// Returns `false` when the job is already finished or unknown.
    pub fn request_cancel(&mut self, id: i64) -> Result<bool> {
        let queued = self.conn.execute(
            "UPDATE jobs SET status = 'cancelled', error = 'cancelled before it started', finished_at = ?2
             WHERE id = ?1 AND status = 'queued'",
            params![id, now_secs()],
        )?;
        let running = self
            .conn
            .execute("UPDATE jobs SET cancel_requested = 1 WHERE id = ?1 AND status = 'running'", params![id])?;
        Ok(queued + running > 0)
    }

    pub fn cancel_requested(&self, id: i64) -> Result<bool> {
        Ok(self.conn.query_row("SELECT cancel_requested FROM jobs WHERE id = ?1", params![id], |r| r.get(0))?)
    }

    /// Whether a job about `chat_jid` is queued or running.
    pub fn active_job_for_chat(&self, chat_jid: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE chat_jid = ?1 AND status IN ('queued', 'running'))",
            params![chat_jid],
            |r| r.get(0),
        )?)
    }

    pub fn add_job_event(&mut self, job_id: i64, kind: &str, text: &str) -> Result<()> {
        let text: String = text.chars().take(4000).collect();
        self.conn.execute(
            "INSERT INTO job_events (job_id, ts, kind, text) VALUES (?1, ?2, ?3, ?4)",
            params![job_id, now_secs(), kind, text],
        )?;
        Ok(())
    }

    /// Events of a job with id greater than `after`, oldest first.
    pub fn job_events(&self, job_id: i64, after: i64, limit: usize) -> Result<Vec<JobEvent>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, ts, kind, text FROM job_events WHERE job_id = ?1 AND id > ?2 ORDER BY id LIMIT ?3")?;
        let rows = stmt.query_map(params![job_id, after, limit as i64], |r| {
            Ok(JobEvent { id: r.get(0)?, ts: r.get(1)?, kind: r.get(2)?, text: r.get(3)? })
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    // ---- drafts ------------------------------------------------------------------------

    /// Store a new pending draft; older pending drafts of the chat become `superseded`.
    pub fn insert_draft(
        &mut self,
        chat_jid: &str,
        reply_to: Option<&str>,
        text: &str,
        source: &str,
        instruction: Option<&str>,
    ) -> Result<i64> {
        let tx = self.conn.transaction()?;
        let now = now_secs();
        tx.execute(
            "UPDATE drafts SET status = 'superseded', updated_at = ?2 WHERE chat_jid = ?1 AND status = 'pending'",
            params![chat_jid, now],
        )?;
        tx.execute(
            "INSERT INTO drafts (chat_jid, reply_to, text, source, instruction, status, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6, ?6)",
            params![chat_jid, reply_to, text, source, instruction, now],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(id)
    }

    /// Retire the chat's pending drafts (the conversation moved on).
    pub fn supersede_drafts(&mut self, chat_jid: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE drafts SET status = 'superseded', updated_at = ?2 WHERE chat_jid = ?1 AND status = 'pending'",
            params![chat_jid, now_secs()],
        )?;
        Ok(())
    }

    pub fn draft(&self, id: i64) -> Result<Option<DraftRow>> {
        Ok(self
            .conn
            .query_row(&format!("SELECT {DRAFT_COLUMNS} FROM drafts WHERE id = ?1"), params![id], draft_row)
            .optional()?)
    }

    /// The chat's pending draft, if any.
    pub fn pending_draft(&self, chat_jid: &str) -> Result<Option<DraftRow>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {DRAFT_COLUMNS} FROM drafts WHERE chat_jid = ?1 AND status = 'pending' ORDER BY id DESC LIMIT 1"
                ),
                params![chat_jid],
                draft_row,
            )
            .optional()?)
    }

    pub fn discard_draft(&mut self, id: i64) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE drafts SET status = 'discarded', updated_at = ?2 WHERE id = ?1 AND status = 'pending'",
            params![id, now_secs()],
        )? > 0)
    }

    /// Mark a draft as sent with the text that was actually sent.
    pub fn mark_draft_sent(&mut self, id: i64, text: &str, message_id: &str) -> Result<()> {
        let now = now_secs();
        self.conn.execute(
            "UPDATE drafts SET status = 'sent', text = ?2, sent_message_id = ?3, sent_at = ?4, updated_at = ?4
             WHERE id = ?1",
            params![id, text, message_id, now],
        )?;
        Ok(())
    }

    // ---- commands, bot messages, audit --------------------------------------------------

    /// Record a command message. Returns `false` if it was seen before (never run twice).
    pub fn claim_command(
        &mut self,
        message_id: &str,
        chat_jid: &str,
        sender_jid: &str,
        command: &str,
        args: &str,
    ) -> Result<bool> {
        Ok(self.conn.execute(
            "INSERT OR IGNORE INTO commands (message_id, chat_jid, sender_jid, command, args, status, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'running', ?6)",
            params![message_id, chat_jid, sender_jid, command, args, now_secs()],
        )? > 0)
    }

    pub fn finish_command(&mut self, message_id: &str, status: &str, reply: Option<&str>) -> Result<()> {
        self.conn.execute(
            "UPDATE commands SET status = ?2, reply = ?3 WHERE message_id = ?1",
            params![message_id, status, reply],
        )?;
        Ok(())
    }

    pub fn is_bot_message(&self, message_id: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM bot_messages WHERE message_id = ?1)",
            params![message_id],
            |r| r.get(0),
        )?)
    }

    pub fn add_bot_message(&mut self, message_id: &str, chat_jid: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO bot_messages (message_id, chat_jid, created_at) VALUES (?1, ?2, ?3)",
            params![message_id, chat_jid, now_secs()],
        )?;
        Ok(())
    }

    pub fn audit(&mut self, kind: &str, chat_jid: Option<&str>, detail: &serde_json::Value) -> Result<()> {
        self.conn.execute(
            "INSERT INTO audit (ts, kind, chat_jid, detail) VALUES (?1, ?2, ?3, ?4)",
            params![now_secs(), kind, chat_jid, detail.to_string()],
        )?;
        Ok(())
    }

    /// Record a WhatsApp message the pilot could not send. `origin` says what sent it
    /// (`command`, `job`, `ui`) and `extra` carries its ids.
    pub fn audit_send_failure(
        &mut self,
        chat_jid: &str,
        origin: &str,
        error: &str,
        text: &str,
        extra: serde_json::Value,
    ) -> Result<()> {
        let preview: String = text.chars().take(200).collect();
        let mut detail = serde_json::json!({
            "origin": origin, "error": error, "preview": preview, "chars": text.chars().count(),
        });
        if let (Some(d), serde_json::Value::Object(extra)) = (detail.as_object_mut(), extra) {
            d.extend(extra);
        }
        self.audit("send_failed", Some(chat_jid), &detail)
    }

    /// Audit entries, newest first, optionally of one kind and older than `before` (an id).
    pub fn audit_entries(&self, kind: Option<&str>, before: Option<i64>, limit: usize) -> Result<Vec<AuditRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, ts, kind, chat_jid, detail FROM audit
             WHERE (?1 IS NULL OR kind = ?1) AND (?2 IS NULL OR id < ?2)
             ORDER BY id DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![kind, before, limit as i64], |r| {
            let detail: String = r.get(4)?;
            Ok(AuditRow {
                id: r.get(0)?,
                ts: r.get(1)?,
                kind: r.get(2)?,
                chat_jid: r.get(3)?,
                detail: serde_json::from_str(&detail).unwrap_or(serde_json::Value::String(detail)),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// How many entries each audit kind has.
    pub fn audit_kinds(&self) -> Result<Vec<(String, i64)>> {
        let mut stmt = self.conn.prepare("SELECT kind, COUNT(*) FROM audit GROUP BY kind ORDER BY kind")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Entries of `kind` recorded at or after `since` (unix seconds).
    pub fn count_audit_since(&self, kind: &str, since: i64) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM audit WHERE kind = ?1 AND ts >= ?2",
            params![kind, since],
            |r| r.get(0),
        )?)
    }

    /// Chats whose name contains `query` (case-insensitive) or whose JID contains it,
    /// most recently active first.
    pub fn find_chats(&self, query: &str, limit: usize) -> Result<Vec<ChatRow>> {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {CHAT_COLUMNS} FROM chats
             WHERE last_message_at > 0 AND (lower(COALESCE(name, '')) LIKE ?1 ESCAPE '\\' OR chat_jid LIKE ?1 ESCAPE '\\')
             ORDER BY last_message_at DESC LIMIT ?2"
        ))?;
        let pattern = format!("%{}%", q.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"));
        let rows = stmt.query_map(params![pattern, limit as i64], chat_row)?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    // ---- LLM usage ----------------------------------------------------------------------

    pub fn record_usage(&mut self, day: &str, prompt_tokens: u64, completion_tokens: u64, usd: f64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO llm_usage (day, calls, prompt_tokens, completion_tokens, usd) VALUES (?1, 1, ?2, ?3, ?4)
             ON CONFLICT(day) DO UPDATE SET calls = calls + 1,
                 prompt_tokens = prompt_tokens + excluded.prompt_tokens,
                 completion_tokens = completion_tokens + excluded.completion_tokens,
                 usd = usd + excluded.usd",
            params![day, prompt_tokens as i64, completion_tokens as i64, usd],
        )?;
        Ok(())
    }

    /// Usage for the most recent `days` days that have any, newest first.
    pub fn usage(&self, days: usize) -> Result<Vec<UsageRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT day, calls, prompt_tokens, completion_tokens, usd FROM llm_usage ORDER BY day DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![days as i64], |r| {
            Ok(UsageRow {
                day: r.get(0)?,
                calls: r.get(1)?,
                prompt_tokens: r.get(2)?,
                completion_tokens: r.get(3)?,
                usd: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn usage_on(&self, day: &str) -> Result<UsageRow> {
        Ok(self
            .conn
            .query_row(
                "SELECT day, calls, prompt_tokens, completion_tokens, usd FROM llm_usage WHERE day = ?1",
                params![day],
                |r| {
                    Ok(UsageRow {
                        day: r.get(0)?,
                        calls: r.get(1)?,
                        prompt_tokens: r.get(2)?,
                        completion_tokens: r.get(3)?,
                        usd: r.get(4)?,
                    })
                },
            )
            .optional()?
            .unwrap_or(UsageRow { day: day.to_string(), ..Default::default() }))
    }

    // ---- @lid ↔ phone aliases -----------------------------------------------------------

    /// The canonical JID for `jid` (the phone JID when an alias is known).
    pub fn canonical(&self, jid: &str) -> Result<String> {
        Ok(self
            .conn
            .query_row("SELECT canonical FROM jid_aliases WHERE alias = ?1", params![jid], |r| r.get(0))
            .optional()?
            .unwrap_or_else(|| jid.to_string()))
    }

    /// Learn that `alias` (an `@lid` JID) is the same user as `canonical` (a phone JID) and
    /// merge everything stored under the alias into the canonical JID. Returns `true` when
    /// the alias is new.
    pub fn add_alias(&mut self, alias: &str, canonical: &str) -> Result<bool> {
        if alias == canonical {
            return Ok(false);
        }
        let tx = self.conn.transaction()?;
        let added = tx.execute(
            "INSERT OR IGNORE INTO jid_aliases (alias, canonical, learned_at) VALUES (?1, ?2, ?3)",
            params![alias, canonical, now_secs()],
        )? > 0;
        if added {
            tx.execute("UPDATE messages SET chat_jid = ?2 WHERE chat_jid = ?1", params![alias, canonical])?;
            tx.execute("UPDATE messages SET sender_jid = ?2 WHERE sender_jid = ?1", params![alias, canonical])?;
            tx.execute("UPDATE summaries SET chat_jid = ?2 WHERE chat_jid = ?1", params![alias, canonical])?;
            tx.execute("UPDATE drafts SET chat_jid = ?2 WHERE chat_jid = ?1", params![alias, canonical])?;
            // Fold the alias chat into the canonical one; the canonical side wins where both
            // have a value. Triage runs again over the merged history.
            tx.execute(
                "INSERT INTO chats (chat_jid, name, is_group, last_message_at, last_message_id, project_id,
                                    project_source, project_confidence, intent, updated_at)
                 SELECT ?2, name, is_group, last_message_at, last_message_id, project_id, project_source,
                        project_confidence, intent, ?3
                 FROM chats WHERE chat_jid = ?1
                 ON CONFLICT(chat_jid) DO UPDATE SET
                     name = COALESCE(chats.name, excluded.name),
                     last_message_id = CASE WHEN excluded.last_message_at > chats.last_message_at
                                            THEN excluded.last_message_id ELSE chats.last_message_id END,
                     last_message_at = MAX(chats.last_message_at, excluded.last_message_at),
                     project_source = CASE WHEN chats.project_id IS NULL THEN excluded.project_source
                                           ELSE chats.project_source END,
                     project_confidence = CASE WHEN chats.project_id IS NULL THEN excluded.project_confidence
                                               ELSE chats.project_confidence END,
                     project_id = COALESCE(chats.project_id, excluded.project_id),
                     intent = COALESCE(chats.intent, excluded.intent),
                     last_triaged_ts = NULL,
                     updated_at = excluded.updated_at",
                params![alias, canonical, now_secs()],
            )?;
            tx.execute("DELETE FROM chats WHERE chat_jid = ?1", params![alias])?;
        }
        tx.commit()?;
        Ok(added)
    }
}

/// Where a chat's project came from. Manual beats everything; the classifier never
/// overwrites `Manual`, `Config` or `Label`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectSource {
    Manual,
    Config,
    Label,
    Ai,
}

impl ProjectSource {
    pub fn as_str(self) -> &'static str {
        match self {
            ProjectSource::Manual => "manual",
            ProjectSource::Config => "config",
            ProjectSource::Label => "label",
            ProjectSource::Ai => "ai",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChatRow {
    pub chat_jid: String,
    pub name: Option<String>,
    pub is_group: bool,
    pub last_message_at: i64,
    pub project_id: Option<String>,
    pub project_source: Option<String>,
    pub project_confidence: Option<f64>,
    pub suggested_project_id: Option<String>,
    pub suggested_confidence: Option<f64>,
    pub intent: Option<String>,
    pub last_triaged_at: Option<i64>,
    pub last_triaged_ts: Option<i64>,
    /// Newest message timestamp the owner has viewed in the UI.
    pub last_seen_at: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DraftRow {
    pub id: i64,
    pub chat_jid: String,
    pub reply_to: Option<String>,
    pub text: String,
    pub source: String,
    pub instruction: Option<String>,
    pub status: String,
    pub created_at: i64,
}

const DRAFT_COLUMNS: &str = "id, chat_jid, reply_to, text, source, instruction, status, created_at";

fn draft_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<DraftRow> {
    Ok(DraftRow {
        id: r.get(0)?,
        chat_jid: r.get(1)?,
        reply_to: r.get(2)?,
        text: r.get(3)?,
        source: r.get(4)?,
        instruction: r.get(5)?,
        status: r.get(6)?,
        created_at: r.get(7)?,
    })
}

/// A job to queue.
#[derive(Debug, Clone, Default)]
pub struct NewJob {
    pub kind: String,
    pub project_id: String,
    pub agent_id: String,
    pub chat_jid: Option<String>,
    pub requested_by: String,
    pub notify_jid: Option<String>,
    pub question: String,
    pub parent_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AuditRow {
    pub id: i64,
    pub ts: i64,
    pub kind: String,
    pub chat_jid: Option<String>,
    pub detail: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct JobRow {
    pub id: i64,
    pub kind: String,
    pub project_id: String,
    pub agent_id: String,
    pub chat_jid: Option<String>,
    pub requested_by: String,
    pub notify_jid: Option<String>,
    pub question: String,
    pub parent_id: Option<i64>,
    pub thread_id: Option<i64>,
    pub session_id: Option<String>,
    pub worktree: Option<String>,
    pub status: String,
    pub reply: Option<String>,
    pub notes: Option<String>,
    pub error: Option<String>,
    pub draft_id: Option<i64>,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub branch: Option<String>,
    pub pr_url: Option<String>,
    pub test_status: Option<String>,
}

/// How a job ended, for [`Db::finish_job`].
#[derive(Debug, Clone, Default)]
pub struct JobOutcome {
    pub reply: Option<String>,
    pub notes: Option<String>,
    pub error: Option<String>,
    pub draft_id: Option<i64>,
    pub pr_url: Option<String>,
    /// passed | failed | none (fix jobs).
    pub test_status: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct JobEvent {
    pub id: i64,
    pub ts: i64,
    pub kind: String,
    pub text: String,
}

const JOB_COLUMNS: &str = "id, kind, project_id, agent_id, chat_jid, requested_by, notify_jid, question, parent_id,
    thread_id, session_id, worktree, status, reply, notes, error, draft_id, created_at, started_at, finished_at,
    branch, pr_url, test_status";

fn job_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<JobRow> {
    Ok(JobRow {
        id: r.get(0)?,
        kind: r.get(1)?,
        project_id: r.get(2)?,
        agent_id: r.get(3)?,
        chat_jid: r.get(4)?,
        requested_by: r.get(5)?,
        notify_jid: r.get(6)?,
        question: r.get(7)?,
        parent_id: r.get(8)?,
        thread_id: r.get(9)?,
        session_id: r.get(10)?,
        worktree: r.get(11)?,
        status: r.get(12)?,
        reply: r.get(13)?,
        notes: r.get(14)?,
        error: r.get(15)?,
        draft_id: r.get(16)?,
        created_at: r.get(17)?,
        started_at: r.get(18)?,
        finished_at: r.get(19)?,
        branch: r.get(20)?,
        pr_url: r.get(21)?,
        test_status: r.get(22)?,
    })
}

/// SQL filter for `messages`: drop WhatsApp commands and the pilot's own replies, which are
/// not conversation.
const NOT_CONVERSATION: &str = "message_id NOT IN (SELECT message_id FROM bot_messages)
    AND message_id NOT IN (SELECT message_id FROM commands)";

const CHAT_COLUMNS: &str = "chat_jid, name, is_group, last_message_at, project_id, project_source,
    project_confidence, suggested_project_id, suggested_confidence, intent, last_triaged_at, last_triaged_ts, last_seen_at";

fn chat_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ChatRow> {
    Ok(ChatRow {
        chat_jid: r.get(0)?,
        name: r.get(1)?,
        is_group: r.get(2)?,
        last_message_at: r.get(3)?,
        project_id: r.get(4)?,
        project_source: r.get(5)?,
        project_confidence: r.get(6)?,
        suggested_project_id: r.get(7)?,
        suggested_confidence: r.get(8)?,
        intent: r.get(9)?,
        last_triaged_at: r.get(10)?,
        last_triaged_ts: r.get(11)?,
        last_seen_at: r.get(12)?,
    })
}

fn message_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Message> {
    Ok(Message {
        message_id: r.get(0)?,
        chat_jid: r.get(1)?,
        sender_jid: r.get(2)?,
        sender_name: r.get(3)?,
        from_me: r.get(4)?,
        kind: r.get(5)?,
        text: r.get(6)?,
        media_path: r.get(7)?,
        transcript: r.get("transcript")?,
        timestamp: r.get(8)?,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct SummaryRow {
    pub id: i64,
    pub chat_jid: String,
    pub full: bool,
    pub last_message_id: Option<String>,
    pub last_message_ts: i64,
    pub covered: i64,
    pub since_full: i64,
    pub text: String,
    /// JSON array of `{ "kind": "question" | "promise" | "deadline" | "todo", "text": "..." }`.
    pub open_items: String,
    pub intent: Option<String>,
    pub model: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageRow {
    pub day: String,
    pub calls: i64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub usd: f64,
}

/// Create the chat row if missing; advance `last_message_*` only when `ts` is newer;
/// set `name` when given.
fn touch_chat(conn: &Connection, chat_jid: &str, name: Option<&str>, ts: i64, message_id: Option<&str>) -> Result<()> {
    conn.execute(
        "INSERT INTO chats (chat_jid, name, is_group, last_message_at, last_message_id, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(chat_jid) DO UPDATE SET
             name = COALESCE(excluded.name, chats.name),
             last_message_id = CASE WHEN excluded.last_message_at > chats.last_message_at
                                    THEN excluded.last_message_id ELSE chats.last_message_id END,
             last_message_at = MAX(chats.last_message_at, excluded.last_message_at),
             updated_at = excluded.updated_at",
        params![chat_jid, name, chat_jid.ends_with("@g.us"), ts, message_id, now_secs()],
    )?;
    Ok(())
}

pub fn now_secs() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(id: &str, chat: &str, ts: i64) -> Message {
        Message {
            message_id: id.into(),
            chat_jid: chat.into(),
            sender_jid: "1@s.whatsapp.net".into(),
            sender_name: None,
            from_me: false,
            kind: "text".into(),
            text: Some(format!("hello {id}")),
            media_path: None,
            transcript: None,
            timestamp: ts,
        }
    }

    #[test]
    fn insert_is_idempotent_and_tracks_chats() {
        let mut db = Db::open_in_memory().unwrap();
        assert!(db.insert_message(&msg("A", "c1@s.whatsapp.net", 100), Source::Live).unwrap());
        assert!(!db.insert_message(&msg("A", "c1@s.whatsapp.net", 100), Source::Backfill).unwrap());
        db.insert_message(&msg("B", "c1@s.whatsapp.net", 50), Source::Backfill).unwrap();
        db.insert_message(&msg("C", "g1@g.us", 200), Source::Live).unwrap();

        let chats = db.list_chats(10).unwrap();
        assert_eq!(chats.len(), 2);
        assert_eq!(chats[0].chat_jid, "g1@g.us");
        assert!(chats[0].is_group);
        assert_eq!(chats[1].last_message_at, 100, "older backfill must not move last_message_at back");
        assert_eq!(chats[1].message_count, 2);
        assert_eq!(db.newest_timestamp().unwrap(), Some(200));
        assert_eq!(db.counts().unwrap(), (3, 2, 0));
    }

    #[test]
    fn edit_revoke_and_names() {
        let mut db = Db::open_in_memory().unwrap();
        db.insert_message(&msg("A", "c1@s.whatsapp.net", 100), Source::Live).unwrap();
        assert!(db.apply_edit("A", "fixed").unwrap());
        assert!(!db.apply_edit("missing", "x").unwrap());
        assert!(db.apply_revoke("A").unwrap());
        let (m, edited, revoked) = db.message("A").unwrap().unwrap();
        assert_eq!(m.text.as_deref(), Some("fixed"));
        assert!(edited && revoked);

        db.set_chat_name("c1@s.whatsapp.net", "Alice").unwrap();
        db.set_chat_name("new@g.us", "Team").unwrap();
        let chats = db.list_chats(10).unwrap();
        assert_eq!(chats.len(), 1, "a named chat with no messages is not listed");
        assert_eq!(chats[0].name.as_deref(), Some("Alice"));
    }

    #[test]
    fn alias_merges_lid_chat_into_phone_chat() {
        let mut db = Db::open_in_memory().unwrap();
        let mut a = msg("A", "77@lid", 100);
        a.sender_jid = "77@lid".into();
        db.insert_message(&a, Source::Backfill).unwrap();
        db.set_chat_name("77@lid", "Bob").unwrap();
        db.set_project("77@lid", Some("shop"), ProjectSource::Ai, Some(0.9)).unwrap();
        db.insert_message(&msg("B", "5511@s.whatsapp.net", 200), Source::Live).unwrap();
        db.finish_triage("5511@s.whatsapp.net", Some("none"), 200).unwrap();

        assert!(db.add_alias("77@lid", "5511@s.whatsapp.net").unwrap());
        assert!(!db.add_alias("77@lid", "5511@s.whatsapp.net").unwrap(), "second time is a no-op");
        assert_eq!(db.canonical("77@lid").unwrap(), "5511@s.whatsapp.net");
        assert_eq!(db.canonical("other@lid").unwrap(), "other@lid");

        assert!(db.chat("77@lid").unwrap().is_none());
        let c = db.chat("5511@s.whatsapp.net").unwrap().unwrap();
        assert_eq!(c.name.as_deref(), Some("Bob"));
        assert_eq!(c.project_id.as_deref(), Some("shop"));
        assert_eq!(c.last_message_at, 200);
        assert_eq!(c.last_triaged_ts, None, "merged chat is triaged again");
        let (m, _, _) = db.message("A").unwrap().unwrap();
        assert_eq!((m.chat_jid.as_str(), m.sender_jid.as_str()), ("5511@s.whatsapp.net", "5511@s.whatsapp.net"));
    }

    #[test]
    fn triage_state_summaries_and_usage() {
        let mut db = Db::open_in_memory().unwrap();
        db.insert_message(&msg("A", "c@s.whatsapp.net", 100), Source::Live).unwrap();
        db.insert_message(&msg("B", "c@s.whatsapp.net", 150), Source::Live).unwrap();
        db.apply_revoke("B").unwrap();
        assert_eq!(db.chats_to_triage(0).unwrap(), vec!["c@s.whatsapp.net".to_string()]);

        let (msgs, total) = db.messages_after("c@s.whatsapp.net", 100, 10).unwrap();
        assert_eq!(total, 1);
        assert_eq!(msgs[0].text.as_deref(), Some("[deleted]"));

        db.set_project("c@s.whatsapp.net", Some("p"), ProjectSource::Manual, None).unwrap();
        db.set_suggestion("c@s.whatsapp.net", Some("q"), Some(0.4)).unwrap();
        db.finish_triage("c@s.whatsapp.net", Some("needs_reply"), 150).unwrap();
        assert!(db.chats_to_triage(0).unwrap().is_empty());
        let c = db.chat("c@s.whatsapp.net").unwrap().unwrap();
        assert_eq!(c.project_source.as_deref(), Some("manual"));
        assert_eq!(c.intent.as_deref(), Some("needs_reply"));
        db.set_project("c@s.whatsapp.net", None, ProjectSource::Manual, None).unwrap();
        let c = db.chat("c@s.whatsapp.net").unwrap().unwrap();
        assert_eq!((c.project_id, c.project_source), (None, None));
        assert_eq!(c.suggested_project_id.as_deref(), Some("q"));

        let s = SummaryRow {
            id: 0,
            chat_jid: "c@s.whatsapp.net".into(),
            full: true,
            last_message_id: Some("B".into()),
            last_message_ts: 150,
            covered: 2,
            since_full: 0,
            text: "Talked.".into(),
            open_items: "[]".into(),
            intent: Some("needs_reply".into()),
            model: "m".into(),
            created_at: 0,
        };
        db.insert_summary(&s).unwrap();
        db.insert_summary(&SummaryRow { text: "Newer.".into(), ..s }).unwrap();
        assert_eq!(db.latest_summary("c@s.whatsapp.net").unwrap().unwrap().text, "Newer.");
        let inbox = db.inbox(0, 10).unwrap();
        assert_eq!(inbox.len(), 1);
        assert!(inbox[0].1.is_some());

        db.record_usage("2026-12-07", 100, 20, 0.01).unwrap();
        db.record_usage("2026-12-07", 50, 5, 0.0).unwrap();
        let u = db.usage_on("2026-12-07").unwrap();
        assert_eq!((u.calls, u.prompt_tokens, u.completion_tokens), (2, 150, 25));
        assert_eq!(db.usage_on("2026-12-08").unwrap().calls, 0);
    }

    #[test]
    fn sender_names_fall_back_to_dm_chat_name() {
        let mut db = Db::open_in_memory().unwrap();
        let mut m = msg("A", "g@g.us", 100);
        m.sender_jid = "5511@s.whatsapp.net".into();
        db.insert_message(&m, Source::Backfill).unwrap();
        assert!(db.sender_names("g@g.us").unwrap().is_empty());
        db.set_chat_name("5511@s.whatsapp.net", "Carol").unwrap();
        assert_eq!(db.sender_names("g@g.us").unwrap()["5511@s.whatsapp.net"], "Carol");
    }

    #[test]
    fn v1_database_migrates_to_v2() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA_V1).unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        conn.execute("INSERT INTO chats (chat_jid, last_message_at, updated_at) VALUES ('c@s.whatsapp.net', 5, 0)", [])
            .unwrap();
        let db = Db::init(conn).unwrap();
        assert_eq!(db.chat("c@s.whatsapp.net").unwrap().unwrap().intent, None);
        assert_eq!(db.chats_to_triage(0).unwrap().len(), 1);
    }
}

#[cfg(test)]
mod data_version_tests {
    use super::*;

    // The web UI treats a data_version change as "reload": reads must not move it.
    #[test]
    fn opening_and_noop_updates_do_not_look_like_writes() {
        let dir = std::env::temp_dir().join(format!("pilot-dv-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("p.db");
        let watcher = Db::open(&path).unwrap();
        let v = watcher.data_version().unwrap();
        let mut other = Db::open(&path).unwrap();
        other.mark_seen("nobody@s.whatsapp.net", 5).unwrap();
        assert_eq!(watcher.data_version().unwrap(), v, "open or no-op update bumped data_version");
        other.set_chat_name("1@s.whatsapp.net", "Ana").unwrap();
        assert_ne!(watcher.data_version().unwrap(), v, "real writes are still seen");
        drop((watcher, other));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
