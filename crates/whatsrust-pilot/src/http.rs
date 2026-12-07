//! Minimal HTTP/1.1 client for the local whatsrust daemon: JSON GETs and the SSE stream.
//!
//! The daemon speaks plain HTTP on a local address with `Connection: close` responses and an
//! unchunked `text/event-stream`, so a small std `TcpStream` client is enough and keeps the
//! pilot free of an HTTP stack.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};

#[derive(Debug, Clone)]
pub struct DaemonClient {
    host: String,
    port: u16,
    token: Option<String>,
}

/// One server-sent event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: String,
    pub id: Option<String>,
    pub data: String,
}

impl DaemonClient {
    pub fn new(base_url: &str, token: Option<String>) -> Result<Self> {
        let rest = base_url
            .strip_prefix("http://")
            .ok_or_else(|| anyhow!("whatsrust_url must start with http://"))?;
        let authority = rest.split('/').next().unwrap_or(rest);
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse().context("invalid port in whatsrust_url")?),
            None => (authority.to_string(), 80),
        };
        Ok(Self { host, port, token })
    }

    fn connect(&self, read_timeout: Duration) -> Result<TcpStream> {
        let addr = (self.host.as_str(), self.port)
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| anyhow!("cannot resolve {}", self.host))?;
        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
            .with_context(|| format!("cannot connect to whatsrust daemon at {}:{} (is it running?)", self.host, self.port))?;
        stream.set_read_timeout(Some(read_timeout))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        Ok(stream)
    }

    fn request_head(&self, method: &str, path: &str, accept: &str) -> String {
        let auth = self
            .token
            .as_ref()
            .map(|t| format!("Authorization: Bearer {t}\r\n"))
            .unwrap_or_default();
        format!(
            "{method} {path} HTTP/1.1\r\nHost: {}:{}\r\nAccept: {accept}\r\n{auth}Connection: close\r\n\r\n",
            self.host, self.port
        )
    }

    /// GET a JSON endpoint and parse the body.
    pub fn get_json(&self, path: &str) -> Result<serde_json::Value> {
        let mut stream = self.connect(Duration::from_secs(30))?;
        stream.write_all(self.request_head("GET", path, "application/json").as_bytes())?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).with_context(|| format!("reading response for {path}"))?;
        let (status, body) = split_response(&raw)?;
        if !(200..300).contains(&status) {
            bail!("GET {path} returned HTTP {status}: {}", String::from_utf8_lossy(body).trim());
        }
        serde_json::from_slice(body).with_context(|| format!("GET {path}: response is not JSON"))
    }

    /// POST a JSON body and parse the JSON response.
    pub fn post_json(&self, path: &str, body: &serde_json::Value) -> Result<serde_json::Value> {
        let body = body.to_string();
        let mut stream = self.connect(Duration::from_secs(60))?;
        let head = self.request_head("POST", path, "application/json");
        let head = head.replacen(
            "Connection: close\r\n",
            &format!("Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n", body.len()),
            1,
        );
        stream.write_all(head.as_bytes())?;
        stream.write_all(body.as_bytes())?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).with_context(|| format!("reading response for {path}"))?;
        let (status, resp) = split_response(&raw)?;
        if !(200..300).contains(&status) {
            bail!("POST {path} returned HTTP {status}: {}", String::from_utf8_lossy(resp).trim());
        }
        serde_json::from_slice(resp).with_context(|| format!("POST {path}: response is not JSON"))
    }

    /// Send a text message and wait for WhatsApp to accept it. Returns the message id.
    pub fn send_text(&self, jid: &str, text: &str) -> Result<String> {
        let v = self.post_json("/api/send?sync=true", &serde_json::json!({ "jid": jid, "text": text }))?;
        v.get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| anyhow!("daemon accepted the message but returned no id: {v}"))
    }

    /// Open `/api/events` and call `on_event` for every event until the stream ends,
    /// errors, or stays silent for longer than `idle` (the daemon sends heartbeats every 30s).
    pub fn stream_events(&self, idle: Duration, mut on_event: impl FnMut(SseEvent)) -> Result<()> {
        let mut stream = self.connect(idle)?;
        stream.write_all(self.request_head("GET", "/api/events", "text/event-stream").as_bytes())?;
        let mut reader = BufReader::new(stream);

        let mut status_line = String::new();
        reader.read_line(&mut status_line)?;
        let status = parse_status_line(&status_line)?;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                bail!("event stream closed during headers");
            }
            if line.trim_end().is_empty() {
                break;
            }
        }
        if status != 200 {
            let mut body = String::new();
            let _ = reader.read_to_string(&mut body);
            bail!("GET /api/events returned HTTP {status}: {}", body.trim());
        }

        let mut parser = SseParser::default();
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).context("event stream read failed or went idle")?;
            if n == 0 {
                bail!("event stream closed by daemon");
            }
            if let Some(ev) = parser.push_line(&line) {
                on_event(ev);
            }
        }
    }
}

fn parse_status_line(line: &str) -> Result<u16> {
    let mut parts = line.split_whitespace();
    let proto = parts.next().unwrap_or("");
    if !proto.starts_with("HTTP/") {
        bail!("not an HTTP response: {:?}", line.trim());
    }
    parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| anyhow!("bad status line: {:?}", line.trim()))
}

/// Split a full `Connection: close` response into status and body.
fn split_response(raw: &[u8]) -> Result<(u16, &[u8])> {
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| anyhow!("incomplete HTTP response"))?;
    let head = std::str::from_utf8(&raw[..end]).context("non-UTF-8 response headers")?;
    let status = parse_status_line(head.lines().next().unwrap_or(""))?;
    Ok((status, &raw[end + 4..]))
}

/// Incremental parser for the `text/event-stream` line format.
#[derive(Debug, Default)]
pub struct SseParser {
    event: Option<String>,
    id: Option<String>,
    data: Vec<String>,
}

impl SseParser {
    /// Feed one line (with or without its newline). Returns an event when a blank line ends one.
    pub fn push_line(&mut self, line: &str) -> Option<SseEvent> {
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            if self.data.is_empty() && self.event.is_none() {
                return None;
            }
            let ev = SseEvent {
                event: self.event.take().unwrap_or_else(|| "message".into()),
                id: self.id.take(),
                data: std::mem::take(&mut self.data).join("\n"),
            };
            return Some(ev);
        }
        if line.starts_with(':') {
            return None; // comment
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "event" => self.event = Some(value.to_string()),
            "id" => self.id = Some(value.to_string()),
            "data" => self.data.push(value.to_string()),
            _ => {}
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_base_url() {
        let c = DaemonClient::new("http://127.0.0.1:7270", None).unwrap();
        assert_eq!((c.host.as_str(), c.port), ("127.0.0.1", 7270));
        let c = DaemonClient::new("http://localhost/", None).unwrap();
        assert_eq!((c.host.as_str(), c.port), ("localhost", 80));
        assert!(DaemonClient::new("https://x", None).is_err());
    }

    #[test]
    fn sse_parser_handles_multiline_data_and_comments() {
        let mut p = SseParser::default();
        let lines = [
            ": keepalive\n",
            "id: inbound:a:1\n",
            "event: inbound\n",
            "data: {\"a\":\n",
            "data: 1}\n",
            "\n",
            "event: heartbeat\n",
            "data: {}\r\n",
            "\r\n",
        ];
        let events: Vec<_> = lines.iter().filter_map(|l| p.push_line(l)).collect();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event, "inbound");
        assert_eq!(events[0].id.as_deref(), Some("inbound:a:1"));
        assert_eq!(events[0].data, "{\"a\":\n1}");
        assert_eq!(events[1].event, "heartbeat");
    }

    #[test]
    fn splits_response() {
        let raw = b"HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\n\r\n{\"error\":\"x\"}";
        let (status, body) = split_response(raw).unwrap();
        assert_eq!(status, 404);
        assert_eq!(body, b"{\"error\":\"x\"}");
    }
}
