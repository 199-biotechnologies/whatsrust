//! Web UI: a small std-only HTTP server with the frontend embedded in the binary.
//!
//! Security model:
//! - Loopback bind (default): no token, but the `Host` header must name the bind address or
//!   localhost, which blocks DNS-rebinding pages from reaching the API.
//! - Any other bind: `pilot.ui_token_env` is required (config validation enforces it). The
//!   token is accepted as `Authorization: Bearer` or the `pilot_token` cookie, which
//!   `/?token=...` sets (HttpOnly, SameSite=Strict).
//! - Every POST needs the `X-Pilot: 1` header and a JSON body. Browsers cannot send a custom
//!   header cross-origin without a CORS preflight, which this server never approves.
//! - Strict CSP: only this origin's own script and style; the UI renders text with
//!   `textContent`, never as HTML.
//!
//! Live updates: `/api/events` emits `changed` whenever another connection commits to
//! `pilot.db` (SQLite `PRAGMA data_version`), and the page refetches what it shows.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use tracing::{debug, info, warn};

use crate::config::{bare_jid, normalize_jid, Config, ConfigHandle};
use crate::db::{now_secs, ChatRow, Db, DraftRow, Message, ProjectSource, Source, SummaryRow};
use crate::http::DaemonClient;
use crate::jobs::Request as JobRequest;
use crate::triage::{utc_day, Outcome, Triage};

const INDEX_HTML: &str = include_str!("../web/index.html");
const APP_JS: &str = include_str!("../web/app.js");
const APP_CSS: &str = include_str!("../web/app.css");

const MAX_CONNECTIONS: usize = 32;
const MAX_HEAD: usize = 16 * 1024;
const MAX_BODY: usize = 64 * 1024;

const SECURITY_HEADERS: &str = "X-Content-Type-Options: nosniff\r\n\
Referrer-Policy: no-referrer\r\n\
X-Frame-Options: DENY\r\n\
Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'\r\n";

#[derive(Debug, Default)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }

    fn cookie(&self, name: &str) -> Option<&str> {
        self.header("cookie")?.split(';').find_map(|c| {
            let (k, v) = c.trim().split_once('=')?;
            (k == name).then_some(v)
        })
    }
}

pub struct Response {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
    extra_headers: String,
}

impl Response {
    fn json(status: u16, v: &Value) -> Self {
        Self {
            status,
            content_type: "application/json",
            body: v.to_string().into_bytes(),
            extra_headers: String::new(),
        }
    }

    fn ok(v: Value) -> Self {
        Self::json(200, &v)
    }

    fn error(status: u16, msg: impl Into<String>) -> Self {
        Self::json(status, &json!({ "error": msg.into() }))
    }

    fn asset(content_type: &'static str, body: &str) -> Self {
        Self { status: 200, content_type, body: body.as_bytes().to_vec(), extra_headers: String::new() }
    }
}

/// Shared state of the server.
pub struct Web {
    cfg: ConfigHandle,
    bind: SocketAddr,
    token: Option<String>,
    allowed_hosts: Vec<String>,
}

impl Web {
    pub fn new(cfg: ConfigHandle) -> Result<Self> {
        let c = cfg.current();
        let bind: SocketAddr = c.pilot.bind.parse().context("pilot.bind")?;
        let token = c.ui_token();
        if !bind.ip().is_loopback() && token.is_none() {
            bail!(
                "pilot.bind {} is not loopback, so the UI needs a token: set {} in the environment or .env",
                bind,
                c.pilot.ui_token_env.as_deref().unwrap_or("pilot.ui_token_env")
            );
        }
        let port = bind.port();
        let allowed_hosts =
            vec![bind.to_string(), format!("localhost:{port}"), format!("127.0.0.1:{port}"), format!("[::1]:{port}")];
        Ok(Self { cfg, bind, token, allowed_hosts })
    }

    /// Bind and serve on a background thread.
    pub fn spawn(self) -> Result<()> {
        let listener = TcpListener::bind(self.bind).with_context(|| format!("cannot listen on {}", self.bind))?;
        info!(url = %format!("http://{}", self.bind), auth = self.token.is_some(), "web UI listening");
        let web = Arc::new(self);
        let active = Arc::new(AtomicUsize::new(0));
        std::thread::Builder::new().name("web".into()).spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                if active.load(Ordering::SeqCst) >= MAX_CONNECTIONS {
                    let _ = write_response(stream, Response::error(503, "too many connections"));
                    continue;
                }
                active.fetch_add(1, Ordering::SeqCst);
                let (web, active) = (web.clone(), active.clone());
                let spawned = std::thread::Builder::new().name("web-conn".into()).spawn(move || {
                    if let Err(e) = web.handle_connection(stream) {
                        debug!(error = %format!("{e:#}"), "web connection ended with an error");
                    }
                    active.fetch_sub(1, Ordering::SeqCst);
                });
                if spawned.is_err() {
                    warn!("could not spawn a web connection thread");
                }
            }
        })?;
        Ok(())
    }

    fn handle_connection(&self, stream: TcpStream) -> Result<()> {
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        stream.set_write_timeout(Some(Duration::from_secs(30)))?;
        let req = match read_request(&stream) {
            Ok(r) => r,
            Err(e) => return write_response(stream, Response::error(400, format!("{e:#}"))),
        };
        if let Some(resp) = self.check_access(&req) {
            return write_response(stream, resp);
        }
        if req.method == "GET" && req.path == "/api/events" {
            return self.stream_changes(stream);
        }
        let resp = self.route(&req).unwrap_or_else(|e| Response::error(500, format!("{e:#}")));
        write_response(stream, resp)
    }

    /// `None` when the request may proceed.
    fn check_access(&self, req: &Request) -> Option<Response> {
        match &self.token {
            None => {
                let host = req.header("host").unwrap_or("");
                if !self.allowed_hosts.iter().any(|h| h.eq_ignore_ascii_case(host)) {
                    return Some(Response::error(403, "unexpected Host header"));
                }
            }
            Some(token) => {
                // `/?token=...` trades the token for a cookie, then drops it from the URL.
                if req.method == "GET" && req.path == "/" {
                    if let Some(given) = req.query.get("token") {
                        if constant_time_eq(given.as_bytes(), token.as_bytes()) {
                            return Some(Response {
                                status: 303,
                                content_type: "text/plain",
                                body: b"signed in".to_vec(),
                                extra_headers: format!(
                                    "Location: /\r\nSet-Cookie: pilot_token={token}; HttpOnly; SameSite=Strict; Path=/\r\n"
                                ),
                            });
                        }
                    }
                }
                let given = req
                    .header("authorization")
                    .and_then(|a| a.strip_prefix("Bearer "))
                    .or_else(|| req.cookie("pilot_token"));
                if !given.is_some_and(|g| constant_time_eq(g.as_bytes(), token.as_bytes())) {
                    return Some(Response::error(401, "open the UI once as /?token=<your pilot.ui_token_env value>"));
                }
            }
        }
        if req.method == "POST" && req.header("x-pilot") != Some("1") {
            return Some(Response::error(403, "missing X-Pilot header"));
        }
        None
    }

    fn route(&self, req: &Request) -> Result<Response> {
        let cfg = self.cfg.current();
        Ok(match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/") | ("GET", "/index.html") => Response::asset("text/html; charset=utf-8", INDEX_HTML),
            ("GET", "/app.js") => Response::asset("text/javascript; charset=utf-8", APP_JS),
            ("GET", "/app.css") => Response::asset("text/css; charset=utf-8", APP_CSS),
            ("GET", "/api/inbox") => {
                let days = req.query.get("days").and_then(|d| d.parse().ok()).unwrap_or(cfg.ingest.backfill_days);
                Response::ok(inbox_json(&self.db(&cfg)?, &cfg, days)?)
            }
            ("GET", "/api/chat") => {
                let mut db = self.db(&cfg)?;
                let jid = chat_param(&db, req.query.get("jid").map(String::as_str))?;
                let before = req.query.get("before").and_then(|b| b.parse().ok());
                let limit = req.query.get("limit").and_then(|l| l.parse().ok()).unwrap_or(100usize).min(500);
                match chat_json(&mut db, &cfg, &jid, before, limit)? {
                    Some(v) => Response::ok(v),
                    None => Response::error(404, format!("unknown chat {jid}")),
                }
            }
            ("POST", "/api/chat/project") => {
                let body = json_body(req)?;
                let mut db = self.db(&cfg)?;
                let jid = chat_param(&db, body.get("jid").and_then(Value::as_str))?;
                if db.chat(&jid)?.is_none() {
                    return Ok(Response::error(404, format!("unknown chat {jid}")));
                }
                match body.get("project").and_then(Value::as_str).filter(|p| !p.is_empty()) {
                    Some(p) if cfg.project(p).is_none() => Response::error(400, format!("unknown project {p:?}")),
                    Some(p) => {
                        db.set_project(&jid, Some(p), ProjectSource::Manual, None)?;
                        Response::ok(json!({ "ok": true, "project": p }))
                    }
                    None => {
                        db.set_project(&jid, None, ProjectSource::Manual, None)?;
                        Response::ok(json!({ "ok": true, "project": null }))
                    }
                }
            }
            ("POST", "/api/chat/triage") => {
                let body = json_body(req)?;
                let db = self.db(&cfg)?;
                let jid = chat_param(&db, body.get("jid").and_then(Value::as_str))?;
                let client = DaemonClient::new(&cfg.pilot.whatsrust_url, cfg.whatsrust_token()).ok();
                let mut triage = Triage::new(self.cfg.clone(), db, client);
                match triage.triage_chat(&jid, true) {
                    Ok(Outcome::Triaged { intent, .. }) => Response::ok(json!({ "ok": true, "intent": intent })),
                    Ok(Outcome::Skipped(reason)) => Response::ok(json!({ "ok": false, "skipped": reason })),
                    Err(e) => Response::error(502, format!("{e:#}")),
                }
            }
            ("POST", "/api/chat/recap") => {
                let body = json_body(req)?;
                let db = self.db(&cfg)?;
                let jid = chat_param(&db, body.get("jid").and_then(Value::as_str))?;
                let days = body.get("days").and_then(Value::as_i64).unwrap_or(3);
                if !(1..=90).contains(&days) {
                    return Ok(Response::error(400, "days must be between 1 and 90"));
                }
                if db.chat(&jid)?.is_none() {
                    return Ok(Response::error(404, format!("unknown chat {jid}")));
                }
                let since = now_secs() - days * 86_400;
                let mut triage = Triage::new(self.cfg.clone(), db, None);
                match triage.recap(&jid, since) {
                    Ok(r) => Response::ok(json!({
                        "days": days,
                        "since": since,
                        "text": r.text,
                        "open_items": r.open_items,
                        "messages": r.messages,
                        "total": r.total,
                    })),
                    Err(e) => Response::error(502, format!("{e:#}")),
                }
            }
            ("GET", "/api/digest") => {
                let days = req.query.get("days").and_then(|d| d.parse().ok()).unwrap_or(1u32).clamp(1, 90);
                let project = req.query.get("project").map(String::as_str).filter(|p| !p.is_empty() && *p != "all");
                Response::ok(digest_json(&self.db(&cfg)?, &cfg, project, days)?)
            }
            ("GET", "/api/jobs") => {
                let db = self.db(&cfg)?;
                let jid = match req.query.get("jid").map(String::as_str) {
                    Some(j) => Some(chat_param(&db, Some(j))?),
                    None => None,
                };
                let jobs: Vec<Value> =
                    db.jobs(jid.as_deref(), 100)?.iter().map(|j| job_json(&db, &cfg, j)).collect::<Result<_>>()?;
                Response::ok(json!({ "jobs": jobs, "projects": agent_projects(&cfg) }))
            }
            ("GET", "/api/job") => {
                let db = self.db(&cfg)?;
                let id = req.query.get("id").and_then(|i| i.parse().ok()).context("missing job id")?;
                let after = req.query.get("after").and_then(|a| a.parse().ok()).unwrap_or(0i64);
                match db.job(id)? {
                    Some(j) => {
                        let events: Vec<Value> = db
                            .job_events(id, after, 1000)?
                            .into_iter()
                            .map(|e| json!({ "id": e.id, "ts": e.ts, "kind": e.kind, "text": e.text }))
                            .collect();
                        Response::ok(json!({ "job": job_json(&db, &cfg, &j)?, "events": events }))
                    }
                    None => Response::error(404, format!("unknown job {id}")),
                }
            }
            ("POST", "/api/job/ask") => {
                let body = json_body(req)?;
                let mut db = self.db(&cfg)?;
                let jid = match body.get("jid").and_then(Value::as_str).filter(|j| !j.is_empty()) {
                    Some(j) => Some(chat_param(&db, Some(j))?),
                    None => None,
                };
                let project = body.get("project").and_then(Value::as_str).filter(|p| !p.is_empty());
                let question = body.get("question").and_then(Value::as_str).unwrap_or("");
                let parent = body.get("parent").and_then(Value::as_i64);
                match crate::jobs::enqueue_ask(
                    &mut db,
                    &cfg,
                    &JobRequest {
                        project,
                        question,
                        chat_jid: jid.as_deref(),
                        requested_by: "ui",
                        notify_jid: None,
                        parent,
                    },
                ) {
                    Ok(id) => Response::ok(json!({ "ok": true, "id": id })),
                    Err(e) => Response::error(400, format!("{e:#}")),
                }
            }
            ("POST", "/api/job/fix") => {
                let body = json_body(req)?;
                let mut db = self.db(&cfg)?;
                let jid = match body.get("jid").and_then(Value::as_str).filter(|j| !j.is_empty()) {
                    Some(j) => Some(chat_param(&db, Some(j))?),
                    None => None,
                };
                let project = body.get("project").and_then(Value::as_str).filter(|p| !p.is_empty());
                let task = body.get("task").and_then(Value::as_str).unwrap_or("");
                let request = JobRequest {
                    project,
                    question: task,
                    chat_jid: jid.as_deref(),
                    requested_by: "ui",
                    notify_jid: None,
                    parent: None,
                };
                match crate::jobs::enqueue_fix(&mut db, &cfg, &request) {
                    Ok(id) => Response::ok(json!({ "ok": true, "id": id })),
                    Err(e) => Response::error(400, format!("{e:#}")),
                }
            }
            ("POST", "/api/job/retry") => {
                let body = json_body(req)?;
                let id = body.get("id").and_then(Value::as_i64).context("missing job id")?;
                match crate::jobs::retry(&mut self.db(&cfg)?, &cfg, id, "ui") {
                    Ok(new_id) => Response::ok(json!({ "ok": true, "id": new_id })),
                    Err(e) => Response::error(400, format!("{e:#}")),
                }
            }
            ("GET", "/api/audit") => {
                let kind = req.query.get("kind").map(String::as_str).filter(|k| !k.is_empty() && *k != "all");
                let before = req.query.get("before").and_then(|b| b.parse().ok());
                let limit = req.query.get("limit").and_then(|l| l.parse().ok()).unwrap_or(100usize).min(500);
                Response::ok(audit_json(&self.db(&cfg)?, kind, before, limit)?)
            }
            ("POST", "/api/job/cancel") => {
                let body = json_body(req)?;
                let id = body.get("id").and_then(Value::as_i64).context("missing job id")?;
                let ok = self.db(&cfg)?.request_cancel(id)?;
                Response::ok(json!({ "ok": ok }))
            }
            ("POST", "/api/draft/generate") => {
                let body = json_body(req)?;
                let db = self.db(&cfg)?;
                let jid = chat_param(&db, body.get("jid").and_then(Value::as_str))?;
                let instruction = body.get("instruction").and_then(Value::as_str);
                let mut triage = Triage::new(self.cfg.clone(), db, None);
                match triage.draft(&jid, instruction, "llm:ui") {
                    Ok(d) => Response::ok(draft_json(&d)),
                    Err(e) => Response::error(502, format!("{e:#}")),
                }
            }
            ("POST", "/api/message/transcribe") => {
                // Queued in the daemon; the transcript comes back over SSE and the chat re-renders.
                let body = json_body(req)?;
                let id =
                    body.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()).context("missing message id")?;
                let client = DaemonClient::new(&cfg.pilot.whatsrust_url, cfg.whatsrust_token())?;
                match client.post_json("/api/transcribe", &json!({ "message_id": id, "async": true })) {
                    Ok(_) => Response::ok(json!({ "ok": true })),
                    Err(e) => Response::error(502, format!("{e:#}")),
                }
            }
            ("POST", "/api/draft/discard") => {
                let body = json_body(req)?;
                let id = body.get("id").and_then(Value::as_i64).context("missing draft id")?;
                let ok = self.db(&cfg)?.discard_draft(id)?;
                Response::ok(json!({ "ok": ok }))
            }
            ("POST", "/api/draft/send") => {
                let body = json_body(req)?;
                let mut db = self.db(&cfg)?;
                send_draft(&mut db, &cfg, &body)?
            }
            ("GET", "/api/settings") => Response::ok(settings_json(&cfg, &self.cfg)),
            ("POST", "/api/settings/entry") | ("POST", "/api/settings/delete") | ("POST", "/api/settings/section") => {
                let body = json_body(req)?;
                let empty = serde_json::Map::new();
                let values = body.get("values").and_then(Value::as_object).unwrap_or(&empty);
                let str_of = |k: &str| body.get(k).and_then(Value::as_str);
                let result = match req.path.as_str() {
                    "/api/settings/entry" => {
                        crate::settings::Entry::parse(str_of("entry").unwrap_or("")).and_then(|e| {
                            crate::settings::save_entry(
                                &self.cfg,
                                e,
                                str_of("original").filter(|s| !s.is_empty()),
                                values,
                            )
                        })
                    }
                    "/api/settings/delete" => crate::settings::Entry::parse(str_of("entry").unwrap_or(""))
                        .and_then(|e| crate::settings::delete_entry(&self.cfg, e, str_of("key").unwrap_or(""))),
                    _ => crate::settings::save_section(&self.cfg, str_of("section").unwrap_or(""), values),
                };
                match result {
                    Ok(()) => {
                        let fresh = self.cfg.current();
                        Response::ok(settings_json(&fresh, &self.cfg))
                    }
                    Err(e) => Response::error(400, format!("{e:#}")),
                }
            }
            ("GET", "/api/usage") => Response::ok(usage_json(&self.db(&cfg)?, &cfg)?),
            ("GET", _) if req.path.starts_with("/api/") => Response::error(404, "not found"),
            ("GET", _) => Response::asset("text/html; charset=utf-8", INDEX_HTML),
            _ => Response::error(405, "method not allowed"),
        })
    }

    fn db(&self, cfg: &Config) -> Result<Db> {
        Db::open(&cfg.pilot.db)
    }

    /// SSE: `changed` when another connection commits to `pilot.db`; a comment every 25s.
    fn stream_changes(&self, mut stream: TcpStream) -> Result<()> {
        let db = self.db(&self.cfg.current())?;
        stream.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\n\
                 Connection: close\r\n{SECURITY_HEADERS}\r\nretry: 3000\n\n"
            )
            .as_bytes(),
        )?;
        let mut version = db.data_version()?;
        let mut last_write = Instant::now();
        loop {
            std::thread::sleep(Duration::from_millis(1500));
            let v = db.data_version()?;
            if v != version {
                version = v;
                stream.write_all(b"event: changed\ndata: {}\n\n")?;
                last_write = Instant::now();
            } else if last_write.elapsed() >= Duration::from_secs(25) {
                stream.write_all(b": ping\n\n")?;
                last_write = Instant::now();
            }
        }
    }
}

fn chat_param(db: &Db, raw: Option<&str>) -> Result<String> {
    let raw = raw.map(str::trim).filter(|r| !r.is_empty()).ok_or_else(|| anyhow!("missing jid"))?;
    let jid = if raw.ends_with("@g.us") { normalize_jid(raw) } else { bare_jid(raw) };
    db.canonical(&jid)
}

fn json_body(req: &Request) -> Result<Value> {
    let ct = req.header("content-type").unwrap_or("");
    if !ct.starts_with("application/json") {
        bail!("expected a JSON body");
    }
    serde_json::from_slice(&req.body).context("invalid JSON body")
}

fn project_json(cfg: &Config, id: &str) -> Value {
    match cfg.project(id) {
        Some(p) => {
            json!({ "id": p.id, "name": p.name, "automation": p.automation, "configured": true })
        }
        None => json!({ "id": id, "name": id, "automation": null, "configured": false }),
    }
}

fn chat_brief(db: &Db, c: &ChatRow, s: Option<&SummaryRow>) -> Result<Value> {
    Ok(json!({
        "jid": c.chat_jid,
        "name": c.name,
        "is_group": c.is_group,
        "last_message_at": c.last_message_at,
        "intent": c.intent,
        "unread": db.unread_count(&c.chat_jid, c.last_seen_at)?,
        "project_id": c.project_id,
        "project_source": c.project_source,
        "suggested": c.suggested_project_id.as_ref().map(|id| json!({ "id": id, "confidence": c.suggested_confidence })),
        "summary": s.map(|s| s.text.clone()),
        "triaged": c.last_triaged_at.is_some(),
    }))
}

/// Chats active in the last `days`, grouped by project (config order), Unassigned last.
pub fn inbox_json(db: &Db, cfg: &Config, days: u32) -> Result<Value> {
    let since = now_secs() - i64::from(days) * 86_400;
    let rows = db.inbox(since, 1000)?;
    let mut order: Vec<String> = cfg.projects.iter().map(|p| p.id.clone()).collect();
    let mut groups: HashMap<Option<String>, Vec<Value>> = HashMap::new();
    for (c, s) in &rows {
        if let Some(p) = &c.project_id {
            if !order.contains(p) {
                order.push(p.clone());
            }
        }
        groups.entry(c.project_id.clone()).or_default().push(chat_brief(db, c, s.as_ref())?);
    }
    let mut out = Vec::new();
    for id in order {
        let chats = groups.remove(&Some(id.clone())).unwrap_or_default();
        out.push(json!({ "project": project_json(cfg, &id), "chats": chats }));
    }
    out.push(json!({ "project": null, "chats": groups.remove(&None).unwrap_or_default() }));
    let failed_sends = db.count_audit_since("send_failed", now_secs() - 86_400)?;
    Ok(json!({ "days": days, "groups": out, "failed_sends_24h": failed_sends }))
}

/// Audit log entries, newest first, with chat names resolved.
pub fn audit_json(db: &Db, kind: Option<&str>, before: Option<i64>, limit: usize) -> Result<Value> {
    let mut names: HashMap<String, Option<String>> = HashMap::new();
    let mut entries = Vec::new();
    for e in db.audit_entries(kind, before, limit)? {
        let chat_name = match e.chat_jid.as_deref() {
            Some(jid) => match names.get(jid) {
                Some(n) => n.clone(),
                None => {
                    let n = db.chat(jid)?.map(|c| crate::assist::display_name(&c));
                    names.insert(jid.to_string(), n.clone());
                    n
                }
            },
            None => None,
        };
        entries.push(json!({
            "id": e.id, "ts": e.ts, "kind": e.kind, "chat_jid": e.chat_jid, "chat_name": chat_name, "detail": e.detail,
        }));
    }
    let kinds: Vec<Value> =
        db.audit_kinds()?.into_iter().map(|(kind, count)| json!({ "kind": kind, "count": count })).collect();
    Ok(json!({ "entries": entries, "kinds": kinds }))
}

fn job_json(db: &Db, cfg: &Config, j: &crate::db::JobRow) -> Result<Value> {
    let chat_name = match j.chat_jid.as_deref() {
        Some(c) => db.chat(c)?.map(|c| crate::assist::display_name(&c)),
        None => None,
    };
    Ok(json!({
        "id": j.id,
        "kind": j.kind,
        "project": project_json(cfg, &j.project_id),
        "agent": j.agent_id,
        "chat_jid": j.chat_jid,
        "chat_name": chat_name,
        "requested_by": j.requested_by,
        "question": j.question,
        "parent_id": j.parent_id,
        "thread_id": j.thread_id,
        "has_session": j.session_id.is_some(),
        "status": j.status,
        "reply": j.reply,
        "notes": j.notes,
        "error": j.error,
        "draft_id": j.draft_id,
        "created_at": j.created_at,
        "started_at": j.started_at,
        "finished_at": j.finished_at,
        "branch": j.branch,
        "pr_url": j.pr_url,
        "test_status": j.test_status,
    }))
}

/// Projects that can run agent jobs (they have an agent); `fix` when they may open PRs.
fn agent_projects(cfg: &Config) -> Value {
    Value::Array(
        cfg.projects
            .iter()
            .filter(|p| p.agent.is_some())
            .map(|p| json!({ "id": p.id, "name": p.name, "agent": p.agent, "fix": p.pr.enabled, "base": p.pr.base }))
            .collect(),
    )
}

/// Chats active in the last `days` with their full summaries and open items, chats that need
/// the owner first. `project`: `None` for all, `Some("unassigned")`, or a project id.
pub fn digest_json(db: &Db, cfg: &Config, project: Option<&str>, days: u32) -> Result<Value> {
    let since = now_secs() - i64::from(days) * 86_400;
    let items = crate::assist::digest_items(db, cfg, project, since)?;
    let mut chats = Vec::with_capacity(items.len());
    for (c, s) in &items {
        let mut v = chat_brief(db, c, s.as_ref())?;
        v["attention"] = json!(crate::assist::needs_attention(c));
        v["project"] = c.project_id.as_deref().map_or(Value::Null, |p| project_json(cfg, p));
        v["open_items"] = s
            .as_ref()
            .and_then(|s| serde_json::from_str::<Value>(&s.open_items).ok())
            .filter(Value::is_array)
            .unwrap_or_else(|| json!([]));
        chats.push(v);
    }
    let needs = items.iter().filter(|(c, _)| crate::assist::needs_attention(c)).count();
    Ok(json!({ "days": days, "project": project, "needs": needs, "chats": chats }))
}

/// One chat: metadata, latest summary and a page of messages. Opening the newest page marks
/// the chat as seen.
pub fn chat_json(db: &mut Db, cfg: &Config, jid: &str, before: Option<i64>, limit: usize) -> Result<Option<Value>> {
    let Some(c) = db.chat(jid)? else {
        return Ok(None);
    };
    let summary = db.latest_summary(jid)?;
    let names = db.sender_names(jid)?;
    let messages: Vec<Value> = db
        .messages_page(jid, before, limit)?
        .into_iter()
        .map(|(m, edited, revoked)| {
            let sender = if m.from_me {
                "Me".to_string()
            } else {
                m.sender_name
                    .clone()
                    .or_else(|| names.get(&m.sender_jid).cloned())
                    .unwrap_or_else(|| m.sender_jid.split('@').next().unwrap_or("").to_string())
            };
            json!({
                "id": m.message_id,
                "from_me": m.from_me,
                "sender": sender,
                "sender_jid": m.sender_jid,
                "kind": m.kind,
                "text": if revoked { None } else { m.text },
                "transcript": if revoked { None } else { m.transcript },
                "ts": m.timestamp,
                "edited": edited,
                "revoked": revoked,
            })
        })
        .collect();
    let brief = chat_brief(db, &c, summary.as_ref())?;
    if before.is_none() {
        db.mark_seen(jid, c.last_message_at)?;
    }
    let summary = match &summary {
        Some(s) => json!({
            "text": s.text,
            "open_items": serde_json::from_str::<Value>(&s.open_items).unwrap_or(json!([])),
            "intent": s.intent,
            "full": s.full,
            "model": s.model,
            "created_at": s.created_at,
            "last_message_ts": s.last_message_ts,
            "versions": db.summary_count(jid)?,
        }),
        None => Value::Null,
    };
    Ok(Some(json!({
        "chat": brief,
        "project": c.project_id.as_deref().map(|id| project_json(cfg, id)),
        "project_confidence": c.project_confidence,
        "last_triaged_at": c.last_triaged_at,
        "summary": summary,
        "messages": messages,
        "draft": db.pending_draft(jid)?.as_ref().map(draft_json),
        "projects": cfg.projects.iter().map(|p| json!({ "id": p.id, "name": p.name })).collect::<Vec<_>>(),
        "agent": c.project_id.as_deref().and_then(|id| cfg.project(id)).and_then(|p| p.agent.clone()),
        "fix": c.project_id.as_deref().and_then(|id| cfg.project(id)).is_some_and(|p| p.agent.is_some() && p.pr.enabled),
        "jobs": db.jobs(Some(jid), 5)?.iter().map(|j| job_json(db, cfg, j)).collect::<Result<Vec<_>>>()?,
    })))
}

fn draft_json(d: &DraftRow) -> Value {
    json!({
        "id": d.id,
        "text": d.text,
        "source": d.source,
        "instruction": d.instruction,
        "reply_to": d.reply_to,
        "created_at": d.created_at,
    })
}

/// Approve & Send: send `text` to the chat through the daemon, store it as the owner's
/// message and mark the draft sent. The only place the pilot sends to a contact, and only
/// on the owner's explicit request from the UI.
pub fn send_draft(db: &mut Db, cfg: &Config, body: &Value) -> Result<Response> {
    let jid = chat_param(db, body.get("jid").and_then(Value::as_str))?;
    let text = body.get("text").and_then(Value::as_str).map(str::trim).unwrap_or("");
    if text.is_empty() {
        return Ok(Response::error(400, "nothing to send"));
    }
    if text.chars().count() > 4000 {
        return Ok(Response::error(400, "message too long (max 4000 characters)"));
    }
    if db.chat(&jid)?.is_none() {
        return Ok(Response::error(404, format!("unknown chat {jid}")));
    }
    let draft_id = body.get("draft_id").and_then(Value::as_i64);
    if let Some(id) = draft_id {
        match db.draft(id)? {
            Some(d) if d.chat_jid == jid && d.status == "pending" => {}
            Some(d) if d.status == "sent" => return Ok(Response::error(409, "this draft was already sent")),
            _ => return Ok(Response::error(409, "the draft is no longer pending; reload the chat")),
        }
    }
    let client = DaemonClient::new(&cfg.pilot.whatsrust_url, cfg.whatsrust_token())?;
    let message_id = match client.send_text(&jid, text) {
        Ok(id) => id,
        Err(e) => {
            let error = format!("{e:#}");
            db.audit_send_failure(&jid, "ui", &error, text, json!({ "draft_id": draft_id }))?;
            return Ok(Response::error(502, format!("send failed: {error}")));
        }
    };
    db.insert_message(
        &Message {
            message_id: message_id.clone(),
            chat_jid: jid.clone(),
            sender_jid: cfg.self_chat(),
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
    if let Some(id) = draft_id {
        db.mark_draft_sent(id, text, &message_id)?;
    }
    db.mark_seen(&jid, now_secs())?;
    db.audit(
        "send",
        Some(&jid),
        &json!({ "draft_id": draft_id, "message_id": message_id, "chars": text.chars().count() }),
    )?;
    info!(chat = %jid, draft = ?draft_id, "message sent from the UI");
    Ok(Response::ok(json!({ "ok": true, "message_id": message_id })))
}

/// The effective config, without secrets.
pub fn settings_json(cfg: &Config, handle: &ConfigHandle) -> Value {
    json!({
        "config_path": handle.path().map(|p| p.display().to_string()),
        "config_error": handle.last_error(),
        "pilot": {
            "whatsrust_url": cfg.pilot.whatsrust_url,
            "bind": cfg.pilot.bind,
            "db": cfg.pilot.db.display().to_string(),
            "owner_jids": cfg.pilot.owner_jids,
            "ui_token": cfg.pilot.ui_token_env.is_some(),
        },
        "ingest": {
            "backfill_days": cfg.ingest.backfill_days,
            "resync_secs": cfg.ingest.resync_secs,
        },
        "triage": {
            "enabled": cfg.triage.enabled,
            "debounce_secs": cfg.triage.debounce_secs,
            "confidence_threshold": cfg.triage.confidence_threshold,
            "max_age_hours": cfg.triage.max_age_hours,
            "context_messages": cfg.triage.context_messages,
            "full_resummary_every": cfg.triage.full_resummary_every,
            "include_groups": cfg.triage.include_groups,
            "classify_unassigned": cfg.triage.classify_unassigned,
        },
        "llm": {
            "base_url": cfg.llm.base_url,
            "model": cfg.llm.model,
            "api_key_env": cfg.llm.api_key_env,
            "key_found": cfg.llm_api_key().is_some(),
            "reasoning_effort": cfg.llm.reasoning_effort,
            "max_daily_tokens": cfg.llm.max_daily_tokens,
            "max_daily_usd": cfg.llm.max_daily_usd,
            "priced": cfg.llm.cost_usd(0, 0).is_some(),
            "timeout_secs": cfg.llm.timeout_secs,
        },
        "projects": cfg.projects.iter().map(|p| json!({
            "id": p.id,
            "name": p.name,
            "description": p.description,
            "workdir": p.workdir.display().to_string(),
            "automation": p.automation,
            "chats": p.chats,
            "labels": p.labels,
            "keywords": p.keywords,
            "agent": p.agent,
            "pr": p.pr.enabled,
            "pr_base": p.pr.base,
            "test_command": p.pr.test_command,
            "brief": p.brief.as_ref().map(|b| b.display().to_string()),
        })).collect::<Vec<_>>(),
        "senders": cfg.senders.iter().map(|s| json!({ "jid": s.jid, "name": s.name, "allow": s.allow })).collect::<Vec<_>>(),
        "agents": cfg.agents.iter().map(|a| json!({
            "id": a.id, "kind": a.kind, "model": a.model, "timeout_secs": a.timeout_secs,
            "api_key_env": a.api_key_env, "command": a.command,
        })).collect::<Vec<_>>(),
        "jobs": {
            "worktree_dir": cfg.jobs.worktree_dir().display().to_string(),
            "max_concurrent": cfg.jobs.max_concurrent,
            "ask_timeout_secs": cfg.jobs.ask_timeout_secs,
            "fix_timeout_secs": cfg.jobs.fix_timeout_secs,
        },
        "editable": handle.path().is_some(),
        "commands": crate::config::COMMANDS,
        "agent_kinds": crate::config::AGENT_KINDS,
    })
}

pub fn usage_json(db: &Db, cfg: &Config) -> Result<Value> {
    let today = db.usage_on(&utc_day(now_secs()))?;
    let row = |u: &crate::db::UsageRow| {
        json!({
            "day": u.day,
            "calls": u.calls,
            "prompt_tokens": u.prompt_tokens,
            "completion_tokens": u.completion_tokens,
            "usd": u.usd,
        })
    };
    Ok(json!({
        "today": row(&today),
        "max_daily_tokens": cfg.llm.max_daily_tokens,
        "max_daily_usd": cfg.llm.max_daily_usd,
        "priced": cfg.llm.cost_usd(0, 0).is_some(),
        "days": db.usage(30)?.iter().map(row).collect::<Vec<_>>(),
    }))
}

/// Read one HTTP/1.1 request (head + `Content-Length` body).
pub fn read_request(stream: &TcpStream) -> Result<Request> {
    let mut reader = BufReader::new(stream);
    let mut head = Vec::new();
    loop {
        let n = reader.read_until(b'\n', &mut head)?;
        if n == 0 {
            bail!("connection closed before the request head ended");
        }
        if head.len() > MAX_HEAD {
            bail!("request head too large");
        }
        if head.ends_with(b"\r\n\r\n") || head.ends_with(b"\n\n") {
            break;
        }
    }
    let mut req = parse_head(std::str::from_utf8(&head).context("request head is not UTF-8")?)?;
    let len: usize = req.header("content-length").map_or(Ok(0), str::parse).context("bad Content-Length")?;
    if len > MAX_BODY {
        bail!("request body too large");
    }
    req.body = vec![0; len];
    reader.read_exact(&mut req.body)?;
    Ok(req)
}

pub fn parse_head(head: &str) -> Result<Request> {
    let mut lines = head.lines();
    let first = lines.next().ok_or_else(|| anyhow!("empty request"))?;
    let mut parts = first.split_whitespace();
    let (Some(method), Some(target), Some(version)) = (parts.next(), parts.next(), parts.next()) else {
        bail!("malformed request line");
    };
    if !version.starts_with("HTTP/1.") {
        bail!("unsupported HTTP version");
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut req = Request { method: method.to_string(), path: percent_decode(path), ..Default::default() };
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        req.query.insert(percent_decode(k), percent_decode(v));
    }
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            req.headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Ok(req)
}

/// Decode `%XX` escapes and `+` (as space). Invalid escapes are kept as-is.
pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
                match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(b) => {
                        out.push(b);
                        i += 2;
                    }
                    None => out.push(b'%'),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn write_response(mut stream: TcpStream, resp: Response) -> Result<()> {
    let reason = match resp.status {
        200 => "OK",
        303 => "See Other",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n\
         Connection: close\r\n{SECURITY_HEADERS}{}\r\n",
        resp.status,
        resp.content_type,
        resp.body.len(),
        resp.extra_headers
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(&resp.body)?;
    stream.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Message, Source};

    const CFG: &str = r#"
[pilot]
owner_jids = ["5577991229001@s.whatsapp.net"]

[[projects]]
id = "shop"
name = "Shop"
workdir = "."
"#;

    fn web(token: Option<&str>) -> Web {
        let cfg = ConfigHandle::fixed(Config::parse(CFG).unwrap());
        let mut w = Web::new(cfg).unwrap();
        w.token = token.map(str::to_string);
        w
    }

    fn req(method: &str, target: &str, headers: &[(&str, &str)]) -> Request {
        let mut raw = format!("{method} {target} HTTP/1.1\r\n");
        for (k, v) in headers {
            raw.push_str(&format!("{k}: {v}\r\n"));
        }
        parse_head(&raw).unwrap()
    }

    #[test]
    fn parses_request_heads() {
        let r =
            req("GET", "/api/chat?jid=5511%40s.whatsapp.net&q=a+b", &[("Host", "127.0.0.1:7280"), ("X-Pilot", "1")]);
        assert_eq!(r.path, "/api/chat");
        assert_eq!(r.query["jid"], "5511@s.whatsapp.net");
        assert_eq!(r.query["q"], "a b");
        assert_eq!(r.header("x-pilot"), Some("1"));
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz%41"), "%zzA");
        assert!(parse_head("GET /\r\n").is_err());
    }

    #[test]
    fn loopback_checks_host_and_post_header() {
        let w = web(None);
        assert!(w.check_access(&req("GET", "/", &[("Host", "127.0.0.1:7280")])).is_none());
        assert!(w.check_access(&req("GET", "/", &[("Host", "localhost:7280")])).is_none());
        let rebinding = w.check_access(&req("GET", "/api/inbox", &[("Host", "evil.example:7280")])).unwrap();
        assert_eq!(rebinding.status, 403);
        let csrf = w.check_access(&req("POST", "/api/chat/project", &[("Host", "127.0.0.1:7280")])).unwrap();
        assert_eq!(csrf.status, 403);
        assert!(w
            .check_access(&req("POST", "/api/chat/project", &[("Host", "127.0.0.1:7280"), ("X-Pilot", "1")]))
            .is_none());
    }

    #[test]
    fn token_via_header_cookie_or_signin_link() {
        let w = web(Some("s3cret"));
        assert_eq!(w.check_access(&req("GET", "/api/inbox", &[])).unwrap().status, 401);
        assert!(w.check_access(&req("GET", "/api/inbox", &[("Authorization", "Bearer s3cret")])).is_none());
        assert!(w.check_access(&req("GET", "/api/inbox", &[("Cookie", "a=b; pilot_token=s3cret")])).is_none());
        assert_eq!(w.check_access(&req("GET", "/api/inbox", &[("Cookie", "pilot_token=nope")])).unwrap().status, 401);
        let signin = w.check_access(&req("GET", "/?token=s3cret", &[])).unwrap();
        assert_eq!(signin.status, 303);
        assert!(signin.extra_headers.contains("HttpOnly; SameSite=Strict"));
        assert_eq!(w.check_access(&req("GET", "/?token=wrong", &[])).unwrap().status, 401);
    }

    #[test]
    fn non_loopback_without_token_is_refused() {
        let raw = CFG.replace(
            "[pilot]\n",
            "[pilot]\nbind = \"0.0.0.0:7280\"\nui_token_env = \"PILOT_TEST_TOKEN_THAT_IS_NOT_SET\"\n",
        );
        let cfg = ConfigHandle::fixed(Config::parse(&raw).unwrap());
        let err = Web::new(cfg).err().unwrap().to_string();
        assert!(err.contains("needs a token"), "{err}");
    }

    #[test]
    fn inbox_groups_and_chat_marks_seen() {
        let cfg = Config::parse(CFG).unwrap();
        let mut db = Db::open_in_memory().unwrap();
        let now = now_secs();
        for (id, chat, ts) in [("A", "1@s.whatsapp.net", now - 50), ("B", "2@s.whatsapp.net", now - 10)] {
            db.insert_message(
                &Message {
                    message_id: id.into(),
                    chat_jid: chat.into(),
                    sender_jid: chat.into(),
                    sender_name: Some("Ana".into()),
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
        db.set_project("1@s.whatsapp.net", Some("shop"), ProjectSource::Manual, None).unwrap();
        db.set_project("2@s.whatsapp.net", Some("gone"), ProjectSource::Ai, Some(0.9)).unwrap();
        db.insert_message(
            &Message {
                message_id: "C".into(),
                chat_jid: "3@s.whatsapp.net".into(),
                sender_jid: "3@s.whatsapp.net".into(),
                sender_name: None,
                from_me: true,
                kind: "text".into(),
                text: None,
                media_path: None,
                transcript: None,
                timestamp: now,
            },
            Source::Live,
        )
        .unwrap();

        let inbox = inbox_json(&db, &cfg, 7).unwrap();
        let groups = inbox["groups"].as_array().unwrap();
        let ids: Vec<Value> = groups.iter().map(|g| g["project"]["id"].clone()).collect();
        assert_eq!(ids, vec![json!("shop"), json!("gone"), Value::Null]);
        assert_eq!(groups[1]["project"]["configured"], false);
        assert_eq!(groups[0]["chats"][0]["unread"], 1);
        assert_eq!(groups[2]["chats"][0]["unread"], 0, "own messages are never unread");

        let chat = chat_json(&mut db, &cfg, "1@s.whatsapp.net", None, 50).unwrap().unwrap();
        assert_eq!(chat["messages"][0]["sender"], "Ana");
        assert_eq!(chat["project"]["name"], "Shop");
        assert_eq!(chat["chat"]["unread"], 1, "count is from before this view");
        let inbox = inbox_json(&db, &cfg, 7).unwrap();
        assert_eq!(inbox["groups"][0]["chats"][0]["unread"], 0, "viewing marks the chat seen");
        assert!(chat_json(&mut db, &cfg, "9@s.whatsapp.net", None, 50).unwrap().is_none());
    }
}
