//! Adapters for the vendors' own coding-agent CLIs: how to start each one headless and how
//! to read its output. Pure functions: [`crate::jobs`] runs the process.
//!
//! Flags were checked against Claude Code 2.1.316, Codex CLI 0.166.0 and Antigravity 1.5.5.
//! The pilot never reads or passes the CLIs' OAuth logins: each CLI uses its own login, or
//! an API key when the agent sets `api_key_env`.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::config::Agent;

/// Where the prompt goes when it cannot be sent on stdin, relative to the worktree.
pub const PROMPT_FILE: &str = ".pilot-task.md";
/// Prepended to agy prompts: in headless mode shell commands are denied, so say which tools work.
const AGY_READ_ONLY: &str = "Tools for this task: use list_dir, find_by_name, grep_search and view_file to explore. \
    run_command is not available here and file edits are not allowed.";
/// Prepended to agy prompts of write jobs.
const AGY_WRITE: &str = "Tools for this task: use list_dir, find_by_name, grep_search and view_file to explore, \
    and your file editing tools to change files. run_command is not available here.";
/// Where Codex writes its last message, relative to the worktree.
pub const CODEX_LAST_MESSAGE: &str = ".pilot-last-message.txt";

/// A ready-to-run agent process.
#[derive(Debug, Clone, PartialEq)]
pub struct Invocation {
    pub program: String,
    pub args: Vec<String>,
    /// Text written to stdin, then stdin is closed.
    pub stdin: Option<String>,
    /// File to write in the worktree before starting: (relative path, contents).
    pub prompt_file: Option<(PathBuf, String)>,
    /// File in the worktree holding the final answer after the run, if the CLI writes one.
    pub answer_file: Option<PathBuf>,
    pub env_set: Vec<(String, String)>,
    pub env_remove: Vec<String>,
}

/// What a line of agent output means.
#[derive(Debug, Clone, PartialEq)]
pub enum Progress {
    /// Session / thread / conversation id, for follow-ups.
    Session(String),
    /// A tool call, described in a few words.
    Tool(String),
    /// Assistant text. The last one is the answer when the CLI reports no final text.
    Text(String),
    /// The run ended: final text, or an error.
    Done { text: Option<String>, error: Option<String> },
}

/// What the agent may do in its worktree.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Access<'a> {
    /// `/ask`: read files only.
    ReadOnly,
    /// `/fix`: read and edit files in the worktree, and run `test_command` where the CLI can
    /// allow a single command. No network tools.
    Write { test_command: Option<&'a str> },
}

/// Build a read-only run of `agent` with `prompt`, resuming `session` when given.
/// `api_key` is the value of the agent's `api_key_env`, if set.
pub fn read_only(
    agent: &Agent,
    prompt: &str,
    session: Option<&str>,
    timeout_secs: u64,
    api_key: Option<String>,
) -> Invocation {
    invocation(agent, prompt, session, timeout_secs, api_key, Access::ReadOnly)
}

/// Build a run of `agent` with `prompt` and the given access.
pub fn invocation(
    agent: &Agent,
    prompt: &str,
    session: Option<&str>,
    timeout_secs: u64,
    api_key: Option<String>,
    access: Access<'_>,
) -> Invocation {
    let program = agent.command.clone().unwrap_or_else(|| default_command(&agent.kind).to_string());
    let mut inv = Invocation {
        program,
        args: Vec::new(),
        stdin: None,
        prompt_file: None,
        answer_file: None,
        env_set: Vec::new(),
        env_remove: host_session_vars(),
    };
    let a = &mut inv.args;
    match agent.kind.as_str() {
        "claude" => {
            a.extend(["-p", "--output-format", "stream-json", "--verbose"].map(String::from));
            // Only the listed tools, nothing else is asked or allowed; no MCP servers from the
            // owner's setup (they may have send tools). Edits stay inside the working folder.
            let (allowed, denied) = match access {
                Access::ReadOnly => {
                    ("Read,Grep,Glob".to_string(), "Bash,Edit,Write,NotebookEdit,WebFetch,WebSearch".to_string())
                }
                // A command with these characters cannot be written as a permission rule.
                Access::Write { test_command: Some(t) } if !t.contains([',', '(', ')']) => (
                    format!("Read,Grep,Glob,Edit,Write,NotebookEdit,Bash({t}),Bash({t}:*)", t = t.trim()),
                    "WebFetch,WebSearch".to_string(),
                ),
                Access::Write { .. } => {
                    ("Read,Grep,Glob,Edit,Write,NotebookEdit".to_string(), "Bash,WebFetch,WebSearch".to_string())
                }
            };
            a.extend(["--permission-mode".into(), "dontAsk".into(), "--allowedTools".into(), allowed]);
            a.extend(["--disallowedTools".into(), denied, "--strict-mcp-config".into()]);
            if let Some(m) = &agent.model {
                a.extend(["--model".into(), m.clone()]);
            }
            if let Some(s) = session {
                a.extend(["--resume".into(), s.to_string()]);
            }
            inv.stdin = Some(prompt.to_string());
            if let Some(k) = api_key {
                inv.env_set.push(("ANTHROPIC_API_KEY".into(), k));
            }
        }
        "codex" => {
            a.push("exec".into());
            if let Some(s) = session {
                a.extend(["resume".into(), s.to_string()]);
            }
            a.push("--json".into());
            // `exec resume` has no --sandbox flag; the config key works for both. The
            // workspace-write sandbox allows edits in the worktree only, with no network.
            let sandbox = match access {
                Access::ReadOnly => "sandbox_mode=\"read-only\"",
                Access::Write { .. } => "sandbox_mode=\"workspace-write\"",
            };
            a.extend(["-c".into(), sandbox.into(), "--skip-git-repo-check".into()]);
            if let Some(m) = &agent.model {
                a.extend(["-m".into(), m.clone()]);
            }
            a.extend(["-o".into(), CODEX_LAST_MESSAGE.into(), "-".into()]);
            inv.stdin = Some(prompt.to_string());
            inv.answer_file = Some(PathBuf::from(CODEX_LAST_MESSAGE));
            if let Some(k) = api_key {
                inv.env_set.push(("OPENAI_API_KEY".into(), k));
            }
        }
        "agy" => {
            // agy reads no prompt from stdin in text mode and its stream-json input format is
            // undocumented, so the prompt goes in a file the agent is told to read.
            a.extend([
                "--output-format".into(),
                "stream-json".into(),
                "--print-timeout".into(),
                format!("{timeout_secs}s"),
            ]);
            if let Access::Write { .. } = access {
                // File edits are accepted; terminal commands stay restricted.
                a.extend(["--mode".into(), "accept-edits".into(), "--sandbox".into()]);
            }
            if let Some(m) = &agent.model {
                a.extend(["--model".into(), m.clone()]);
            }
            if let Some(s) = session {
                a.extend(["--conversation".into(), s.to_string()]);
            }
            a.push(format!("-p=Read the file {PROMPT_FILE} in the current folder and do exactly what it says."));
            // Headless agy auto-denies run_command and then gives up; its own read tools work.
            let note = match access {
                Access::ReadOnly => AGY_READ_ONLY,
                Access::Write { .. } => AGY_WRITE,
            };
            let text = format!("{note}\n\n{prompt}");
            inv.prompt_file = Some((PathBuf::from(PROMPT_FILE), text));
            if let Some(k) = api_key {
                inv.env_set.push(("GEMINI_API_KEY".into(), k));
            }
        }
        _ => {
            // generic: prompt on stdin, the answer is everything printed on stdout.
            inv.stdin = Some(prompt.to_string());
        }
    }
    inv
}

pub fn default_command(kind: &str) -> &'static str {
    match kind {
        "claude" => "claude",
        "codex" => "codex",
        "agy" => "agy",
        _ => "",
    }
}

/// Environment variables that tie a process to a Claude Code session the pilot itself may
/// run inside (for example when started from Claude Code). Passed on, they make a child
/// `claude` talk to that session instead of using the owner's own login.
fn host_session_vars() -> Vec<String> {
    let inside_claude = std::env::var_os("CLAUDECODE").is_some();
    std::env::vars_os()
        .filter_map(|(k, _)| k.into_string().ok())
        .filter(|k| {
            k == "CLAUDECODE"
                || k.starts_with("CLAUDE_CODE_")
                || k.starts_with("CLAUDE_AGENT_SDK_")
                || (inside_claude && k == "ANTHROPIC_BASE_URL")
        })
        .collect()
}

/// Interpret one stdout line of an agent of `kind`.
pub fn parse_line(kind: &str, line: &str) -> Vec<Progress> {
    let line = line.trim();
    if line.is_empty() {
        return Vec::new();
    }
    if kind == "generic" {
        return vec![Progress::Text(line.to_string())];
    }
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return Vec::new();
    };
    match kind {
        "claude" => parse_claude(&v),
        "codex" => parse_codex(&v),
        "agy" => parse_agy(&v),
        _ => Vec::new(),
    }
}

fn s<'a>(v: &'a Value, path: &str) -> Option<&'a str> {
    v.pointer(path).and_then(Value::as_str)
}

fn parse_claude(v: &Value) -> Vec<Progress> {
    let mut out = Vec::new();
    match s(v, "/type") {
        Some("system") => {
            if let Some(id) = s(v, "/session_id") {
                out.push(Progress::Session(id.into()));
            }
        }
        Some("assistant") => {
            for c in v.pointer("/message/content").and_then(Value::as_array).into_iter().flatten() {
                match s(c, "/type") {
                    Some("text") => {
                        if let Some(t) = s(c, "/text").filter(|t| !t.trim().is_empty()) {
                            out.push(Progress::Text(t.into()));
                        }
                    }
                    Some("tool_use") => {
                        let name = s(c, "/name").unwrap_or("tool");
                        out.push(Progress::Tool(describe_tool(name, c.get("input"))));
                    }
                    _ => {}
                }
            }
        }
        Some("result") => {
            if let Some(id) = s(v, "/session_id") {
                out.push(Progress::Session(id.into()));
            }
            let text = s(v, "/result").map(String::from);
            if v.get("is_error").and_then(Value::as_bool).unwrap_or(false) {
                let err = text.or_else(|| s(v, "/subtype").map(String::from)).unwrap_or_else(|| "agent error".into());
                out.push(Progress::Done { text: None, error: Some(err) });
            } else {
                out.push(Progress::Done { text, error: None });
            }
        }
        _ => {}
    }
    out
}

fn parse_codex(v: &Value) -> Vec<Progress> {
    match s(v, "/type") {
        Some("thread.started") => s(v, "/thread_id").map(|id| vec![Progress::Session(id.into())]).unwrap_or_default(),
        Some("item.started") if s(v, "/item/type") == Some("command_execution") => {
            vec![Progress::Tool(format!("$ {}", short(strip_shell(s(v, "/item/command").unwrap_or("")), 160)))]
        }
        Some("item.completed") if s(v, "/item/type") == Some("agent_message") => s(v, "/item/text")
            .filter(|t| !t.trim().is_empty())
            .map(|t| vec![Progress::Text(t.into())])
            .unwrap_or_default(),
        Some("turn.completed") => vec![Progress::Done { text: None, error: None }],
        Some("turn.failed") => {
            let err = s(v, "/error/message").unwrap_or("the turn failed");
            vec![Progress::Done { text: None, error: Some(err.into()) }]
        }
        Some("error") => {
            let err = s(v, "/message").unwrap_or("error");
            vec![Progress::Done { text: None, error: Some(err.into()) }]
        }
        _ => Vec::new(),
    }
}

fn parse_agy(v: &Value) -> Vec<Progress> {
    match s(v, "/event") {
        Some("init") => s(v, "/conversation_id").map(|id| vec![Progress::Session(id.into())]).unwrap_or_default(),
        Some("step_update") => {
            let st = &v["step_update"];
            if s(st, "/step_type") == Some("tool") && s(st, "/state") == Some("ACTIVE") {
                let name = s(st, "/tool_name").unwrap_or("tool");
                vec![Progress::Tool(describe_tool(name, st.pointer("/tool_info/parameters")))]
            } else {
                Vec::new()
            }
        }
        Some("result") => {
            let r = &v["result"];
            let mut out = Vec::new();
            if let Some(id) = s(r, "/conversation_id") {
                out.push(Progress::Session(id.into()));
            }
            // A denied approval still exits 0: the status field is what counts.
            if s(r, "/status") == Some("SUCCESS") {
                out.push(Progress::Done { text: s(r, "/response").map(String::from), error: None });
            } else {
                let err = s(r, "/error")
                    .filter(|e| !e.is_empty())
                    .map(String::from)
                    .unwrap_or_else(|| format!("status {}", s(r, "/status").unwrap_or("unknown")));
                out.push(Progress::Done { text: None, error: Some(err) });
            }
            out
        }
        _ => Vec::new(),
    }
}

/// `Read src/main.rs`, `Grep "foo"`: the tool name and its most telling argument.
fn describe_tool(name: &str, input: Option<&Value>) -> String {
    let arg = input.and_then(|i| {
        ["file_path", "path", "Path", "pattern", "Pattern", "command", "CommandLine", "query", "url"]
            .iter()
            .find_map(|k| i.get(*k).and_then(Value::as_str))
    });
    match arg {
        Some(a) => format!("{name} {}", short(a, 160)),
        None => name.to_string(),
    }
}

/// `"C:\...\pwsh.exe" -NoProfile -Command "rg foo"` → `"rg foo"`: the shell wrapper Codex puts
/// around every command says nothing.
fn strip_shell(cmd: &str) -> &str {
    let rest = cmd.trim_start();
    let (exe, mut rest) = match rest.strip_prefix('"') {
        Some(r) => match r.split_once('"') {
            Some((exe, after)) => (exe, after),
            None => return cmd,
        },
        None => rest.split_once(char::is_whitespace).unwrap_or((rest, "")),
    };
    let name = exe.rsplit(['\\', '/']).next().unwrap_or(exe).to_ascii_lowercase();
    let name = name.trim_end_matches(".exe");
    if !matches!(name, "pwsh" | "powershell" | "cmd" | "bash" | "sh" | "zsh") {
        return cmd;
    }
    loop {
        rest = rest.trim_start();
        let (flag, after) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        if !flag.starts_with('-') && !flag.starts_with('/') {
            return rest;
        }
        rest = after;
        if matches!(flag.to_ascii_lowercase().as_str(), "-command" | "-c" | "/c" | "-lc") {
            return rest.trim_start();
        }
    }
}

fn short(s: &str, max: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        flat
    } else {
        format!("{}…", flat.chars().take(max).collect::<String>())
    }
}

/// The answer file of an invocation, read after the run (empty or missing → `None`).
pub fn read_answer_file(inv: &Invocation, worktree: &Path) -> Option<String> {
    let path = worktree.join(inv.answer_file.as_ref()?);
    std::fs::read_to_string(path).ok().map(|t| t.trim().to_string()).filter(|t| !t.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(kind: &str) -> Agent {
        Agent {
            id: kind.into(),
            kind: kind.into(),
            command: None,
            model: Some("m1".into()),
            timeout_secs: 600,
            api_key_env: None,
        }
    }

    #[test]
    fn invocations_put_prompts_on_stdin_or_in_a_file() {
        let c = read_only(&agent("claude"), "Q?", Some("S1"), 600, None);
        assert_eq!(c.program, "claude");
        assert_eq!(c.stdin.as_deref(), Some("Q?"));
        assert!(c.args.windows(2).any(|w| w == ["--resume", "S1"]));
        assert!(c.args.windows(2).any(|w| w == ["--permission-mode", "dontAsk"]));
        assert!(!c.args.iter().any(|a| a.contains("Q?")), "prompt never on the command line");

        let x = read_only(&agent("codex"), "Q?", Some("T1"), 600, Some("k".into()));
        assert_eq!(&x.args[..3], ["exec", "resume", "T1"]);
        assert!(x.args.contains(&"sandbox_mode=\"read-only\"".to_string()));
        assert_eq!(x.args.last().map(String::as_str), Some("-"));
        assert_eq!(x.env_set, vec![("OPENAI_API_KEY".to_string(), "k".to_string())]);

        let g = read_only(&agent("agy"), "Q?", None, 300, None);
        assert_eq!(g.stdin, None);
        let file = g.prompt_file.as_ref().map(|(_, t)| t.as_str()).unwrap();
        assert!(file.starts_with(AGY_READ_ONLY) && file.ends_with("\n\nQ?"), "{file}");
        assert!(g.args.contains(&"300s".to_string()));
        assert!(g.args.last().unwrap().starts_with("-p=Read the file .pilot-task.md"));
    }

    #[test]
    fn write_access_allows_edits_and_only_the_test_command() {
        let w = |kind: &str, t: Option<&str>| {
            invocation(&agent(kind), "T", None, 900, None, Access::Write { test_command: t })
        };
        let arg_after = |inv: &Invocation, flag: &str| {
            inv.args.iter().position(|a| a == flag).map(|i| inv.args[i + 1].clone()).unwrap_or_default()
        };
        let c = w("claude", Some("cargo test -p app"));
        assert_eq!(
            arg_after(&c, "--allowedTools"),
            "Read,Grep,Glob,Edit,Write,NotebookEdit,Bash(cargo test -p app),Bash(cargo test -p app:*)"
        );
        assert_eq!(arg_after(&c, "--disallowedTools"), "WebFetch,WebSearch");
        let c = w("claude", None);
        assert_eq!(arg_after(&c, "--disallowedTools"), "Bash,WebFetch,WebSearch");
        let c = w("claude", Some("a, b"));
        assert!(!arg_after(&c, "--allowedTools").contains("Bash"), "unrepresentable commands are not allowed");

        let x = w("codex", None);
        assert!(x.args.contains(&"sandbox_mode=\"workspace-write\"".to_string()));
        let g = w("agy", None);
        assert!(g.args.windows(2).any(|p| p == ["--mode", "accept-edits"]) && g.args.contains(&"--sandbox".into()));
        assert!(g.prompt_file.as_ref().unwrap().1.starts_with(AGY_WRITE));
        let r = read_only(&agent("agy"), "Q", None, 60, None);
        assert!(!r.args.contains(&"accept-edits".to_string()));
    }

    #[test]
    fn parses_claude_stream_json() {
        let init = r#"{"type":"system","subtype":"init","session_id":"S1","tools":["Read"]}"#;
        assert_eq!(parse_line("claude", init), vec![Progress::Session("S1".into())]);
        let tool = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Looking"},{"type":"tool_use","name":"Read","input":{"file_path":"src/main.rs"}}]}}"#;
        assert_eq!(
            parse_line("claude", tool),
            vec![Progress::Text("Looking".into()), Progress::Tool("Read src/main.rs".into())]
        );
        let ok =
            r#"{"type":"result","subtype":"success","is_error":false,"result":"{\"reply\":\"hi\"}","session_id":"S1"}"#;
        assert_eq!(
            parse_line("claude", ok)[1],
            Progress::Done { text: Some("{\"reply\":\"hi\"}".into()), error: None }
        );
        let auth = r#"{"type":"result","subtype":"success","is_error":true,"result":"Failed to authenticate: OAuth session expired","session_id":"S2"}"#;
        assert!(matches!(&parse_line("claude", auth)[1], Progress::Done { error: Some(e), .. } if e.contains("OAuth")));
    }

    #[test]
    fn parses_codex_json() {
        assert_eq!(
            parse_line("codex", r#"{"type":"thread.started","thread_id":"T1"}"#),
            vec![Progress::Session("T1".into())]
        );
        let msg = r#"{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"pong"}}"#;
        assert_eq!(parse_line("codex", msg), vec![Progress::Text("pong".into())]);
        let cmd = r#"{"type":"item.started","item":{"id":"i1","type":"command_execution","command":"rg foo"}}"#;
        assert_eq!(parse_line("codex", cmd), vec![Progress::Tool("$ rg foo".into())]);
        assert_eq!(strip_shell(r#""C:\Apps\pwsh.exe" -NoProfile -Command "git ls-files""#), r#""git ls-files""#);
        assert_eq!(strip_shell("bash -lc 'rg -n x'"), "'rg -n x'");
        assert_eq!(strip_shell("rg -n x"), "rg -n x");
        assert_eq!(
            parse_line("codex", r#"{"type":"turn.completed","usage":{}}"#),
            vec![Progress::Done { text: None, error: None }]
        );
        let failed = r#"{"type":"turn.failed","error":{"message":"quota"}}"#;
        assert_eq!(parse_line("codex", failed), vec![Progress::Done { text: None, error: Some("quota".into()) }]);
    }

    #[test]
    fn parses_agy_stream_json() {
        assert_eq!(
            parse_line("agy", r#"{"event":"init","conversation_id":"C1","init":{}}"#),
            vec![Progress::Session("C1".into())]
        );
        let tool = r#"{"event":"step_update","step_update":{"step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"read_file","tool_info":{"name":"read_file","parameters":{"Path":"C:\\w\\.pilot-task.md"}}}}"#;
        assert_eq!(parse_line("agy", tool), vec![Progress::Tool("read_file C:\\w\\.pilot-task.md".into())]);
        let ok = r#"{"event":"result","result":{"conversation_id":"C1","status":"SUCCESS","response":"{\"reply\": \"4\"}\n"}}"#;
        assert_eq!(parse_line("agy", ok)[1], Progress::Done { text: Some("{\"reply\": \"4\"}\n".into()), error: None });
        let err = r#"{"event":"result","result":{"conversation_id":"C1","status":"ERROR","response":"","error":"bad input"}}"#;
        assert_eq!(parse_line("agy", err)[1], Progress::Done { text: None, error: Some("bad input".into()) });
        assert!(parse_line("agy", "not json").is_empty());
    }
}
