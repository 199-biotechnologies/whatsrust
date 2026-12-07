//! `pilot.db`: the pilot's own SQLite store, separate from the bridge's `whatsapp.db`.
//!
//! Phase 1 holds a mirror of the conversation history and the chat list. Later phases add
//! summaries, drafts, jobs and the audit log through further migrations.

use std::path::Path;

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection};
#[cfg(test)]
use rusqlite::OptionalExtension;

const SCHEMA_VERSION: i64 = 1;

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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Live,
    Backfill,
}

impl Source {
    fn as_str(self) -> &'static str {
        match self {
            Source::Live => "live",
            Source::Backfill => "backfill",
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
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            bail!("pilot.db schema v{version} is newer than this binary supports (v{SCHEMA_VERSION})");
        }
        if version < 1 {
            conn.execute_batch(SCHEMA_V1)?;
        }
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        Ok(Self { conn })
    }

    /// Insert a message if it is new. Returns `true` when it was inserted.
    /// Also creates or advances the chat row.
    pub fn insert_message(&mut self, m: &Message, source: Source) -> Result<bool> {
        let tx = self.conn.transaction()?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE message_id = ?1)",
            params![m.message_id],
            |r| r.get(0),
        )?;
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
                                       media_path, timestamp, source, received_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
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
                ],
            )?;
            touch_chat(&tx, &m.chat_jid, None, m.timestamp, Some(&m.message_id))?;
        }
        tx.commit()?;
        Ok(!exists)
    }

    /// Apply an edit to a stored message. Returns `false` if the target is unknown.
    pub fn apply_edit(&mut self, target_id: &str, new_text: &str) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE messages SET text = ?2, edited = 1 WHERE message_id = ?1",
            params![target_id, new_text],
        )? > 0)
    }

    /// Mark a stored message as deleted for everyone. Returns `false` if the target is unknown.
    pub fn apply_revoke(&mut self, target_id: &str) -> Result<bool> {
        Ok(self
            .conn
            .execute("UPDATE messages SET revoked = 1 WHERE message_id = ?1", params![target_id])?
            > 0)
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
                        timestamp, edited, revoked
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
                        timestamp, edited, revoked, rowid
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
        let (messages, from_me) = self.conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(from_me), 0) FROM messages",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let chats = self
            .conn
            .query_row("SELECT COUNT(*) FROM chats WHERE last_message_at > 0", [], |r| r.get(0))?;
        Ok((messages, chats, from_me))
    }
}

/// Create the chat row if missing; advance `last_message_*` only when `ts` is newer;
/// set `name` when given.
fn touch_chat(
    conn: &Connection,
    chat_jid: &str,
    name: Option<&str>,
    ts: i64,
    message_id: Option<&str>,
) -> Result<()> {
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
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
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
}
