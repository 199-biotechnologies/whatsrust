//! Keep `pilot.db` in step with the whatsrust daemon.
//!
//! - **Live:** `/api/events` (SSE) `inbound` events become messages, edits and revokes.
//! - **Backfill:** on start, after every reconnect and every `resync_secs`, page back through `/api/history`
//!   over the last `backfill_days` and store what is missing: gaps while the stream was down and
//!   history the bridge adds without a live event (WhatsApp history sync).
//! - **Names:** DM names come from push names on live events; group names from `/api/groups`.

use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;
use tracing::{debug, info, warn};

use crate::commands::CommandMsg;
use crate::config::{bare_jid, normalize_jid, Config, ConfigHandle};
use crate::db::{now_secs, Db, Message, Source};
use crate::http::{DaemonClient, SseEvent};

const HISTORY_PAGE: usize = 200;
const MAX_BACKFILL_PAGES: usize = 1000;

/// What one inbound event means for the store.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// A message, plus an `@lid` → phone alias learned from it, if any.
    Store(Message, Option<(String, String)>),
    Edit {
        target_id: String,
        new_text: String,
    },
    Revoke {
        target_id: String,
    },
    Ignore,
}

/// The fields of the daemon's `inbound` SSE payload (`WhatsAppInbound`) that the pilot uses.
#[derive(Debug, Deserialize)]
struct InboundEvent {
    jid: String,
    id: String,
    content: Value,
    sender: String,
    /// The sender as WhatsApp addressed it, often `<n>@lid` while `sender` is the phone number.
    #[serde(default)]
    sender_raw: String,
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
    /// Whisper transcript of an audio message, once the daemon has it.
    #[serde(default)]
    transcript: Option<String>,
}

/// The daemon's `transcription` SSE payload (`TranscriptionEvent`).
#[derive(Debug, Deserialize)]
struct TranscriptionEvent {
    message_id: String,
    text: String,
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
    let alias = lid_alias(&ev.sender_raw, &ev.sender);
    let msg = Message {
        message_id: ev.id,
        chat_jid: normalize_jid(&ev.jid),
        sender_name: if from_me || ev.push_name.is_empty() { None } else { Some(ev.push_name) },
        sender_jid: normalize_jid(&ev.sender),
        from_me,
        kind: kind.to_string(),
        text: if text.is_empty() { None } else { Some(text) },
        media_path: None,
        transcript: None,
        timestamp: ev.timestamp,
    };
    Ok(Action::Store(msg, alias))
}

/// `(lid, phone)` when the raw sender is an `@lid` JID and the resolved sender a phone JID.
fn lid_alias(raw: &str, resolved: &str) -> Option<(String, String)> {
    let (raw, resolved) = (bare_jid(raw), bare_jid(resolved));
    (raw.ends_with("@lid") && resolved.ends_with("@s.whatsapp.net")).then_some((raw, resolved))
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
            transcript: row.transcript.filter(|t| !t.trim().is_empty()),
            timestamp: row.timestamp,
        }),
    }
}

pub struct Ingest {
    cfg: ConfigHandle,
    client: DaemonClient,
    db: Db,
    /// Chats with new messages go here for triage.
    notify: Option<Sender<String>>,
    /// Live messages that look like `/commands` go here.
    commands: Option<Sender<CommandMsg>>,
}

impl Ingest {
    pub fn new(cfg: ConfigHandle, db: Db) -> Result<Self> {
        let client = {
            let c = cfg.current();
            DaemonClient::new(&c.pilot.whatsrust_url, c.whatsrust_token())?
        };
        Ok(Self { cfg, client, db, notify: None, commands: None })
    }

    /// Pass live `/command` messages to the commands worker.
    pub fn with_commands(mut self, commands: Sender<CommandMsg>) -> Self {
        self.commands = Some(commands);
        self
    }

    /// Report chats with new messages to the triage worker.
    pub fn with_notify(mut self, notify: Sender<String>) -> Self {
        self.notify = Some(notify);
        self
    }

    pub fn db(&self) -> &Db {
        &self.db
    }

    /// Map a message's JIDs to their canonical (phone) form and re-check from-me.
    fn canonicalize(&self, m: &mut Message, cfg: &Config) -> Result<()> {
        m.chat_jid = self.db.canonical(&m.chat_jid)?;
        m.sender_jid = self.db.canonical(&bare_jid(&m.sender_jid))?;
        if !m.from_me && cfg.is_owner(&m.sender_jid) {
            m.from_me = true;
            m.sender_name = None;
        }
        Ok(())
    }

    /// Store a message; on insert, tell triage about recent ones.
    fn store(&mut self, m: &Message, source: Source, cfg: &Config) -> Result<bool> {
        let new = self.db.insert_message(m, source)?;
        if new {
            debug!(chat = %m.chat_jid, kind = %m.kind, from_me = m.from_me, ?source, "message stored");
            self.notify_chat(&m.chat_jid, m.timestamp, cfg);
        } else if let Some(t) = &m.transcript {
            // Backfill brought the transcript of an audio stored earlier without it.
            self.apply_transcript(&m.message_id, t, cfg)?;
        }
        Ok(new)
    }

    /// Store an audio message's transcript; if it changed, triage the chat again.
    fn apply_transcript(&mut self, message_id: &str, text: &str, cfg: &Config) -> Result<bool> {
        match self.db.apply_transcript(message_id, text)? {
            Some((chat, ts)) => {
                debug!(chat = %chat, message_id, "transcript stored");
                self.notify_chat(&chat, ts, cfg);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn notify_chat(&self, chat_jid: &str, ts: i64, cfg: &Config) {
        let recent = ts >= now_secs() - cfg.triage.max_age_hours as i64 * 3600;
        if let (Some(tx), true) = (&self.notify, recent) {
            let _ = tx.send(chat_jid.to_string());
        }
    }

    /// Learn an `@lid` → phone alias, merging what was stored under the `@lid` JID.
    fn learn_alias(&mut self, lid: &str, phone: &str, cfg: &Config) -> Result<()> {
        if self.db.add_alias(lid, phone)? {
            info!(lid, phone, "learned @lid alias; merged its chat into the phone chat");
            self.notify_chat(phone, now_secs(), cfg);
        }
        Ok(())
    }

    /// Apply one SSE event. Returns `true` if it changed the store.
    pub fn handle_event(&mut self, ev: &SseEvent) -> Result<bool> {
        let cfg = self.cfg.current();
        if ev.event == "transcription" {
            let t: TranscriptionEvent =
                serde_json::from_str(&ev.data).context("unexpected transcription event shape")?;
            return self.apply_transcript(&t.message_id, &t.text, &cfg);
        }
        if ev.event != "inbound" {
            return Ok(false);
        }
        match action_for_event(&ev.data, &cfg)? {
            Action::Store(mut m, alias) => {
                if let Some((lid, phone)) = alias {
                    self.learn_alias(&lid, &phone, &cfg)?;
                }
                self.canonicalize(&mut m, &cfg)?;
                if let Some(name) = &m.sender_name {
                    if !m.chat_jid.ends_with("@g.us") {
                        self.db.set_chat_name(&m.chat_jid, name)?;
                    }
                }
                let new = self.store(&m, Source::Live, &cfg)?;
                // Commands only from live messages: backfill must never re-run them.
                if let (true, Some(tx)) = (new, &self.commands) {
                    if let Some(cmd) = CommandMsg::from_message(&m) {
                        let _ = tx.send(cmd);
                    }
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
        let cfg = self.cfg.current();
        let floor = now_secs() - i64::from(cfg.ingest.backfill_days) * 86_400;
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
                if let Some(mut m) = message_from_history(row, &cfg) {
                    self.canonicalize(&mut m, &cfg)?;
                    if self.store(&m, Source::Backfill, &cfg)? {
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
        let idle = Duration::from_secs(self.cfg.current().ingest.stream_idle_secs.max(35));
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
            let resync_every = Duration::from_secs(self.cfg.current().ingest.resync_secs.max(60));
            let mut last_sync = Instant::now();
            info!(url = %self.cfg.current().pilot.whatsrust_url, "following daemon event stream");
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
        let a = action_for_event(
            &event(r#"{"type":"text","body":"hi","link_preview":null}"#, "5511@s.whatsapp.net", false),
            &cfg(),
        )
        .unwrap();
        let Action::Store(m, _) = a else { panic!("{a:?}") };
        assert_eq!(m.text.as_deref(), Some("hi"));
        assert_eq!(m.sender_name.as_deref(), Some("Alice"));
        assert!(!m.from_me);
    }

    #[test]
    fn own_messages_are_from_me_without_push_name() {
        let a =
            action_for_event(&event(r#"{"type":"text","body":"yo"}"#, "5577991229001@s.whatsapp.net", false), &cfg())
                .unwrap();
        let Action::Store(m, _) = a else { panic!() };
        assert!(m.from_me, "owner JID marks from_me even if the flag is false");
        assert_eq!(m.sender_name, None);
    }

    #[test]
    fn media_edit_revoke_and_ignored_kinds() {
        let c = cfg();
        let Action::Store(m, _) = action_for_event(
            &event(r#"{"type":"audio","mime":"audio/ogg","seconds":12,"is_voice":true}"#, "1@s.whatsapp.net", false),
            &c,
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!((m.kind.as_str(), m.text.as_deref()), ("audio", Some("[voice 12s]")));
        let Action::Store(m, _) = action_for_event(
            &event(r#"{"type":"image","mime":"image/jpeg","caption":"look"}"#, "1@s.whatsapp.net", false),
            &c,
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(m.text.as_deref(), Some("[image] look"));
        assert_eq!(
            action_for_event(
                &event(
                    r#"{"type":"edit","target_id":"M0","new_text":"fixed","mentions":[]}"#,
                    "1@s.whatsapp.net",
                    false
                ),
                &c
            )
            .unwrap(),
            Action::Edit { target_id: "M0".into(), new_text: "fixed".into() }
        );
        assert_eq!(
            action_for_event(&event(r#"{"type":"revoke","target_id":"M0"}"#, "1@s.whatsapp.net", false), &c).unwrap(),
            Action::Revoke { target_id: "M0".into() }
        );
        assert_eq!(
            action_for_event(
                &event(r#"{"type":"reaction_added","target_id":"M0","emoji":"👍"}"#, "1@s.whatsapp.net", false),
                &c
            )
            .unwrap(),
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
            transcript: None,
        };
        assert!(message_from_history(row("reaction"), &c).is_none());
        assert!(message_from_history(row("edit"), &c).is_none());
        let m = message_from_history(row("text"), &c).unwrap();
        assert!(m.from_me);
    }

    #[test]
    fn transcription_event_stores_transcript_and_notifies_triage() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut ingest =
            Ingest::new(ConfigHandle::fixed(cfg()), Db::open_in_memory().unwrap()).unwrap().with_notify(tx);
        let mut voice =
            event(r#"{"type":"audio","mime":"audio/ogg","seconds":12,"is_voice":true}"#, "1@s.whatsapp.net", false);
        voice = voice.replace(&format!("\"timestamp\":{}", 1_700_000_000), &format!("\"timestamp\":{}", now_secs()));
        assert!(ingest.handle_event(&SseEvent { event: "inbound".into(), id: None, data: voice }).unwrap());
        while rx.try_recv().is_ok() {}

        let tr = SseEvent {
            event: "transcription".into(),
            id: None,
            data: r#"{"chat_jid":"1@s.whatsapp.net","message_id":"M1","text":" oi, tudo certo "}"#.into(),
        };
        assert!(ingest.handle_event(&tr).unwrap());
        let (m, _, _) = ingest.db().message("M1").unwrap().unwrap();
        assert_eq!(m.transcript.as_deref(), Some("oi, tudo certo"));
        assert_eq!(m.text.as_deref(), Some("[voice 12s]"));
        assert!(rx.try_recv().is_ok(), "triage is told to look at the chat again");
        assert!(!ingest.handle_event(&tr).unwrap(), "a repeat changes nothing");
    }

    #[test]
    fn handle_event_applies_edits() {
        let mut ingest = Ingest::new(ConfigHandle::fixed(cfg()), Db::open_in_memory().unwrap()).unwrap();
        let ev = |data: String| SseEvent { event: "inbound".into(), id: None, data };
        assert!(ingest
            .handle_event(&ev(event(r#"{"type":"text","body":"helo"}"#, "1@s.whatsapp.net", false)))
            .unwrap());
        let mut edit =
            event(r#"{"type":"edit","target_id":"M1","new_text":"hello","mentions":[]}"#, "1@s.whatsapp.net", false);
        edit = edit.replace("\"id\":\"M1\"", "\"id\":\"M2\"");
        assert!(ingest.handle_event(&ev(edit)).unwrap());
        let (m, edited, _) = ingest.db().message("M1").unwrap().unwrap();
        assert_eq!(m.text.as_deref(), Some("hello"));
        assert!(edited);
        let chats = ingest.db().list_chats(5).unwrap();
        assert_eq!(chats[0].name.as_deref(), Some("Alice"));
        assert!(!ingest.handle_event(&SseEvent { event: "heartbeat".into(), id: None, data: "{}".into() }).unwrap());
    }

    #[test]
    fn lid_chats_merge_into_phone_chats_and_notify_triage() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut ingest =
            Ingest::new(ConfigHandle::fixed(cfg()), Db::open_in_memory().unwrap()).unwrap().with_notify(tx);
        let now = now_secs();
        let old = Message {
            message_id: "OLD".into(),
            chat_jid: "77@lid".into(),
            sender_jid: "77@lid".into(),
            sender_name: None,
            from_me: false,
            kind: "text".into(),
            text: Some("earlier".into()),
            media_path: None,
            transcript: None,
            timestamp: now - 60,
        };
        ingest.db.insert_message(&old, Source::Backfill).unwrap();

        let data = format!(
            r#"{{"jid":"77@lid","id":"NEW","content":{{"type":"text","body":"hi"}},"sender":"5511",
               "sender_raw":"77:3@lid","push_name":"Bob","timestamp":{now},"is_from_me":false}}"#
        );
        assert!(ingest.handle_event(&SseEvent { event: "inbound".into(), id: None, data }).unwrap());

        let phone = "5511@s.whatsapp.net";
        assert!(ingest.db().chat("77@lid").unwrap().is_none());
        let chat = ingest.db().chat(phone).unwrap().unwrap();
        assert_eq!(chat.name.as_deref(), Some("Bob"));
        let msgs = ingest.db().recent_messages(phone, 10).unwrap();
        assert_eq!(msgs.iter().map(|(m, _, _)| m.message_id.as_str()).collect::<Vec<_>>(), ["OLD", "NEW"]);
        assert!(msgs.iter().all(|(m, _, _)| m.sender_jid == phone));
        let notified: Vec<String> = rx.try_iter().collect();
        assert!(notified.iter().all(|c| c == phone) && !notified.is_empty(), "{notified:?}");

        // Later rows addressed to the @lid JID land in the phone chat.
        let row = HistoryRow {
            chat_jid: "77@lid".into(),
            sender_jid: "77@lid".into(),
            message_id: "H".into(),
            content_kind: "text".into(),
            body_text: Some("x".into()),
            timestamp: now - 30,
            media_path: None,
            transcript: None,
        };
        let c = cfg();
        let mut m = message_from_history(row, &c).unwrap();
        ingest.canonicalize(&mut m, &c).unwrap();
        assert_eq!((m.chat_jid.as_str(), m.sender_jid.as_str()), (phone, phone));
    }

    #[test]
    fn lid_alias_needs_lid_and_phone() {
        assert_eq!(lid_alias("9:1@lid", "5511"), Some(("9@lid".into(), "5511@s.whatsapp.net".into())));
        assert_eq!(lid_alias("", "5511"), None);
        assert_eq!(lid_alias("9@lid", "9@lid"), None);
    }
}
