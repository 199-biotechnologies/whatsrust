//! whatsrust-pilot: companion service for the whatsrust daemon.
//!
//! Design: `docs/plans/2026-12-07-whatsrust-pilot-design.md`. Phase 1 mirrors the
//! conversation history into `pilot.db`; triage, the web UI and agent jobs come next.

mod config;
mod db;
mod http;
mod ingest;

use std::path::PathBuf;

use anyhow::{bail, Result};
use tracing_subscriber::EnvFilter;

use crate::config::Config;
use crate::db::Db;
use crate::ingest::Ingest;

const USAGE: &str = "\
whatsrust-pilot — summaries, project tagging and agent jobs on top of whatsrust

USAGE:
    whatsrust-pilot [--config <path>] <command>

COMMANDS:
    run            Backfill history, then follow the daemon's event stream (default)
    backfill       Backfill history once and exit
    chats [N]      List the N most recently active chats (default 20)
    messages <jid> [N]  Show the last N messages of a chat (default 20)
    check-config   Validate the config file and exit

OPTIONS:
    --config <path>   Config file (default: pilot.toml, or $PILOT_CONFIG)

The daemon API token is read from the variable named by pilot.whatsrust_token_env
(default WHATSRUST_API_TOKEN). Set RUST_LOG=debug for verbose logs.";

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
    let mut config_path = std::env::var_os("PILOT_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("pilot.toml"));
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

    let cfg = Config::load(&config_path)?;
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
            Ok(())
        }
        "backfill" => {
            let db = Db::open(&cfg.pilot.db)?;
            let mut ingest = Ingest::new(cfg, db)?;
            let stored = ingest.backfill()?;
            let named = ingest.refresh_group_names()?;
            let (messages, chats, from_me) = ingest.db().counts()?;
            println!("stored {stored} new message(s); named {named} group(s); now {messages} messages ({from_me} from you) in {chats} chats");
            Ok(())
        }
        "chats" => {
            let limit = rest.get(1).and_then(|n| n.parse().ok()).unwrap_or(20);
            let db = Db::open(&cfg.pilot.db)?;
            for c in db.list_chats(limit)? {
                println!(
                    "{:<40} {:>6} msgs  last {}  {}{}",
                    c.chat_jid,
                    c.message_count,
                    c.last_message_at,
                    c.name.as_deref().unwrap_or("-"),
                    c.project_id.map(|p| format!("  [{p}]")).unwrap_or_default()
                );
            }
            Ok(())
        }
        "messages" => {
            let Some(chat) = rest.get(1) else { bail!("usage: messages <chat_jid> [N]") };
            let chat = config::normalize_jid(chat);
            let limit = rest.get(2).and_then(|n| n.parse().ok()).unwrap_or(20);
            let db = Db::open(&cfg.pilot.db)?;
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
                    m.timestamp,
                    who,
                    m.kind,
                    m.text.as_deref().unwrap_or(""),
                    flags,
                    m.message_id
                );
            }
            Ok(())
        }
        "run" => {
            let db = Db::open(&cfg.pilot.db)?;
            let mut ingest = Ingest::new(cfg, db)?;
            ingest.run()
        }
        other => bail!("unknown command {other:?}\n\n{USAGE}"),
    }
}
