//! Settings edits from the web UI, applied to `pilot.toml` with `toml_edit` so comments and
//! layout survive. Each edit only touches the keys the UI manages; [`ConfigHandle::edit_file`]
//! validates the result before it replaces the file.
//!
//! Not editable here: the `[pilot]` section (bind address, database, daemon URL, owners) and an
//! agent's `command`, which names a program to run; those stay in the file.

use anyhow::{bail, Context, Result};
use serde_json::{Map, Value};
use toml_edit::{Array, ArrayOfTables, DocumentMut, InlineTable, Item, Table};

use crate::config::{ConfigHandle, AGENT_KINDS, COMMANDS};

/// Which kind of `[[...]]` entry an edit is about.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Entry {
    Project,
    Sender,
    Agent,
}

impl Entry {
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "project" => Self::Project,
            "sender" => Self::Sender,
            "agent" => Self::Agent,
            other => bail!("unknown settings entry {other:?}"),
        })
    }
    fn array(self) -> &'static str {
        match self {
            Self::Project => "projects",
            Self::Sender => "senders",
            Self::Agent => "agents",
        }
    }
    fn key(self) -> &'static str {
        match self {
            Self::Sender => "jid",
            _ => "id",
        }
    }
}

/// Create (`original` is `None`) or update an entry. The key (`id`, or a sender's `jid`) of an
/// existing entry cannot change: chats and jobs refer to it.
pub fn save_entry(
    handle: &ConfigHandle,
    entry: Entry,
    original: Option<&str>,
    values: &Map<String, Value>,
) -> Result<()> {
    handle.edit_file(|doc| {
        let list = array_of_tables(doc, entry.array())?;
        let key = entry.key();
        let table = match original {
            Some(orig) => {
                let t = find(list, key, orig).with_context(|| format!("{} {orig:?} not found", entry.array()))?;
                if let Some(new) = values.get(key).and_then(Value::as_str) {
                    if normalize_key(entry, new) != orig {
                        bail!("the {key} of an existing entry cannot change; delete it and add a new one");
                    }
                }
                t
            }
            None => {
                let k = values.get(key).and_then(Value::as_str).map(str::trim).unwrap_or("");
                if k.is_empty() {
                    bail!("{key} is required");
                }
                let k = normalize_key(entry, k);
                if find(list, key, &k).is_some() {
                    bail!("{} already has an entry {k:?}", entry.array());
                }
                let mut t = Table::new();
                t.insert(key, toml_edit::value(k));
                list.push(t);
                list.get_mut(list.len() - 1).expect("just pushed")
            }
        };
        match entry {
            Entry::Project => apply_project(table, values),
            Entry::Sender => apply_sender(table, values),
            Entry::Agent => apply_agent(table, values),
        }
    })
}

pub fn delete_entry(handle: &ConfigHandle, entry: Entry, key_value: &str) -> Result<()> {
    handle.edit_file(|doc| {
        let list = array_of_tables(doc, entry.array())?;
        let idx = (0..list.len())
            .find(|&i| list.get(i).and_then(|t| t.get(entry.key())).and_then(Item::as_str) == Some(key_value))
            .with_context(|| format!("{} {key_value:?} not found", entry.array()))?;
        list.remove(idx);
        if list.is_empty() {
            doc.remove(entry.array());
        }
        Ok(())
    })
}

/// Update the plain `[llm]`, `[triage]` or `[jobs]` keys the UI shows.
pub fn save_section(handle: &ConfigHandle, section: &str, values: &Map<String, Value>) -> Result<()> {
    let fields: &[(&str, Kind)] = match section {
        "llm" => &[
            ("base_url", Kind::Str),
            ("model", Kind::Str),
            ("api_key_env", Kind::Str),
            ("reasoning_effort", Kind::OptStr),
            ("max_daily_tokens", Kind::Int),
            ("max_daily_usd", Kind::Float),
            ("timeout_secs", Kind::Int),
        ],
        "triage" => &[
            ("enabled", Kind::Bool),
            ("debounce_secs", Kind::Int),
            ("confidence_threshold", Kind::Float),
            ("max_age_hours", Kind::Int),
            ("context_messages", Kind::Int),
            ("include_groups", Kind::Bool),
            ("classify_unassigned", Kind::Bool),
        ],
        "jobs" => &[("max_concurrent", Kind::Int), ("ask_timeout_secs", Kind::Int), ("fix_timeout_secs", Kind::Int)],
        other => bail!("section {other:?} cannot be edited here"),
    };
    handle.edit_file(|doc| {
        if !doc.contains_key(section) {
            doc.insert(section, Item::Table(Table::new()));
        }
        let table = doc[section].as_table_mut().with_context(|| format!("[{section}] is not a table"))?;
        for (name, kind) in fields {
            if let Some(v) = values.get(*name) {
                set(table, name, *kind, v)?;
            }
        }
        Ok(())
    })
}

#[derive(Debug, Clone, Copy)]
enum Kind {
    Str,
    OptStr,
    Int,
    Float,
    Bool,
    StrList,
}

fn apply_project(t: &mut Table, v: &Map<String, Value>) -> Result<()> {
    for (name, kind) in [
        ("name", Kind::Str),
        ("description", Kind::OptStr),
        ("workdir", Kind::Str),
        ("brief", Kind::OptStr),
        ("chats", Kind::StrList),
        ("labels", Kind::StrList),
        ("keywords", Kind::StrList),
        ("automation", Kind::Int),
        ("agent", Kind::OptStr),
    ] {
        if let Some(x) = v.get(name) {
            set(t, name, kind, x)?;
        }
    }
    if let Some(pr) = v.get("pr") {
        let pr = pr.as_object().context("pr must be an object")?;
        let enabled = pr.get("enabled").and_then(Value::as_bool).unwrap_or(false);
        let base = pr.get("base").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        let test = pr.get("test_command").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        if !enabled && base.is_none_or(|b| b == "main") && test.is_none() {
            t.remove("pr");
        } else {
            let mut it = InlineTable::new();
            it.insert("enabled", enabled.into());
            if let Some(b) = base {
                it.insert("base", b.into());
            }
            if let Some(c) = test {
                it.insert("test_command", c.into());
            }
            t.insert("pr", toml_edit::value(it));
        }
    }
    Ok(())
}

fn apply_sender(t: &mut Table, v: &Map<String, Value>) -> Result<()> {
    if let Some(x) = v.get("name") {
        set(t, "name", Kind::OptStr, x)?;
    }
    if let Some(allow) = v.get("allow") {
        let list = allow.as_array().context("allow must be a list")?;
        let mut arr = Array::new();
        for c in list {
            let c = c.as_str().context("allow must be a list of command names")?;
            if !COMMANDS.contains(&c) {
                bail!("unknown command {c:?}");
            }
            arr.push(c);
        }
        t.insert("allow", toml_edit::value(arr));
    }
    Ok(())
}

fn apply_agent(t: &mut Table, v: &Map<String, Value>) -> Result<()> {
    if let Some(kind) = v.get("kind") {
        let k = kind.as_str().context("kind must be text")?;
        if !AGENT_KINDS.contains(&k) {
            bail!("unknown agent kind {k:?} (one of {})", AGENT_KINDS.join(", "));
        }
        t.insert("kind", toml_edit::value(k));
    }
    for (name, kind) in [("model", Kind::OptStr), ("timeout_secs", Kind::Int), ("api_key_env", Kind::OptStr)] {
        if let Some(x) = v.get(name) {
            set(t, name, kind, x)?;
        }
    }
    Ok(())
}

/// Set `name` in `t` from a JSON value; an empty optional value removes the key. The decor
/// (comments, spacing) of an existing key is kept.
fn set(t: &mut Table, name: &str, kind: Kind, v: &Value) -> Result<()> {
    let bad = || anyhow::anyhow!("{name}: wrong type");
    let new: Option<toml_edit::Value> = match kind {
        Kind::Str => {
            let s = v.as_str().ok_or_else(bad)?.trim();
            if s.is_empty() {
                bail!("{name} cannot be empty");
            }
            Some(s.into())
        }
        Kind::OptStr => match v {
            Value::Null => None,
            Value::String(s) if s.trim().is_empty() => None,
            Value::String(s) => Some(s.trim().into()),
            _ => return Err(bad()),
        },
        Kind::Int => Some(number(v).and_then(|n| (n.fract() == 0.0).then_some(n as i64)).ok_or_else(bad)?.into()),
        Kind::Float => Some(number(v).ok_or_else(bad)?.into()),
        Kind::Bool => Some(v.as_bool().ok_or_else(bad)?.into()),
        Kind::StrList => {
            let items: Vec<String> = match v {
                Value::Array(a) => a.iter().filter_map(Value::as_str).map(String::from).collect(),
                Value::String(s) => s.split([',', '\n']).map(String::from).collect(),
                _ => return Err(bad()),
            };
            let items: Vec<String> = items.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
            if items.is_empty() {
                None
            } else {
                Some(Array::from_iter(items).into())
            }
        }
    };
    match new {
        None => {
            t.remove(name);
        }
        Some(mut val) => match t.get_mut(name).and_then(Item::as_value_mut) {
            Some(old) => {
                *val.decor_mut() = old.decor().clone();
                *old = val;
            }
            None => {
                t.insert(name, Item::Value(val));
            }
        },
    }
    Ok(())
}

/// A JSON number, or a number typed into a text field.
fn number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// A bare phone number becomes a phone JID; anything else is kept.
fn normalize_key(entry: Entry, k: &str) -> String {
    let k = k.trim();
    if entry == Entry::Sender && !k.contains('@') {
        let digits: String = k.chars().filter(char::is_ascii_digit).collect();
        return format!("{digits}@s.whatsapp.net");
    }
    k.to_string()
}

fn array_of_tables<'a>(doc: &'a mut DocumentMut, name: &str) -> Result<&'a mut ArrayOfTables> {
    if !doc.contains_key(name) {
        doc.insert(name, Item::ArrayOfTables(ArrayOfTables::new()));
    }
    doc[name].as_array_of_tables_mut().with_context(|| format!("{name} is not a list of [[{name}]] tables"))
}

fn find<'a>(list: &'a mut ArrayOfTables, key: &str, value: &str) -> Option<&'a mut Table> {
    list.iter_mut().find(|t| t.get(key).and_then(Item::as_str) == Some(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const FILE: &str = r#"# My pilot config
[pilot]
owner_jids = ["9@s.whatsapp.net"]

[llm]
model = "gemini-flash"   # cheap one
max_daily_tokens = 1000

# Who may command
[[senders]]
jid = "9@s.whatsapp.net"
allow = ["resume"]

[[projects]]
id = "shop"
name = "Shop"
workdir = "."
automation = 1        # summaries only
"#;

    fn handle(name: &str) -> (ConfigHandle, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("pilot-settings-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pilot.toml");
        std::fs::write(&path, FILE).unwrap();
        (ConfigHandle::load(&path).unwrap(), path)
    }

    /// This repository: agent projects must be git checkouts.
    fn repo_root() -> String {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap().display().to_string()
    }

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn edits_keep_comments_and_apply_at_once() {
        let (h, path) = handle("keep");
        save_entry(
            &h,
            Entry::Project,
            Some("shop"),
            &obj(json!({ "automation": 2, "keywords": "loja, pedidos", "description": "" })),
        )
        .unwrap();
        save_section(&h, "llm", &obj(json!({ "model": "gemini-pro", "max_daily_tokens": "5000" }))).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# My pilot config\n"), "{text}");
        assert!(text.contains("# Who may command"));
        assert!(text.contains("automation = 2        # summaries only"), "{text}");
        assert!(text.contains("model = \"gemini-pro\"   # cheap one"), "{text}");
        assert!(text.contains("keywords = [\"loja\", \"pedidos\"]"), "{text}");
        let cfg = h.current();
        assert_eq!((cfg.project("shop").unwrap().automation, cfg.llm.max_daily_tokens), (2, 5000));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn add_update_and_delete_entries() {
        let (h, path) = handle("entries");
        save_entry(&h, Entry::Agent, None, &obj(json!({ "id": "codex", "kind": "codex" }))).unwrap();
        save_entry(
            &h,
            Entry::Project,
            None,
            &obj(json!({ "id": "app", "name": "App", "workdir": repo_root(), "agent": "codex",
                         "pr": { "enabled": false, "base": "main", "test_command": "" } })),
        )
        .unwrap();
        save_entry(&h, Entry::Sender, None, &obj(json!({ "jid": "55 77 1234", "name": "Bia", "allow": ["ask"] })))
            .unwrap();
        let cfg = h.current();
        assert_eq!(cfg.project("app").unwrap().agent.as_deref(), Some("codex"));
        assert!(cfg.senders.iter().any(|s| s.jid == "55771234@s.whatsapp.net" && s.allow == ["ask"]));
        assert!(!std::fs::read_to_string(&path).unwrap().contains("pr ="), "default pr settings are not written");

        save_entry(
            &h,
            Entry::Project,
            Some("app"),
            &obj(json!({ "pr": { "enabled": true, "test_command": "cargo test" } })),
        )
        .unwrap();
        assert!(h.current().project("app").unwrap().pr.enabled);
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains("pr = { enabled = true, test_command = \"cargo test\" }"));

        delete_entry(&h, Entry::Sender, "55771234@s.whatsapp.net").unwrap();
        assert_eq!(h.current().senders.len(), 1);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn invalid_edits_leave_the_file_alone() {
        let (h, path) = handle("invalid");
        let before = std::fs::read_to_string(&path).unwrap();
        let e = save_entry(&h, Entry::Project, Some("shop"), &obj(json!({ "agent": "nobody" }))).unwrap_err();
        assert!(format!("{e:#}").contains("not defined"), "{e:#}");
        assert!(
            save_entry(&h, Entry::Project, None, &obj(json!({ "id": "shop", "name": "x", "workdir": "." }))).is_err()
        );
        assert!(save_entry(&h, Entry::Project, Some("shop"), &obj(json!({ "id": "other" }))).is_err(), "no renames");
        assert!(save_entry(&h, Entry::Sender, Some("9@s.whatsapp.net"), &obj(json!({ "allow": ["rm"] }))).is_err());
        assert!(save_section(&h, "pilot", &obj(json!({ "bind": "0.0.0.0:1" }))).is_err());
        assert!(save_entry(&h, Entry::Agent, None, &obj(json!({ "id": "x", "kind": "bash" }))).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        assert!(!path.with_file_name(".pilot.toml.edit").exists());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
