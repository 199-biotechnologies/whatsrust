//! OpenAI-compatible chat completions client (Gemini's OpenAI endpoint by default).
//!
//! One blocking call per triage: the reply must be a single JSON object. Token usage comes
//! back with every reply so the caller can enforce the daily cap.

use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};

use crate::config::{Config, LlmSection};
use crate::db::{now_secs, Db};

/// A parsed JSON reply and what it cost.
#[derive(Debug, Clone)]
pub struct LlmReply {
    pub value: Value,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub model: String,
}

/// Something that answers a system + user prompt with a JSON object.
pub trait Llm: Send {
    fn complete_json(&self, system: &str, user: &str) -> Result<LlmReply>;
}

pub struct OpenAiCompat {
    agent: ureq::Agent,
    url: String,
    api_key: String,
    model: String,
    reasoning_effort: Option<String>,
}

impl OpenAiCompat {
    pub fn new(cfg: &LlmSection, api_key: String) -> Self {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(cfg.timeout_secs)))
            .http_status_as_error(false)
            .build()
            .into();
        Self {
            agent,
            url: format!("{}/chat/completions", cfg.base_url.trim_end_matches('/')),
            api_key,
            model: cfg.model.clone(),
            reasoning_effort: cfg.reasoning_effort.clone(),
        }
    }

    fn post(&self, body: &str) -> Result<(u16, String, Option<u64>)> {
        let mut resp = self
            .agent
            .post(&self.url)
            .header("Authorization", &format!("Bearer {}", self.api_key))
            .header("Content-Type", "application/json")
            .send(body)
            .with_context(|| format!("POST {}", self.url))?;
        let status = resp.status().as_u16();
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse().ok());
        let text = resp.body_mut().read_to_string().context("reading LLM response")?;
        Ok((status, text, retry_after))
    }
}

impl Llm for OpenAiCompat {
    fn complete_json(&self, system: &str, user: &str) -> Result<LlmReply> {
        let mut body = json!({
            "model": self.model,
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": user},
            ],
            "response_format": {"type": "json_object"},
            "temperature": 0.2,
        });
        if let Some(effort) = &self.reasoning_effort {
            body["reasoning_effort"] = json!(effort);
        }
        let body = body.to_string();

        let (mut status, mut text, retry_after) = self.post(&body)?;
        if status == 429 || status >= 500 {
            let wait = retry_after.unwrap_or(3).clamp(1, 30);
            tracing::warn!(status, wait_secs = wait, "LLM call failed, retrying once");
            std::thread::sleep(Duration::from_secs(wait));
            (status, text, _) = self.post(&body)?;
        }
        if !(200..300).contains(&status) {
            bail!("LLM endpoint returned HTTP {status}: {}", truncate(&text, 400));
        }
        parse_completion(&text, &self.model)
    }
}

/// A client for the configured endpoint, or an error naming the missing key.
pub fn from_config(cfg: &Config) -> Result<OpenAiCompat> {
    let key = cfg.llm_api_key().with_context(|| {
        format!("no LLM API key: set {} in the environment or in a .env file", cfg.llm.api_key_env)
    })?;
    Ok(OpenAiCompat::new(&cfg.llm, key))
}

/// Add a call's tokens (and cost, when priced) to today's usage.
pub fn record_usage(db: &mut Db, cfg: &Config, reply: &LlmReply) -> Result<()> {
    let usd = cfg.llm.cost_usd(reply.prompt_tokens, reply.completion_tokens).unwrap_or(0.0);
    db.record_usage(&crate::triage::utc_day(now_secs()), reply.prompt_tokens, reply.completion_tokens, usd)
}

/// Parse a chat completions response whose message content is a JSON object.
pub fn parse_completion(raw: &str, fallback_model: &str) -> Result<LlmReply> {
    let v: Value = serde_json::from_str(raw).context("LLM response is not JSON")?;
    let content = v
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("LLM response has no message content: {}", truncate(raw, 400)))?;
    let value = extract_json_object(content)
        .with_context(|| format!("LLM reply is not a JSON object: {}", truncate(content, 400)))?;
    let usage = |k: &str| v.pointer(&format!("/usage/{k}")).and_then(Value::as_u64).unwrap_or(0);
    let prompt_tokens = usage("prompt_tokens");
    // Some endpoints leave reasoning tokens out of completion_tokens but count them in
    // total_tokens; bill the larger figure.
    let completion_tokens = usage("completion_tokens").max(usage("total_tokens").saturating_sub(prompt_tokens));
    Ok(LlmReply {
        value,
        prompt_tokens,
        completion_tokens,
        model: v.get("model").and_then(Value::as_str).unwrap_or(fallback_model).to_string(),
    })
}

/// Parse a JSON object out of model output, tolerating code fences or stray text around it.
pub fn extract_json_object(content: &str) -> Result<Value> {
    let s = content.trim();
    if let Ok(v @ Value::Object(_)) = serde_json::from_str::<Value>(s) {
        return Ok(v);
    }
    let (start, end) = (s.find('{'), s.rfind('}'));
    match (start, end) {
        (Some(a), Some(b)) if a < b => match serde_json::from_str::<Value>(&s[a..=b])? {
            v @ Value::Object(_) => Ok(v),
            _ => bail!("not an object"),
        },
        _ => bail!("no JSON object found"),
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max).collect::<String>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_completion_with_fences_and_usage() {
        let raw = r#"{"model":"gemini-x","choices":[{"message":{"role":"assistant",
            "content":"```json\n{\"summary\":\"ok\"}\n```"}}],
            "usage":{"prompt_tokens":120,"completion_tokens":10,"total_tokens":180}}"#;
        let r = parse_completion(raw, "fallback").unwrap();
        assert_eq!(r.value["summary"], "ok");
        assert_eq!((r.prompt_tokens, r.completion_tokens), (120, 60), "reasoning tokens are billed");
        assert_eq!(r.model, "gemini-x");
    }

    #[test]
    fn rejects_non_objects() {
        assert!(extract_json_object("[1,2]").is_err());
        assert!(extract_json_object("no json here").is_err());
        assert_eq!(extract_json_object("Sure! {\"a\":1} hope it helps").unwrap()["a"], 1);
        assert!(parse_completion(r#"{"choices":[]}"#, "m").is_err());
    }
}
