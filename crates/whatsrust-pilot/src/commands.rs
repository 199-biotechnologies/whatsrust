//! WhatsApp commands: `/resume`, `/digest`, `/draft`, `/tag`, `/ask`, `/jobs`, `/cancel`, `/help`.
//!
//! - Accepted from the owner (always) and from `[[senders]]` for the commands they allow;
//!   anyone else is ignored silently.
//! - Only from live messages less than 10 minutes old, and each message runs once
//!   (`commands` table), so reconnects and history replays never re-run anything.
//! - Replies always go to the owner's self-chat, never to the contact's chat, and are
//!   recorded as `bot_messages` so they are neither commands nor conversation.
//! - Nothing here sends to a contact: `/draft` only stores a draft for Approve & Send.

use std::sync::mpsc::{self, Sender};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use tracing::{info, warn};

use crate::assist::{self, display_name, ChatMatch};
use crate::config::{same_user, ConfigHandle};
use crate::db::{now_secs, ChatRow, Db, Message, ProjectSource, Source};
use crate::http::DaemonClient;
use crate::jobs::Request;
use crate::triage::Triage;

/// Commands the router runs.
const RUNNABLE: &[&str] = &["help", "resume", "digest", "draft", "tag", "ask", "fix", "jobs", "cancel"];
const MAX_AGE_SECS: i64 = 600;

/// A stored live message that starts with `/`.
#[derive(Debug, Clone)]
pub struct CommandMsg {
    pub message_id: String,
    pub chat_jid: String,
    pub sender_jid: String,
    pub from_me: bool,
    pub text: String,
    pub timestamp: i64,
}

impl CommandMsg {
    pub fn from_message(m: &Message) -> Option<Self> {
        let text = m.text.as_deref()?.trim();
        parse(text)?;
        Some(Self {
            message_id: m.message_id.clone(),
            chat_jid: m.chat_jid.clone(),
            sender_jid: m.sender_jid.clone(),
            from_me: m.from_me,
            text: text.to_string(),
            timestamp: m.timestamp,
        })
    }
}

/// `/name args` → `("name", "args")`. Names are ASCII letters only, so URLs and paths
/// (`/home/...`) are not commands.
pub fn parse(text: &str) -> Option<(String, String)> {
    let rest = text.trim().strip_prefix('/')?;
    let (name, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    if name.is_empty() || name.len() > 16 || !name.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    Some((name.to_ascii_lowercase(), args.trim().to_string()))
}

/// Where command replies are sent.
pub trait Outbox: Send {
    fn send_text(&self, jid: &str, text: &str) -> Result<String>;
}

impl Outbox for DaemonClient {
    fn send_text(&self, jid: &str, text: &str) -> Result<String> {
        DaemonClient::send_text(self, jid, text)
    }
}

/// Send a pilot message (command reply, job result) to `jid`, the owner's self-chat, and
/// record it as a bot message so it is neither a command nor conversation.
/// Send `text` as the bot. A failed send is written to the audit log (kind `send_failed`)
/// with `origin` and `extra`, then returned.
pub fn send_bot_message(
    db: &mut Db,
    outbox: &dyn Outbox,
    jid: &str,
    text: &str,
    origin: &str,
    extra: serde_json::Value,
) -> Result<()> {
    let id = match outbox.send_text(jid, text) {
        Ok(id) => id,
        Err(e) => {
            if let Err(a) = db.audit_send_failure(jid, origin, &format!("{e:#}"), text, extra) {
                warn!(error = %format!("{a:#}"), "could not audit a failed send");
            }
            return Err(e);
        }
    };
    db.add_bot_message(&id, jid)?;
    db.insert_message(
        &Message {
            message_id: id,
            chat_jid: jid.to_string(),
            sender_jid: jid.to_string(),
            sender_name: None,
            from_me: true,
            kind: "text".into(),
            text: Some(text.to_string()),
            media_path: None,
            transcript: None,
            timestamp: now_secs(),
        },
        Source::Pilot,
    )?;
    Ok(())
}

pub struct Commands {
    cfg: ConfigHandle,
    triage: Triage,
    outbox: Box<dyn Outbox>,
}

impl Commands {
    pub fn new(cfg: ConfigHandle, triage: Triage, outbox: Box<dyn Outbox>) -> Self {
        Self { cfg, triage, outbox }
    }

    /// Run a command message if allowed. Returns the reply sent to the self-chat, if any.
    pub fn handle(&mut self, m: &CommandMsg) -> Result<Option<String>> {
        let Some((cmd, args)) = parse(&m.text) else {
            return Ok(None);
        };
        if now_secs() - m.timestamp > MAX_AGE_SECS {
            return Ok(None);
        }
        let cfg = self.cfg.current();
        let sender = if m.from_me { cfg.self_chat() } else { m.sender_jid.clone() };
        let db = self.triage.db_mut();
        if db.is_bot_message(&m.message_id)? || !db.claim_command(&m.message_id, &m.chat_jid, &sender, &cmd, &args)? {
            return Ok(None);
        }

        let owner = m.from_me || cfg.is_owner(&sender);
        let known = RUNNABLE.contains(&cmd.as_str());
        // The owner may run anything (and is told about unknown commands). Others need the
        // command in their `[[senders]]` entry; `/help` is open to every listed sender.
        let listed = cfg.senders.iter().any(|s| same_user(&s.jid, &sender));
        let allowed = owner || (known && (cfg.sender_allows(&sender, &cmd) || (cmd == "help" && listed)));
        if !allowed {
            info!(command = %cmd, sender = %sender, "command ignored: sender not allowed");
            db.finish_command(&m.message_id, "denied", None)?;
            db.audit("command", Some(&m.chat_jid), &json!({ "command": cmd, "sender": sender, "status": "denied" }))?;
            return Ok(None);
        }

        let result = if known { self.run(&cmd, &args, m) } else { Err(anyhow::anyhow!("unknown command. Send /help")) };
        let (status, body) = match result {
            Ok(text) => ("done", text),
            Err(e) => ("error", format!("⚠️ {e:#}")),
        };
        let from = if owner { String::new() } else { format!(" (from {})", self.sender_label(&sender)) };
        let text = format!("🤖 /{cmd}{from}\n\n{body}");

        let self_chat = cfg.self_chat();
        let db = self.triage.db_mut();
        if let Err(e) =
            send_bot_message(db, self.outbox.as_ref(), &self_chat, &text, "command", json!({ "command": cmd }))
        {
            warn!(error = %format!("{e:#}"), "could not send the command reply");
        }
        db.finish_command(&m.message_id, status, Some(&body))?;
        db.audit(
            "command",
            Some(&m.chat_jid),
            &json!({ "command": cmd, "args": args, "sender": sender, "status": status }),
        )?;
        info!(command = %cmd, status, "command handled");
        Ok(Some(text))
    }

    fn sender_label(&self, jid: &str) -> String {
        let cfg = self.cfg.current();
        cfg.senders
            .iter()
            .find(|s| same_user(&s.jid, jid))
            .and_then(|s| s.name.clone())
            .unwrap_or_else(|| jid.split('@').next().unwrap_or(jid).to_string())
    }

    fn run(&mut self, cmd: &str, args: &str, m: &CommandMsg) -> Result<String> {
        let cfg = self.cfg.current();
        let in_self_chat = cfg.is_owner(&m.chat_jid);
        match cmd {
            "help" => Ok(HELP.to_string()),
            "resume" => {
                let chat = self.target_chat(args, m)?;
                self.resume(&chat)
            }
            "digest" => {
                let (project, hours) = parse_digest_args(args)?;
                if let Some(p) = project.as_deref().filter(|p| *p != "unassigned") {
                    if cfg.project(p).is_none() {
                        let ids: Vec<&str> = cfg.projects.iter().map(|p| p.id.as_str()).collect();
                        bail!("unknown project {p:?} (projects: {}, or unassigned)", ids.join(", "));
                    }
                }
                let body = assist::digest(self.triage.db(), &cfg, project.as_deref(), now_secs() - hours * 3600)?;
                Ok(format!("Last {hours}h{}:\n{body}", project.map(|p| format!(", {p}")).unwrap_or_default()))
            }
            "draft" => {
                let (chat, instruction) = if in_self_chat {
                    let (target, instruction) = args.split_once(':').unwrap_or((args, ""));
                    (self.target_chat(target, m)?, instruction.trim())
                } else {
                    (self.target_chat("", m)?, args)
                };
                let instruction = Some(instruction).filter(|i| !i.is_empty());
                let draft = self.triage.draft(&chat.chat_jid, instruction, "llm:command")?;
                Ok(format!(
                    "Draft for *{}* (not sent):\n\n{}\n\nReview and send: http://{}/#/chat/{}",
                    display_name(&chat),
                    draft.text,
                    cfg.pilot.bind,
                    chat.chat_jid.replace('@', "%40")
                ))
            }
            "tag" => {
                let (target, project) = if in_self_chat {
                    match args.rsplit_once(char::is_whitespace) {
                        Some((t, p)) => (t.trim(), p.trim()),
                        None => bail!("usage: /tag <chat> <project|none>"),
                    }
                } else {
                    ("", args.trim())
                };
                if project.is_empty() {
                    bail!("usage: /tag <project|none>");
                }
                let chat = self.target_chat(target, m)?;
                let db = self.triage.db_mut();
                if project == "none" {
                    db.set_project(&chat.chat_jid, None, ProjectSource::Manual, None)?;
                    Ok(format!("*{}*: project cleared.", display_name(&chat)))
                } else {
                    let Some(p) = cfg.project(project) else {
                        let ids: Vec<&str> = cfg.projects.iter().map(|p| p.id.as_str()).collect();
                        bail!("unknown project {project:?} (projects: {})", ids.join(", "));
                    };
                    db.set_project(&chat.chat_jid, Some(&p.id), ProjectSource::Manual, None)?;
                    Ok(format!("*{}* → {} (manual).", display_name(&chat), p.name))
                }
            }
            "ask" => self.ask(args, m),
            "fix" => self.fix(args, m),
            "jobs" => {
                let jobs = self.triage.db().jobs(None, 8)?;
                if jobs.is_empty() {
                    return Ok("No jobs yet. Start one with /ask <project> <question>.".into());
                }
                let lines: Vec<String> = jobs
                    .iter()
                    .map(|j| {
                        let icon = match j.status.as_str() {
                            "queued" => "⏳",
                            "running" => "▶️",
                            "done" => "✅",
                            "cancelled" => "⏹",
                            _ => "⚠️",
                        };
                        let q: String = j.question.chars().take(60).collect();
                        format!("{icon} #{} {} · {}: {q}", j.id, j.status, j.project_id)
                    })
                    .collect();
                Ok(format!("{}\n\nDetails: http://{}/#/jobs", lines.join("\n"), cfg.pilot.bind))
            }
            "cancel" => {
                let id: i64 = args
                    .trim()
                    .trim_start_matches('#')
                    .parse()
                    .map_err(|_| anyhow::anyhow!("usage: /cancel <job number>"))?;
                if self.triage.db_mut().request_cancel(id)? {
                    Ok(format!("Stopping job #{id}."))
                } else {
                    bail!("job #{id} is not queued or running")
                }
            }
            other => bail!("/{other} is not available"),
        }
    }

    /// `/ask <project> <question>`, `/ask <question>` in a chat tagged with a project, or
    /// `/ask #<job> <follow-up>`. Queues a read-only agent job; the answer comes to the
    /// self-chat and, for a contact chat, is also saved as that chat's draft.
    fn ask(&mut self, args: &str, m: &CommandMsg) -> Result<String> {
        const USAGE: &str = "usage: /ask <project> <question>, or /ask #<job> <follow-up>";
        let cfg = self.cfg.current();
        let sender = if m.from_me { cfg.self_chat() } else { m.sender_jid.clone() };
        let requested_by = format!("whatsapp:{sender}");
        let notify = cfg.self_chat();
        let args = args.trim();
        if args.is_empty() {
            bail!(USAGE);
        }
        if let Some(rest) = args.strip_prefix('#') {
            let (num, question) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            let parent: i64 = num.parse().map_err(|_| anyhow::anyhow!(USAGE))?;
            if question.trim().is_empty() {
                bail!(USAGE);
            }
            let db = self.triage.db_mut();
            let id = crate::jobs::enqueue_ask(
                db,
                &cfg,
                &Request {
                    project: None,
                    question,
                    chat_jid: None,
                    requested_by: &requested_by,
                    notify_jid: Some(&notify),
                    parent: Some(parent),
                },
            )?;
            return Ok(format!(
                "Job #{id} queued, following up #{parent}. The answer comes here. /cancel {id} to stop."
            ));
        }

        let chat = if cfg.is_owner(&m.chat_jid) { None } else { self.triage.db().chat(&m.chat_jid)? };
        let (first, rest) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
        let (project, question) = match cfg.projects.iter().find(|p| p.id.eq_ignore_ascii_case(first)) {
            Some(p) => (p.id.clone(), rest.trim()),
            None => match chat.as_ref().and_then(|c| c.project_id.clone()) {
                Some(p) => (p, args),
                None => {
                    let ids: Vec<&str> =
                        cfg.projects.iter().filter(|p| p.agent.is_some()).map(|p| p.id.as_str()).collect();
                    bail!(
                        "which project? {USAGE} (projects with an agent: {})",
                        if ids.is_empty() { "none".into() } else { ids.join(", ") }
                    )
                }
            },
        };
        if question.is_empty() {
            bail!(USAGE);
        }
        let chat_jid = chat.as_ref().map(|c| c.chat_jid.clone());
        let db = self.triage.db_mut();
        let id = crate::jobs::enqueue_ask(
            db,
            &cfg,
            &Request {
                project: Some(&project),
                question,
                chat_jid: chat_jid.as_deref(),
                requested_by: &requested_by,
                notify_jid: Some(&notify),
                parent: None,
            },
        )?;
        let agent = cfg.project(&project).and_then(|p| p.agent.clone()).unwrap_or_default();
        let about = chat.as_ref().map(|c| format!(", about the chat with *{}*", display_name(c))).unwrap_or_default();
        let draft = if chat.is_some() { " and is saved as a draft there" } else { "" };
        Ok(format!("Job #{id} queued: {agent} will look at {project}{about}. The answer comes here{draft}. /cancel {id} to stop."))
    }

    /// `/fix <project> <task>`, or `/fix <task>` in a chat tagged with a project (the chat is
    /// context). Queues a write job; the result is a pull request, reported to the self-chat.
    fn fix(&mut self, args: &str, m: &CommandMsg) -> Result<String> {
        const USAGE: &str = "usage: /fix <project> <what to change>";
        let cfg = self.cfg.current();
        let sender = if m.from_me { cfg.self_chat() } else { m.sender_jid.clone() };
        let requested_by = format!("whatsapp:{sender}");
        let notify = cfg.self_chat();
        let args = args.trim();
        let chat = if cfg.is_owner(&m.chat_jid) { None } else { self.triage.db().chat(&m.chat_jid)? };
        let (first, rest) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
        let (project, task) = match cfg.projects.iter().find(|p| p.id.eq_ignore_ascii_case(first)) {
            Some(p) => (p.id.clone(), rest.trim()),
            None => match chat.as_ref().and_then(|c| c.project_id.clone()) {
                Some(p) if !args.is_empty() => (p, args),
                _ => {
                    let ids: Vec<&str> = cfg.projects.iter().filter(|p| p.pr.enabled).map(|p| p.id.as_str()).collect();
                    bail!(
                        "which project? {USAGE} (projects with pull requests enabled: {})",
                        if ids.is_empty() { "none".into() } else { ids.join(", ") }
                    )
                }
            },
        };
        if task.is_empty() {
            bail!(USAGE);
        }
        let chat_jid = chat.as_ref().map(|c| c.chat_jid.clone());
        let id = crate::jobs::enqueue_fix(
            self.triage.db_mut(),
            &cfg,
            &Request {
                project: Some(&project),
                question: task,
                chat_jid: chat_jid.as_deref(),
                requested_by: &requested_by,
                notify_jid: Some(&notify),
                parent: None,
            },
        )?;
        let p = cfg.project(&project);
        let agent = p.and_then(|p| p.agent.clone()).unwrap_or_default();
        let base = p.map(|p| p.pr.base.clone()).unwrap_or_default();
        Ok(format!(
            "Job #{id} queued: {agent} will change {project} on a new branch from {base} and open a pull request \
             for you to review. Nothing is merged. The result comes here. /cancel {id} to stop."
        ))
    }

    /// The chat named in `args`, else the chat the command was sent in (not the self-chat).
    fn target_chat(&self, args: &str, m: &CommandMsg) -> Result<ChatRow> {
        let cfg = self.cfg.current();
        let db = self.triage.db();
        if !args.trim().is_empty() {
            return match assist::resolve_chat(db, args)? {
                ChatMatch::One(c) => Ok(*c),
                ChatMatch::None => bail!("no chat matches {:?}", args.trim()),
                ChatMatch::Many(v) => {
                    let names: Vec<String> =
                        v.iter().take(6).map(|c| format!("{} ({})", display_name(c), c.chat_jid)).collect();
                    bail!(
                        "several chats match {:?}: {}. Be more specific or use the number.",
                        args.trim(),
                        names.join(", ")
                    )
                }
            };
        }
        if cfg.is_owner(&m.chat_jid) {
            bail!("which chat? For example: /resume Ana");
        }
        db.chat(&m.chat_jid)?.context("this chat is not stored yet")
    }

    /// The chat's summary, refreshed first when messages arrived after it.
    fn resume(&mut self, chat: &ChatRow) -> Result<String> {
        let stale =
            self.triage.db().latest_summary(&chat.chat_jid)?.is_none_or(|s| s.last_message_ts < chat.last_message_at);
        if stale {
            self.triage.triage_chat(&chat.chat_jid, true)?;
        }
        let db = self.triage.db();
        let c = db.chat(&chat.chat_jid)?.context("chat vanished")?;
        let s = db.latest_summary(&chat.chat_jid)?.context("no summary could be made")?;
        let mut out = format!("*{}*\n{}", display_name(&c), s.text);
        let items: Vec<Value> = serde_json::from_str(&s.open_items).unwrap_or_default();
        if !items.is_empty() {
            out.push_str("\n\nOpen items:");
            for i in items {
                let who = match i.get("who").and_then(Value::as_str) {
                    Some("me") => " (me)",
                    Some("them") => " (them)",
                    _ => "",
                };
                out.push_str(&format!(
                    "\n• [{}]{who} {}",
                    i.get("kind").and_then(Value::as_str).unwrap_or("todo"),
                    i.get("text").and_then(Value::as_str).unwrap_or("")
                ));
            }
        }
        if let Some(intent) = c.intent.as_deref().filter(|i| *i != "none") {
            out.push_str(&format!("\n\nIntent: {}", intent.replace('_', " ")));
        }
        Ok(out)
    }
}

/// `[project|all|unassigned] [N|Nh|Nd]` in any order; default all chats, 24 hours.
fn parse_digest_args(args: &str) -> Result<(Option<String>, i64)> {
    let mut project = None;
    let mut hours = 24;
    for tok in args.split_whitespace() {
        let t = tok.to_ascii_lowercase();
        let num = |s: &str| s.parse::<i64>().ok().filter(|n| (1..=24 * 90).contains(n));
        if let Some(n) = num(&t).or_else(|| t.strip_suffix('h').and_then(num)) {
            hours = n;
        } else if let Some(n) = t.strip_suffix('d').and_then(num) {
            hours = n * 24;
        } else if t == "all" {
            project = None;
        } else {
            project = Some(t);
        }
    }
    Ok((project, hours))
}

const HELP: &str = "\
Commands (replies come here, to your own chat):
/resume <chat> — summary and open items of a chat (name or number). In a chat: /resume
/digest [project|unassigned] [24h|3d] — what happened, chats that need you first
/draft <chat>: <instruction> — draft a reply for you to approve in the UI. In a chat: /draft <instruction>
/tag <chat> <project|none> — set a chat's project. In a chat: /tag <project>
/ask <project> <question> — a coding agent reads the project (read-only) and answers here. In a chat: /ask <question>, the answer is also saved as a draft
/ask #<job> <question> — follow up on a job's answer
/fix <project> <what to change> — a coding agent changes the project on a new branch and opens a pull request for you to review. In a chat: /fix <what to change>
/jobs — recent agent jobs; /cancel <job> — stop one
/help — this list
Nothing is ever sent to your contacts without your Approve & Send.";

/// Run commands in the background. Returns the channel ingest uses to pass command messages.
pub fn spawn_worker(cfg: ConfigHandle, db: Db, client: DaemonClient) -> Sender<CommandMsg> {
    let (tx, rx) = mpsc::channel::<CommandMsg>();
    std::thread::Builder::new()
        .name("commands".into())
        .spawn(move || {
            let triage = Triage::new(cfg.clone(), db, Some(client.clone()));
            let mut commands = Commands::new(cfg, triage, Box::new(client));
            for m in rx {
                if let Err(e) = commands.handle(&m) {
                    warn!(error = %format!("{e:#}"), message = %m.message_id, "command failed");
                }
            }
        })
        .expect("spawn commands thread");
    tx
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::config::Config;
    use crate::db::SummaryRow;
    use crate::llm::{Llm, LlmReply};

    const CFG: &str = r#"
[pilot]
owner_jids = ["9@s.whatsapp.net"]

[[senders]]
jid = "7@s.whatsapp.net"
name = "Bia"
allow = ["resume"]

[[projects]]
id = "shop"
name = "Shop"
workdir = "."
"#;

    type SentLog = Arc<Mutex<Vec<(String, String)>>>;

    struct Sent(SentLog);
    impl Outbox for Sent {
        fn send_text(&self, jid: &str, text: &str) -> Result<String> {
            let mut v = self.0.lock().unwrap();
            v.push((jid.into(), text.into()));
            Ok(format!("BOT{}", v.len()))
        }
    }

    struct Down;
    impl Outbox for Down {
        fn send_text(&self, _jid: &str, _text: &str) -> Result<String> {
            anyhow::bail!("daemon said 400")
        }
    }

    #[test]
    fn failed_sends_are_audited() {
        let mut db = Db::open_in_memory().unwrap();
        let err = send_bot_message(&mut db, &Down, "1@s.whatsapp.net", "hello there", "job", json!({ "job": 4 }));
        assert!(err.is_err());
        let rows = db.audit_entries(Some("send_failed"), None, 10).unwrap();
        assert_eq!(rows.len(), 1);
        let d = &rows[0].detail;
        assert_eq!(rows[0].chat_jid.as_deref(), Some("1@s.whatsapp.net"));
        assert_eq!(
            (d["origin"].as_str(), d["job"].as_i64(), d["preview"].as_str()),
            (Some("job"), Some(4), Some("hello there"))
        );
        assert!(d["error"].as_str().unwrap().contains("400"));
        assert_eq!(db.count_audit_since("send_failed", now_secs() - 60).unwrap(), 1);
        assert_eq!(db.audit_kinds().unwrap(), vec![("send_failed".to_string(), 1)]);
        assert!(db.audit_entries(Some("send_failed"), Some(rows[0].id), 10).unwrap().is_empty());
    }

    struct Fake;
    impl Llm for Fake {
        fn complete_json(&self, _s: &str, _u: &str) -> Result<LlmReply> {
            Ok(LlmReply {
                value: json!({"summary": "Fresh summary.", "intent": "needs_reply", "reply": "Já vejo!"}),
                prompt_tokens: 1,
                completion_tokens: 1,
                model: "f".into(),
            })
        }
    }

    fn setup() -> (Commands, SentLog) {
        let cfg = ConfigHandle::fixed(Config::parse(CFG).unwrap());
        let mut db = Db::open_in_memory().unwrap();
        for (id, chat, ts) in
            [("A", "5511@s.whatsapp.net", now_secs() - 30), ("B", "7@s.whatsapp.net", now_secs() - 20)]
        {
            db.insert_message(
                &Message {
                    message_id: id.into(),
                    chat_jid: chat.into(),
                    sender_jid: chat.into(),
                    sender_name: None,
                    from_me: false,
                    kind: "text".into(),
                    text: Some("oi".into()),
                    media_path: None,
                    transcript: None,
                    timestamp: ts,
                },
                Source::Live,
            )
            .unwrap();
        }
        db.set_chat_name("5511@s.whatsapp.net", "Ana").unwrap();
        let triage = Triage::new(cfg.clone(), db, None).with_llm(Box::new(Fake));
        let sent = Arc::new(Mutex::new(Vec::new()));
        (Commands::new(cfg, triage, Box::new(Sent(sent.clone()))), sent)
    }

    fn cmd(id: &str, chat: &str, sender: &str, from_me: bool, text: &str) -> CommandMsg {
        CommandMsg {
            message_id: id.into(),
            chat_jid: chat.into(),
            sender_jid: sender.into(),
            from_me,
            text: text.into(),
            timestamp: now_secs(),
        }
    }

    #[test]
    fn parses_commands_only() {
        assert_eq!(parse("/Resume  Ana Paula "), Some(("resume".into(), "Ana Paula".into())));
        assert_eq!(parse("/help"), Some(("help".into(), String::new())));
        assert_eq!(parse("/home/user/file"), None);
        assert_eq!(parse("/ "), None);
        assert_eq!(parse("hello /resume"), None);
    }

    #[test]
    fn parses_digest_args() {
        assert_eq!(parse_digest_args("").unwrap(), (None, 24));
        assert_eq!(parse_digest_args("3d").unwrap(), (None, 72));
        assert_eq!(parse_digest_args("12h").unwrap(), (None, 12));
        assert_eq!(parse_digest_args("all").unwrap(), (None, 24));
        assert_eq!(parse_digest_args("9999").unwrap(), (Some("9999".into()), 24));
        assert_eq!(parse_digest_args("shop 3d").unwrap(), (Some("shop".into()), 72));
        assert_eq!(parse_digest_args("3d shop").unwrap(), (Some("shop".into()), 72));
        assert_eq!(parse_digest_args("12h all").unwrap(), (None, 12));
    }

    #[test]
    fn owner_resume_from_self_chat_refreshes_and_replies_to_self() {
        let (mut c, sent) = setup();
        let me = "9@s.whatsapp.net";
        let reply = c.handle(&cmd("C1", me, me, true, "/resume ana")).unwrap().unwrap();
        assert!(reply.contains("*Ana*\nFresh summary."), "{reply}");
        assert!(reply.contains("Intent: needs reply"));
        let sent = sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, me, "replies only go to the self-chat");
        let db = c.triage.db();
        assert!(db.is_bot_message("BOT1").unwrap());
        let (msgs, _) = db.messages_after(me, i64::MIN, 10).unwrap();
        assert!(msgs.is_empty(), "bot replies are not conversation");
        assert!(c.handle(&cmd("C1", me, me, true, "/resume ana")).unwrap().is_none(), "never runs twice");
    }

    #[test]
    fn allowlist_and_unknown_commands() {
        let (mut c, sent) = setup();
        // Bia may /resume, in her own chat.
        let r = c.handle(&cmd("B1", "7@s.whatsapp.net", "7@s.whatsapp.net", false, "/resume")).unwrap().unwrap();
        assert!(r.starts_with("🤖 /resume (from Bia)"), "{r}");
        // ...but not /tag, and strangers get nothing at all.
        assert!(c.handle(&cmd("B2", "7@s.whatsapp.net", "7@s.whatsapp.net", false, "/tag shop")).unwrap().is_none());
        assert!(c
            .handle(&cmd("S1", "5511@s.whatsapp.net", "5511@s.whatsapp.net", false, "/resume"))
            .unwrap()
            .is_none());
        assert_eq!(sent.lock().unwrap().len(), 1);
        // The owner gets told about unknown commands and missing arguments.
        let me = "9@s.whatsapp.net";
        assert!(c.handle(&cmd("O1", me, me, true, "/foo")).unwrap().unwrap().contains("unknown command"));
        assert!(c.handle(&cmd("O2", me, me, true, "/fix bug")).unwrap().unwrap().contains("which project?"));
        let r = c.handle(&cmd("O4", me, me, true, "/fix shop make it faster")).unwrap().unwrap();
        assert!(r.contains("has no agent configured"), "{r}");
        // Stale commands (replays) are ignored.
        let mut old = cmd("O3", me, me, true, "/help");
        old.timestamp -= 3600;
        assert!(c.handle(&old).unwrap().is_none());
    }

    #[test]
    fn draft_and_tag_from_a_contact_chat() {
        let (mut c, sent) = setup();
        let ana = "5511@s.whatsapp.net";
        let r = c.handle(&cmd("D1", ana, "9@s.whatsapp.net", true, "/draft diga que amanhã")).unwrap().unwrap();
        assert!(r.contains("Draft for *Ana* (not sent):\n\nJá vejo!"), "{r}");
        assert!(r.contains("#/chat/5511%40s.whatsapp.net"));
        let d = c.triage.db().pending_draft(ana).unwrap().unwrap();
        assert_eq!(d.instruction.as_deref(), Some("diga que amanhã"));
        assert!(sent.lock().unwrap().iter().all(|(jid, _)| jid == "9@s.whatsapp.net"), "nothing goes to Ana");
        let (msgs, _) = c.triage.db().messages_after(ana, i64::MIN, 10).unwrap();
        assert!(msgs.iter().all(|m| m.message_id != "D1"), "the command message is not conversation");

        let r = c.handle(&cmd("T1", ana, "9@s.whatsapp.net", true, "/tag shop")).unwrap().unwrap();
        assert!(r.contains("*Ana* → Shop (manual)."), "{r}");
        let r = c.handle(&cmd("T2", "9@s.whatsapp.net", "9@s.whatsapp.net", true, "/tag Ana nope")).unwrap().unwrap();
        assert!(r.contains("unknown project"), "{r}");
    }

    #[test]
    fn digest_command() {
        let (mut c, _) = setup();
        c.triage
            .db_mut()
            .insert_summary(&SummaryRow {
                id: 0,
                chat_jid: "5511@s.whatsapp.net".into(),
                full: true,
                last_message_id: None,
                last_message_ts: now_secs(),
                covered: 1,
                since_full: 0,
                text: "Ana wants a quote.".into(),
                open_items: "[]".into(),
                intent: None,
                model: "m".into(),
                created_at: 0,
            })
            .unwrap();
        let me = "9@s.whatsapp.net";
        let r = c.handle(&cmd("G1", me, me, true, "/digest 2h")).unwrap().unwrap();
        assert!(r.contains("Last 2h:") && r.contains("*Ana*: Ana wants a quote."), "{r}");
        let r = c.handle(&cmd("G2", me, me, true, "/digest nope")).unwrap().unwrap();
        assert!(r.contains("unknown project"), "{r}");
    }
}
