//! whatsrust-pilot: companion service for the whatsrust daemon.
//!
//! Design: `docs/plans/2026-12-07-whatsrust-pilot-design.md`. Mirrors the conversation
//! history into `pilot.db` and triages chats (project, summary, intent) with an
//! OpenAI-compatible LLM. Serves the web UI on `pilot.bind`. Runs `/ask` agent jobs.

mod agents;
mod assist;
mod commands;
mod config;
mod db;
mod fix;
mod http;
mod ingest;
mod jobs;
mod llm;
mod settings;
mod triage;
mod web;

use std::path::PathBuf;

use anyhow::{bail, Result};
use serde_json::Value;
use tracing_subscriber::EnvFilter;

use crate::config::{bare_jid, normalize_jid, ConfigHandle};
use crate::db::{now_secs, Db, ProjectSource};
use crate::http::DaemonClient;
use crate::ingest::Ingest;
use crate::triage::{format_ts, utc_day, Outcome, Triage};

const USAGE: &str = "\
whatsrust-pilot — summaries, project tagging and agent jobs on top of whatsrust

USAGE:
    whatsrust-pilot [--config <path>] <command>

COMMANDS:
    run                   Backfill, follow the daemon's event stream, triage chats, run
                          WhatsApp /commands and serve the web UI on pilot.bind (default)
    ui                    Serve only the web UI (no ingest or triage)
    backfill              Backfill history once and exit
    chats [N]             List the N most recently active chats (default 20)
    messages <jid> [N]    Show the last N messages of a chat (default 20)
    inbox [N]             Triaged chats of the last triage.max_age_hours: project, intent, summary
    summary <jid>         Latest summary and open items of a chat
    triage <jid>          Triage a chat now (ignores filters and the daily cap)
    tag <jid> <project|none>   Set a chat's project manually (`none` clears it)
    usage [days]          LLM calls, tokens and cost per day (default 7)
    check-config          Validate the config file and exit

OPTIONS:
    --config <path>   Config file (default: pilot.toml, or $PILOT_CONFIG)

The daemon API token is read from the variable named by pilot.whatsrust_token_env
(default WHATSRUST_API_TOKEN); the LLM key from llm.api_key_env, in the environment or a
.env file. Set RUST_LOG=debug for verbose logs.";

fn main() {
    if let Err(e) = real_main() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn real_main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .with_writer(std::io::stderr)
        .init();

    let mut args = std::env::args().skip(1);
    let mut config_path =
        std::env::var_os("PILOT_CONFIG").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("pilot.toml"));
    let mut rest = Vec::new();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" | "-c" => match args.next() {
                Some(p) => config_path = PathBuf::from(p),
                None => bail!("--config needs a path"),
            },
            "-h" | "--help" | "help" => {
                println!("{USAGE}");
                return Ok(());
            }
            _ => rest.push(arg),
        }
    }
    let command = rest.first().map(String::as_str).unwrap_or("run");
    let arg = |i: usize| rest.get(i).map(String::as_str);

    let handle = ConfigHandle::load(&config_path)?;
    let cfg = handle.current();
    let open_db = || Db::open(&cfg.pilot.db);
    // Accept phone numbers, full JIDs and @lid JIDs that were merged into a phone chat.
    let chat_arg = |db: &Db, i: usize, usage: &str| -> Result<String> {
        let Some(raw) = arg(i) else { bail!("usage: {usage}") };
        let jid = if raw.ends_with("@g.us") { normalize_jid(raw) } else { bare_jid(raw) };
        db.canonical(&jid)
    };

    match command {
        "check-config" => {
            println!(
                "{} is valid: {} project(s), {} agent(s), {} sender(s); database {}",
                config_path.display(),
                cfg.projects.len(),
                cfg.agents.len(),
                cfg.senders.len(),
                cfg.pilot.db.display()
            );
            match cfg.llm_api_key() {
                Some(_) => {
                    println!("LLM: {} at {} (key from {})", cfg.llm.model, cfg.llm.base_url, cfg.llm.api_key_env)
                }
                None => println!(
                    "LLM: no key found in {} (environment or .env); triage will only apply project rules",
                    cfg.llm.api_key_env
                ),
            }
            Ok(())
        }
        "backfill" => {
            let mut ingest = Ingest::new(handle.clone(), open_db()?)?;
            let stored = ingest.backfill()?;
            let named = ingest.refresh_group_names()?;
            let (messages, chats, from_me) = ingest.db().counts()?;
            println!("stored {stored} new message(s); named {named} group(s); now {messages} messages ({from_me} from you) in {chats} chats");
            Ok(())
        }
        "chats" => {
            let limit = arg(1).and_then(|n| n.parse().ok()).unwrap_or(20);
            for c in open_db()?.list_chats(limit)? {
                println!(
                    "{:<40} {:>6} msgs  last {}  {}{}",
                    c.chat_jid,
                    c.message_count,
                    format_ts(c.last_message_at),
                    c.name.as_deref().unwrap_or("-"),
                    c.project_id.map(|p| format!("  [{p}]")).unwrap_or_default()
                );
            }
            Ok(())
        }
        "messages" => {
            let db = open_db()?;
            let chat = chat_arg(&db, 1, "messages <jid> [N]")?;
            let limit = arg(2).and_then(|n| n.parse().ok()).unwrap_or(20);
            for (m, edited, revoked) in db.recent_messages(&chat, limit)? {
                let who = if m.from_me {
                    "me".to_string()
                } else {
                    m.sender_name.clone().unwrap_or_else(|| m.sender_jid.clone())
                };
                let flags = match (edited, revoked) {
                    (_, true) => " [deleted]",
                    (true, false) => " [edited]",
                    _ => "",
                };
                println!(
                    "{} {:<24} {:<8} {}{}  ({})",
                    format_ts(m.timestamp),
                    who,
                    m.kind,
                    m.text.as_deref().unwrap_or(""),
                    flags,
                    m.message_id
                );
            }
            Ok(())
        }
        "inbox" => {
            let limit = arg(1).and_then(|n| n.parse().ok()).unwrap_or(30);
            let since = now_secs() - cfg.triage.max_age_hours as i64 * 3600;
            let rows = open_db()?.inbox(since, limit)?;
            if rows.is_empty() {
                println!("no chats active in the last {} hours", cfg.triage.max_age_hours);
            }
            for (c, s) in rows {
                let project = match (&c.project_id, &c.suggested_project_id) {
                    (Some(p), _) => format!("[{p}]"),
                    (None, Some(s)) => format!("[unassigned, maybe {s} {:.2}]", c.suggested_confidence.unwrap_or(0.0)),
                    (None, None) => "[unassigned]".into(),
                };
                let intent = match c.intent.as_deref() {
                    Some("none") | None => String::new(),
                    Some(i) => format!(" <{i}>"),
                };
                println!(
                    "{} {}{}  {} ({})",
                    format_ts(c.last_message_at),
                    project,
                    intent,
                    c.name.as_deref().unwrap_or("-"),
                    c.chat_jid
                );
                match s {
                    Some(s) => println!("    {}", one_line(&s.text, 200)),
                    None => println!("    (not summarized yet)"),
                }
            }
            Ok(())
        }
        "summary" => {
            let db = open_db()?;
            let chat = chat_arg(&db, 1, "summary <jid>")?;
            print_summary(&db, &chat)
        }
        "triage" => {
            let db = open_db()?;
            let chat = chat_arg(&db, 1, "triage <jid>")?;
            let client = DaemonClient::new(&cfg.pilot.whatsrust_url, cfg.whatsrust_token()).ok();
            let mut t = Triage::new(handle.clone(), db, client);
            match t.triage_chat(&chat, true)? {
                Outcome::Skipped(reason) => println!("skipped: {reason}"),
                Outcome::Triaged { .. } => print_summary(t.db(), &chat)?,
            }
            Ok(())
        }
        "tag" => {
            let mut db = open_db()?;
            let chat = chat_arg(&db, 1, "tag <jid> <project|none>")?;
            let Some(project) = arg(2) else { bail!("usage: tag <jid> <project|none>") };
            if db.chat(&chat)?.is_none() {
                bail!("unknown chat {chat}");
            }
            if project == "none" {
                db.set_project(&chat, None, ProjectSource::Manual, None)?;
                println!("{chat}: project cleared; the classifier may assign one again");
            } else {
                if cfg.project(project).is_none() {
                    let ids: Vec<&str> = cfg.projects.iter().map(|p| p.id.as_str()).collect();
                    bail!("unknown project {project:?} (configured: {})", ids.join(", "));
                }
                db.set_project(&chat, Some(project), ProjectSource::Manual, None)?;
                println!("{chat}: project set to {project} (manual; the classifier will not change it)");
            }
            Ok(())
        }
        "usage" => {
            let days = arg(1).and_then(|n| n.parse().ok()).unwrap_or(7);
            let db = open_db()?;
            let today = db.usage_on(&utc_day(now_secs()))?;
            println!(
                "today: {} of {} tokens{}",
                today.prompt_tokens + today.completion_tokens,
                cfg.llm.max_daily_tokens,
                if cfg.llm.cost_usd(0, 0).is_some() {
                    format!(", ${:.4} of ${:.2}", today.usd, cfg.llm.max_daily_usd)
                } else {
                    " (set llm.price_in_per_mtok / price_out_per_mtok to track cost)".into()
                }
            );
            for u in db.usage(days)? {
                println!(
                    "{}  {:>5} calls  {:>9} in  {:>8} out  ${:.4}",
                    u.day, u.calls, u.prompt_tokens, u.completion_tokens, u.usd
                );
            }
            Ok(())
        }
        "run" => {
            let tx = triage::spawn_worker(
                handle.clone(),
                open_db()?,
                DaemonClient::new(&cfg.pilot.whatsrust_url, cfg.whatsrust_token()).ok(),
            );
            if cfg.llm_api_key().is_none() {
                tracing::warn!(
                    key = %cfg.llm.api_key_env,
                    "no LLM API key found; triage will only apply project rules"
                );
            }
            jobs::spawn_runner(
                handle.clone(),
                DaemonClient::new(&cfg.pilot.whatsrust_url, cfg.whatsrust_token()).ok(),
            )?;
            web::Web::new(handle.clone())?.spawn()?;
            let commands = commands::spawn_worker(
                handle.clone(),
                open_db()?,
                DaemonClient::new(&cfg.pilot.whatsrust_url, cfg.whatsrust_token())?,
            );
            let mut ingest = Ingest::new(handle.clone(), open_db()?)?.with_notify(tx).with_commands(commands);
            ingest.run()
        }
        "ui" => {
            web::Web::new(handle.clone())?.spawn()?;
            loop {
                std::thread::park();
            }
        }
        other => bail!("unknown command {other:?}\n\n{USAGE}"),
    }
}

fn print_summary(db: &Db, chat: &str) -> Result<()> {
    let Some(c) = db.chat(chat)? else { bail!("unknown chat {chat}") };
    println!("{} ({})", c.name.as_deref().unwrap_or("-"), c.chat_jid);
    match (&c.project_id, &c.project_source) {
        (Some(p), src) => println!(
            "project: {p} ({}{})",
            src.as_deref().unwrap_or("?"),
            c.project_confidence.map(|x| format!(", {x:.2}")).unwrap_or_default()
        ),
        (None, _) => match &c.suggested_project_id {
            Some(s) => println!("project: unassigned (suggested {s}, {:.2})", c.suggested_confidence.unwrap_or(0.0)),
            None => println!("project: unassigned"),
        },
    }
    println!("intent: {}", c.intent.as_deref().unwrap_or("-"));
    let Some(s) = db.latest_summary(chat)? else {
        println!("\n(not summarized yet: run `triage {chat}`)");
        return Ok(());
    };
    println!(
        "\n{}\n\n(summary v{} · {} · up to {} · {})",
        s.text,
        s.id,
        if s.full { "full" } else { "incremental" },
        format_ts(s.last_message_ts),
        s.model
    );
    let items: Vec<Value> = serde_json::from_str(&s.open_items).unwrap_or_default();
    if !items.is_empty() {
        println!("\nopen items:");
        for i in items {
            let who = match i.get("who").and_then(Value::as_str) {
                Some("me") => " (me)",
                Some("them") => " (them)",
                _ => "",
            };
            println!(
                "  - [{}]{} {}",
                i.get("kind").and_then(Value::as_str).unwrap_or("todo"),
                who,
                i.get("text").and_then(Value::as_str).unwrap_or("")
            );
        }
    }
    Ok(())
}

fn one_line(s: &str, max: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        flat
    } else {
        format!("{}…", flat.chars().take(max).collect::<String>())
    }
}
