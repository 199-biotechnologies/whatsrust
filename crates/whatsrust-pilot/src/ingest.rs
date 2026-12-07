//! Keep `pilot.db` in step with the whatsrust daemon.
//!
//! - **Live:** `/api/events` (SSE) `inbound` events become messages, edits and revokes.
//! - **Backfill:** on start, after every reconnect and every `resync_secs`, page back through `/api/history`
//!   over the last `backfill_days` and store what is missing: gaps while the stream was down and
//!   history the bridge adds without a live event (WhatsApp history sync).
//! - **Names:** DM names come from push names on live events; group names from `/api/groups`.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;
use tracing::{debug, info, warn};

use crate::config::{normalize_jid, Config};
use crate::db::{now_secs, Db, Message, Source};
use crate::http::{DaemonClient, SseEvent};

const HISTORY_PAGE: usize = 200;
const MAX_BACKFILL_PAGES: usize = 1000;

/// What one inbound event means for the store.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Store(Message),
    Edit { target_id: String, new_text: String },
    Revoke { target_id: String },
    Ignore,
}

/// The fields of the daemon's `inbound` SSE payload (`WhatsAppInbound`) that the pilot uses.
#[derive(Debug, Deserialize)]
struct InboundEvent {
    jid: String,
    id: String,
    content: Value,
    sender: String,
    #[serde(default)]
    push_name: String,
    timestamp: i64,
    #[serde(default)]
    is_from_me: bool,
}

/// A row of `/api/history` (`InboundRow` in the bridge).
#[derive(Debug, Deserialize)]
struct HistoryRow {
    chat_jid: String,
    sender_jid: String,
    message_id: String,
    content_kind: String,
    body_text: Option<String>,
    timestamp: i64,
    #[serde(default)]
    media_path: Option<String>,
}

fn str_field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn with_caption(label: String, caption: Option<&str>) -> String {
    match caption {
        Some(c) => format!("{label} {c}"),
        None => label,
    }
}

/// Map a live `inbound` event to a store action.
pub fn action_for_event(data: &str, cfg: &Config) -> Result<Action> {
    let ev: InboundEvent = serde_json::from_str(data).context("unexpected inbound event shape")?;
    let c = &ev.content;
    let ty = str_field(c, "type").unwrap_or("");
    let (kind, text): (&str, String) = match ty {
        "text" => ("text", str_field(c, "body").unwrap_or("").to_string()),
        "image" => ("image", with_caption("[image]".into(), str_field(c, "caption"))),
        "video" => ("video", with_caption("[video]".into(), str_field(c, "caption"))),
        "audio" => {
            let label = if c.get("is_voice").and_then(Value::as_bool).unwrap_or(false) { "voice" } else { "audio" };
            let text = match c.get("seconds").and_then(Value::as_u64) {
                Some(s) => format!("[{label} {s}s]"),
                None => format!("[{label}]"),
            };
            ("audio", text)
        }
        "document" => {
            let name = str_field(c, "filename").unwrap_or("file");
            ("document", with_caption(format!("[doc: {name}]"), str_field(c, "caption")))
        }
        "sticker" => ("sticker", with_caption("[sticker]".into(), str_field(c, "sticker_emoji"))),
        "location" => {
            let place = str_field(c, "name").or_else(|| str_field(c, "address"));
            ("location", with_caption("[location]".into(), place))
        }
        "contact" => ("contact", with_caption("[contact]".into(), str_field(c, "display_name"))),
        "poll_created" => {
            let question = str_field(c, "question").unwrap_or("");
            let options: Vec<&str> = c
                .get("options")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            ("poll", format!("[poll] {question} ({})", options.join(" / ")))
        }
        "edit" => {
            return Ok(match (str_field(c, "target_id"), c.get("new_text").and_then(Value::as_str)) {
                (Some(t), Some(n)) => Action::Edit { target_id: t.into(), new_text: n.into() },
                _ => Action::Ignore,
            })
        }
        "revoke" => {
            return Ok(match str_field(c, "target_id") {
                Some(t) => Action::Revoke { target_id: t.into() },
                None => Action::Ignore,
            })
        }
        // Reactions, poll votes and delivery receipts are not conversation content (yet).
        _ => return Ok(Action::Ignore),
    };

    let from_me = ev.is_from_me || cfg.is_owner(&ev.sender);
    Ok(Action::Store(Message {
        message_id: ev.id,
        chat_jid: normalize_jid(&ev.jid),
        sender_name: if from_me || ev.push_name.is_empty() { None } else { Some(ev.push_name) },
        sender_jid: normalize_jid(&ev.sender),
        from_me,
        kind: kind.to_string(),
        text: if text.is_empty() { None } else { Some(text) },
        media_path: None,
        timestamp: ev.timestamp,
    }))
}

/// Map a `/api/history` row to a message, or `None` for rows that are not conversation content.
fn message_from_history(row: HistoryRow, cfg: &Config) -> Option<Message> {
    match row.content_kind.as_str() {
        // Edits and revokes in history carry no target id; reactions etc. are not content.
        "edit" | "revoke" | "reaction" | "reaction-removed" | "poll-vote" | "delivery-receipt" => None,
        _ => Some(Message {
            from_me: cfg.is_owner(&row.sender_jid),
            message_id: row.message_id,
            chat_jid: normalize_jid(&row.chat_jid),
            sender_jid: normalize_jid(&row.sender_jid),
            sender_name: None,
            kind: row.content_kind,
            text: row.body_text.filter(|t| !t.is_empty()),
            media_path: row.media_path,
            timestamp: row.timestamp,
        }),
    }
}

pub struct Ingest {
    cfg: Config,
    client: DaemonClient,
    db: Db,
}

impl Ingest {
    pub fn new(cfg: Config, db: Db) -> Result<Self> {
        let client = DaemonClient::new(&cfg.pilot.whatsrust_url, cfg.whatsrust_token())?;
        Ok(Self { cfg, client, db })
    }

    pub fn db(&self) -> &Db {
        &self.db
    }

    /// Apply one SSE event. Returns `true` if it changed the store.
    pub fn handle_event(&mut self, ev: &SseEvent) -> Result<bool> {
        if ev.event != "inbound" {
            return Ok(false);
        }
        match action_for_event(&ev.data, &self.cfg)? {
            Action::Store(m) => {
                if let Some(name) = &m.sender_name {
                    if !m.chat_jid.ends_with("@g.us") {
                        self.db.set_chat_name(&m.chat_jid, name)?;
                    }
                }
                let new = self.db.insert_message(&m, Source::Live)?;
                if new {
                    debug!(chat = %m.chat_jid, kind = %m.kind, from_me = m.from_me, "message stored");
                }
                Ok(new)
            }
            Action::Edit { target_id, new_text } => self.db.apply_edit(&target_id, &new_text),
            Action::Revoke { target_id } => self.db.apply_revoke(&target_id),
            Action::Ignore => Ok(false),
        }
    }

    /// Page backwards through `/api/history` over the whole `backfill_days` window and store
    /// anything missing. Returns rows stored.
    ///
    /// The window is re-read every time (inserts are idempotent) because WhatsApp history sync
    /// can add *older* messages to the bridge after newer live ones were already stored, so
    /// "newest stored message" is not a safe stopping point.
    pub fn backfill(&mut self) -> Result<usize> {
        let floor = now_secs() - i64::from(self.cfg.ingest.backfill_days) * 86_400;
        let mut before: Option<i64> = None;
        let mut stored = 0usize;
        for _ in 0..MAX_BACKFILL_PAGES {
            let path = match before {
                Some(b) => format!("/api/history?limit={HISTORY_PAGE}&before={b}"),
                None => format!("/api/history?limit={HISTORY_PAGE}"),
            };
            let body = self.client.get_json(&path)?;
            let rows: Vec<HistoryRow> = serde_json::from_value(body.get("messages").cloned().unwrap_or(Value::Null))
                .context("unexpected /api/history shape")?;
            let page_len = rows.len();
            let Some(oldest) = rows.iter().map(|r| r.timestamp).min() else { break };
            for row in rows {
                if row.timestamp < floor {
                    continue;
                }
                if let Some(m) = message_from_history(row, &self.cfg) {
                    if self.db.insert_message(&m, Source::Backfill)? {
                        stored += 1;
                    }
                }
            }
            if page_len < HISTORY_PAGE || oldest < floor {
                break;
            }
            // `before` is exclusive and the daemon orders by timestamp only, so step back to
            // `oldest + 1` to re-read messages sharing the boundary second; if a whole page sits
            // on one second, move past it instead of looping.
            let next = if before == Some(oldest + 1) { oldest } else { oldest + 1 };
            before = Some(next);
        }
        Ok(stored)
    }

    /// Refresh group names from `/api/groups`.
    pub fn refresh_group_names(&mut self) -> Result<usize> {
        let body = self.client.get_json("/api/groups")?;
        let mut n = 0;
        for g in body.get("groups").and_then(Value::as_array).into_iter().flatten() {
            if let (Some(jid), Some(subject)) = (str_field(g, "jid"), str_field(g, "subject")) {
                self.db.set_chat_name(jid, subject)?;
                n += 1;
            }
        }
        Ok(n)
    }

    /// Run forever: backfill, then follow the event stream; on any failure wait and start over.
    pub fn run(&mut self) -> ! {
        let idle = Duration::from_secs(self.cfg.ingest.stream_idle_secs.max(35));
        let mut backoff = Duration::from_secs(1);
        loop {
            match self.backfill() {
                Ok(n) => info!(stored = n, "backfill done"),
                Err(e) => warn!(error = %format!("{e:#}"), "backfill failed"),
            }
            if let Err(e) = self.refresh_group_names() {
                warn!(error = %format!("{e:#}"), "could not refresh group names");
            }

            let client = self.client.clone();
            let mut received = 0usize;
            let resync_every = Duration::from_secs(self.cfg.ingest.resync_secs.max(60));
            let mut last_sync = Instant::now();
            info!(url = %self.cfg.pilot.whatsrust_url, "following daemon event stream");
            let result = client.stream_events(idle, |ev| {
                received += 1;
                if let Err(e) = self.handle_event(&ev) {
                    warn!(error = %format!("{e:#}"), event = %ev.event, "failed to apply event");
                }
                // Heartbeats arrive every 30s, so this runs on schedule even in quiet periods.
                // It picks up history the bridge stores without announcing (history sync).
                if last_sync.elapsed() >= resync_every {
                    last_sync = Instant::now();
                    match self.backfill() {
                        Ok(0) => debug!("periodic resync: nothing new"),
                        Ok(n) => info!(stored = n, "periodic resync stored history"),
                        Err(e) => warn!(error = %format!("{e:#}"), "periodic resync failed"),
                    }
                    if let Err(e) = self.refresh_group_names() {
                        debug!(error = %format!("{e:#}"), "could not refresh group names");
                    }
                }
            });
            if received > 0 {
                backoff = Duration::from_secs(1);
            }
            if let Err(e) = result {
                warn!(error = %format!("{e:#}"), retry_in_secs = backoff.as_secs(), "event stream ended");
            }
            std::thread::sleep(backoff);
            backoff = (backoff * 2).min(Duration::from_secs(30));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        Config::parse("[pilot]\nowner_jids = [\"5577991229001@s.whatsapp.net\"]").unwrap()
    }

    fn event(content: &str, sender: &str, is_from_me: bool) -> String {
        format!(
            r#"{{"sequence":1,"bridge_id":"b","jid":"5511@s.whatsapp.net","id":"M1","content":{content},
               "sender":"{sender}","sender_raw":"x@lid","push_name":"Alice","timestamp":1700000000,
               "reply_to":null,"is_from_me":{is_from_me},"is_group":false,"mentions":[],
               "ephemeral_expiration":null,"flags":{{}}}}"#
        )
    }

    #[test]
    fn text_event_becomes_message() {
        let a = action_for_event(&event(r#"{"type":"text","body":"hi","link_preview":null}"#, "5511@s.whatsapp.net", false), &cfg()).unwrap();
        let Action::Store(m) = a else { panic!("{a:?}") };
        assert_eq!(m.text.as_deref(), Some("hi"));
        assert_eq!(m.sender_name.as_deref(), Some("Alice"));
        assert!(!m.from_me);
    }

    #[test]
    fn own_messages_are_from_me_without_push_name() {
        let a = action_for_event(&event(r#"{"type":"text","body":"yo"}"#, "5577991229001@s.whatsapp.net", false), &cfg()).unwrap();
        let Action::Store(m) = a else { panic!() };
        assert!(m.from_me, "owner JID marks from_me even if the flag is false");
        assert_eq!(m.sender_name, None);
    }

    #[test]
    fn media_edit_revoke_and_ignored_kinds() {
        let c = cfg();
        let Action::Store(m) = action_for_event(&event(r#"{"type":"audio","mime":"audio/ogg","seconds":12,"is_voice":true}"#, "1@s.whatsapp.net", false), &c).unwrap() else { panic!() };
        assert_eq!((m.kind.as_str(), m.text.as_deref()), ("audio", Some("[voice 12s]")));
        let Action::Store(m) = action_for_event(&event(r#"{"type":"image","mime":"image/jpeg","caption":"look"}"#, "1@s.whatsapp.net", false), &c).unwrap() else { panic!() };
        assert_eq!(m.text.as_deref(), Some("[image] look"));
        assert_eq!(
            action_for_event(&event(r#"{"type":"edit","target_id":"M0","new_text":"fixed","mentions":[]}"#, "1@s.whatsapp.net", false), &c).unwrap(),
            Action::Edit { target_id: "M0".into(), new_text: "fixed".into() }
        );
        assert_eq!(
            action_for_event(&event(r#"{"type":"revoke","target_id":"M0"}"#, "1@s.whatsapp.net", false), &c).unwrap(),
            Action::Revoke { target_id: "M0".into() }
        );
        assert_eq!(
            action_for_event(&event(r#"{"type":"reaction_added","target_id":"M0","emoji":"👍"}"#, "1@s.whatsapp.net", false), &c).unwrap(),
            Action::Ignore
        );
    }

    #[test]
    fn history_rows_skip_non_content() {
        let c = cfg();
        let row = |kind: &str| HistoryRow {
            chat_jid: "g@g.us".into(),
            sender_jid: "5577991229001@s.whatsapp.net".into(),
            message_id: "H1".into(),
            content_kind: kind.into(),
            body_text: Some("x".into()),
            timestamp: 1,
            media_path: None,
        };
        assert!(message_from_history(row("reaction"), &c).is_none());
        assert!(message_from_history(row("edit"), &c).is_none());
        let m = message_from_history(row("text"), &c).unwrap();
        assert!(m.from_me);
    }

    #[test]
    fn handle_event_applies_edits() {
        let mut ingest = Ingest::new(cfg(), Db::open_in_memory().unwrap()).unwrap();
        let ev = |data: String| SseEvent { event: "inbound".into(), id: None, data };
        assert!(ingest.handle_event(&ev(event(r#"{"type":"text","body":"helo"}"#, "1@s.whatsapp.net", false))).unwrap());
        let mut edit = event(r#"{"type":"edit","target_id":"M1","new_text":"hello","mentions":[]}"#, "1@s.whatsapp.net", false);
        edit = edit.replace("\"id\":\"M1\"", "\"id\":\"M2\"");
        assert!(ingest.handle_event(&ev(edit)).unwrap());
        let (m, edited, _) = ingest.db().message("M1").unwrap().unwrap();
        assert_eq!(m.text.as_deref(), Some("hello"));
        assert!(edited);
        let chats = ingest.db().list_chats(5).unwrap();
        assert_eq!(chats[0].name.as_deref(), Some("Alice"));
        assert!(!ingest.handle_event(&SseEvent { event: "heartbeat".into(), id: None, data: "{}".into() }).unwrap());
    }
}
