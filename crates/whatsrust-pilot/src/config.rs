//! `pilot.toml`: loading, defaults and validation.
//!
//! The whole file is parsed and validated from phase 1 on, but triage (LLM), projects,
//! senders and agents are only acted on from phase 2, hence the dead-code allowance.
#![allow(dead_code)]

use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

/// Commands a sender can be allowed to run.
pub const COMMANDS: &[&str] = &["resume", "digest", "draft", "ask", "fix", "tag", "jobs", "cancel"];

/// Agent adapters the pilot knows how to drive.
pub const AGENT_KINDS: &[&str] = &["claude", "codex", "agy", "generic"];

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub pilot: PilotSection,
    #[serde(default)]
    pub ingest: IngestSection,
    #[serde(default)]
    pub llm: LlmSection,
    #[serde(default)]
    pub senders: Vec<Sender>,
    #[serde(default)]
    pub projects: Vec<Project>,
    #[serde(default)]
    pub agents: Vec<Agent>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PilotSection {
    /// Base URL of the whatsrust daemon API, e.g. `http://127.0.0.1:7270`.
    #[serde(default = "default_whatsrust_url")]
    pub whatsrust_url: String,
    /// Environment variable holding the daemon's API token (`WHATSRUST_API_TOKEN`).
    #[serde(default = "default_whatsrust_token_env")]
    pub whatsrust_token_env: String,
    /// Pilot database path (relative paths resolve against the config file's folder).
    #[serde(default = "default_db")]
    pub db: PathBuf,
    /// Address the web UI listens on (phase 3).
    #[serde(default = "default_bind")]
    pub bind: String,
    /// Environment variable holding the web UI token; required when `bind` is not loopback.
    pub ui_token_env: Option<String>,
    /// The owner's own JIDs (phone JID and, if known, LID). Used to mark messages as from-me.
    pub owner_jids: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IngestSection {
    /// How far back to backfill history on first start.
    #[serde(default = "default_backfill_days")]
    pub backfill_days: u32,
    /// Seconds without any SSE data (heartbeats included) before reconnecting.
    #[serde(default = "default_stream_idle_secs")]
    pub stream_idle_secs: u64,
    /// How often to re-read history while streaming, to catch WhatsApp history sync.
    #[serde(default = "default_resync_secs")]
    pub resync_secs: u64,
}

impl Default for IngestSection {
    fn default() -> Self {
        Self {
            backfill_days: default_backfill_days(),
            stream_idle_secs: default_stream_idle_secs(),
            resync_secs: default_resync_secs(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LlmSection {
    #[serde(default = "default_llm_base_url")]
    pub base_url: String,
    #[serde(default = "default_llm_api_key_env")]
    pub api_key_env: String,
    #[serde(default = "default_llm_model")]
    pub model: String,
    /// Hard daily spending cap for automatic triage, in USD.
    #[serde(default = "default_max_daily_usd")]
    pub max_daily_usd: f64,
}

impl Default for LlmSection {
    fn default() -> Self {
        Self {
            base_url: default_llm_base_url(),
            api_key_env: default_llm_api_key_env(),
            model: default_llm_model(),
            max_daily_usd: default_max_daily_usd(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sender {
    pub jid: String,
    #[serde(default)]
    pub name: Option<String>,
    pub allow: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub workdir: PathBuf,
    /// Context file inside `workdir`, used for reply drafts.
    #[serde(default)]
    pub brief: Option<PathBuf>,
    /// Chats that always belong to this project.
    #[serde(default)]
    pub chats: Vec<String>,
    /// WhatsApp labels that imply this project.
    #[serde(default)]
    pub labels: Vec<String>,
    /// Hints for the classifier.
    #[serde(default)]
    pub keywords: Vec<String>,
    /// 0 = store only, 1 = tag + summary, 2 = + drafts, 3 = + read-only agent answers.
    #[serde(default = "default_automation")]
    pub automation: u8,
    /// Agent id used for `/ask` and `/fix`.
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub pr: PrSettings,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_base_branch")]
    pub base: String,
    /// Optional test command run in the worktree before opening a PR.
    #[serde(default)]
    pub test_command: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Agent {
    pub id: String,
    /// Adapter: one of [`AGENT_KINDS`].
    pub kind: String,
    /// Executable; defaults to the adapter's usual command name.
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default = "default_agent_timeout")]
    pub timeout_secs: u64,
    /// Use an API key from this environment variable instead of the CLI's own login.
    #[serde(default)]
    pub api_key_env: Option<String>,
}

fn default_whatsrust_url() -> String {
    "http://127.0.0.1:7270".into()
}
fn default_whatsrust_token_env() -> String {
    "WHATSRUST_API_TOKEN".into()
}
fn default_db() -> PathBuf {
    PathBuf::from("pilot.db")
}
fn default_bind() -> String {
    "127.0.0.1:7280".into()
}
fn default_backfill_days() -> u32 {
    7
}
fn default_resync_secs() -> u64 {
    300
}
fn default_stream_idle_secs() -> u64 {
    90
}
fn default_llm_base_url() -> String {
    "https://generativelanguage.googleapis.com/v1beta/openai".into()
}
fn default_llm_api_key_env() -> String {
    "GEMINI_API_KEY".into()
}
fn default_llm_model() -> String {
    "gemini-3.5-flash".into()
}
fn default_max_daily_usd() -> f64 {
    2.0
}
fn default_automation() -> u8 {
    1
}
fn default_base_branch() -> String {
    "main".into()
}
fn default_agent_timeout() -> u64 {
    1800
}

impl Config {
    /// Read, parse and validate a config file. Relative paths are resolved against its folder.
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read config {}", path.display()))?;
        let mut cfg = Self::parse(&raw).with_context(|| format!("invalid config {}", path.display()))?;
        let base = path.parent().unwrap_or_else(|| Path::new("."));
        if cfg.pilot.db.is_relative() {
            cfg.pilot.db = base.join(&cfg.pilot.db);
        }
        cfg.validate_paths()?;
        Ok(cfg)
    }

    /// Parse and run the checks that don't touch the filesystem.
    pub fn parse(raw: &str) -> Result<Self> {
        let cfg: Config = toml::from_str(raw)?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<()> {
        let mut errors = Vec::new();

        if !self.pilot.whatsrust_url.starts_with("http://") {
            errors.push(format!(
                "pilot.whatsrust_url must start with http:// (got {:?})",
                self.pilot.whatsrust_url
            ));
        }
        match self.pilot.bind.parse::<SocketAddr>() {
            Ok(addr) if !addr.ip().is_loopback() && self.pilot.ui_token_env.is_none() => errors.push(
                "pilot.ui_token_env is required when pilot.bind is not a loopback address".into(),
            ),
            Ok(_) => {}
            Err(_) => errors.push(format!("pilot.bind is not an ip:port address ({:?})", self.pilot.bind)),
        }
        if self.pilot.owner_jids.is_empty() {
            errors.push("pilot.owner_jids must list at least your own JID".into());
        }
        for jid in &self.pilot.owner_jids {
            if !jid.contains('@') {
                errors.push(format!("pilot.owner_jids: {jid:?} is not a full JID (missing @)"));
            }
        }
        if !self.llm.max_daily_usd.is_finite() || self.llm.max_daily_usd < 0.0 {
            errors.push("llm.max_daily_usd must be zero or positive".into());
        }

        for s in &self.senders {
            if !s.jid.contains('@') {
                errors.push(format!("senders: {:?} is not a full JID (missing @)", s.jid));
            }
            for cmd in &s.allow {
                if !COMMANDS.contains(&cmd.as_str()) {
                    errors.push(format!(
                        "senders {:?}: unknown command {cmd:?} (known: {})",
                        s.jid,
                        COMMANDS.join(", ")
                    ));
                }
            }
        }

        let mut agent_ids = HashSet::new();
        for a in &self.agents {
            if !agent_ids.insert(a.id.as_str()) {
                errors.push(format!("agents: duplicate id {:?}", a.id));
            }
            if !AGENT_KINDS.contains(&a.kind.as_str()) {
                errors.push(format!(
                    "agents {:?}: unknown kind {:?} (known: {})",
                    a.id,
                    a.kind,
                    AGENT_KINDS.join(", ")
                ));
            }
            if a.kind == "generic" && a.command.is_none() {
                errors.push(format!("agents {:?}: kind \"generic\" needs a command", a.id));
            }
        }

        let mut project_ids = HashSet::new();
        for p in &self.projects {
            if p.id.is_empty() || !p.id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
                errors.push(format!("projects: id {:?} must be non-empty and use only a-z, 0-9, - or _", p.id));
            }
            if !project_ids.insert(p.id.as_str()) {
                errors.push(format!("projects: duplicate id {:?}", p.id));
            }
            if p.automation > 3 {
                errors.push(format!("projects {:?}: automation must be 0-3", p.id));
            }
            if let Some(agent) = &p.agent {
                if !agent_ids.contains(agent.as_str()) {
                    errors.push(format!("projects {:?}: agent {agent:?} is not defined in [[agents]]", p.id));
                }
            }
            if p.automation >= 3 && p.agent.is_none() {
                errors.push(format!("projects {:?}: automation 3 needs an agent", p.id));
            }
            if p.pr.enabled && p.agent.is_none() {
                errors.push(format!("projects {:?}: pr.enabled needs an agent", p.id));
            }
            for jid in &p.chats {
                if !jid.contains('@') {
                    errors.push(format!("projects {:?}: chat {jid:?} is not a full JID (missing @)", p.id));
                }
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            bail!("{}", errors.join("\n"))
        }
    }

    fn validate_paths(&self) -> Result<()> {
        let mut errors = Vec::new();
        for p in &self.projects {
            if !p.workdir.is_dir() {
                errors.push(format!("projects {:?}: workdir {} does not exist", p.id, p.workdir.display()));
                continue;
            }
            if p.pr.enabled && !p.workdir.join(".git").exists() {
                errors.push(format!(
                    "projects {:?}: pr.enabled but {} is not a git repository",
                    p.id,
                    p.workdir.display()
                ));
            }
            if let Some(brief) = &p.brief {
                if !p.workdir.join(brief).is_file() {
                    errors.push(format!(
                        "projects {:?}: brief {} not found in workdir",
                        p.id,
                        brief.display()
                    ));
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            bail!("{}", errors.join("\n"))
        }
    }

    /// The daemon API token, if its environment variable is set.
    pub fn whatsrust_token(&self) -> Option<String> {
        std::env::var(&self.pilot.whatsrust_token_env).ok().filter(|t| !t.is_empty())
    }

    pub fn is_owner(&self, jid: &str) -> bool {
        self.pilot.owner_jids.iter().any(|o| same_user(o, jid))
    }
}

/// Normalize a JID as the daemon reports it. Some history rows carry a bare phone number
/// (`557100000000`); those become `557100000000@s.whatsapp.net`.
pub fn normalize_jid(j: &str) -> String {
    let j = j.trim();
    if !j.contains('@') && !j.is_empty() && j.chars().all(|c| c.is_ascii_digit()) {
        format!("{j}@s.whatsapp.net")
    } else {
        j.to_string()
    }
}

/// Compare two JIDs by user part and server, ignoring a device suffix (`user:device@server`).
pub fn same_user(a: &str, b: &str) -> bool {
    fn split(j: &str) -> (String, String) {
        let j = normalize_jid(j);
        let (user, server) = j.split_once('@').unwrap_or((&j, ""));
        let user = user.split(':').next().unwrap_or(user);
        (user.to_string(), server.to_string())
    }
    split(a) == split(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL: &str = r#"
[pilot]
owner_jids = ["5577991229001@s.whatsapp.net"]
"#;

    #[test]
    fn minimal_config_gets_defaults() {
        let cfg = Config::parse(MINIMAL).unwrap();
        assert_eq!(cfg.pilot.whatsrust_url, "http://127.0.0.1:7270");
        assert_eq!(cfg.ingest.backfill_days, 7);
        assert_eq!(cfg.llm.model, "gemini-3.5-flash");
        assert!(cfg.projects.is_empty());
    }

    #[test]
    fn rejects_unknown_fields_and_bad_references() {
        assert!(Config::parse("[pilot]\nowner_jids=[\"1@s.whatsapp.net\"]\nfoo=1").is_err());

        let bad = format!(
            "{MINIMAL}
[[projects]]
id = \"x\"
name = \"X\"
workdir = \".\"
agent = \"missing\"
automation = 3

[[senders]]
jid = \"123\"
allow = [\"launch\"]
"
        );
        let err = Config::parse(&bad).unwrap_err().to_string();
        assert!(err.contains("agent \"missing\" is not defined"), "{err}");
        assert!(err.contains("not a full JID"), "{err}");
        assert!(err.contains("unknown command \"launch\""), "{err}");
    }

    #[test]
    fn non_loopback_bind_needs_token() {
        let raw = "[pilot]\nowner_jids=[\"1@s.whatsapp.net\"]\nbind=\"0.0.0.0:7280\"";
        let err = Config::parse(raw).unwrap_err().to_string();
        assert!(err.contains("ui_token_env is required"), "{err}");
    }

    #[test]
    fn owner_match_ignores_device_suffix() {
        let cfg = Config::parse(MINIMAL).unwrap();
        assert!(cfg.is_owner("5577991229001:12@s.whatsapp.net"));
        assert!(cfg.is_owner("5577991229001"), "bare digits from history rows");
        assert!(!cfg.is_owner("5577991229001@lid"));
        assert!(!cfg.is_owner("5511000000000@s.whatsapp.net"));
    }
}
