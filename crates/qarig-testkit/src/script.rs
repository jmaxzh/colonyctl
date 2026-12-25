//! What the `script` scenario of `fake-codex` and `fake-claude` does, and the small MCP
//! client both use to call the tools of a job's servers.
//!
//! The scenario file holds one list of [`Action`]s per turn:
//!
//! ```json
//! { "scenario": "script", "turns": [
//!   [ { "write": "a.png", "hex": "89504e47" },
//!     { "tool": "report_check", "args": { "id": "A1", "status": "passed", "observation": "…",
//!                                         "evidence": [{ "path": "{cwd}/a.png", "description": "…" }] } },
//!     { "final": "done", "verdict": "passed" } ] ] }
//! ```
//!
//! `{cwd}` in a tool's arguments and in `write` stands for the working directory. A turn the
//! script has no list for ends at once with the message `nothing more to do`.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

/// The name of the scenario.
pub const SCRIPT_SCENARIO: &str = "script";

/// One thing the agent does in a turn.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Calls a tool of the job's MCP server that offers it.
    Tool {
        /// The tool.
        tool: String,
        /// Its arguments.
        args: Value,
    },
    /// Writes a message that is not the final one.
    Say(String),
    /// Writes a file.
    Write {
        /// The path, relative to the working directory or absolute.
        path: String,
        /// The content.
        bytes: Vec<u8>,
    },
    /// Waits.
    Sleep(Duration),
    /// Waits until a message arrives while the turn runs (`turn/steer`, or a user message on
    /// Claude Code's input).
    WaitMessage,
    /// Waits until this file exists in the agent's configuration directory. Messages that
    /// arrive meanwhile are read.
    WaitFile(String),
    /// Reads no message any more until the turn is over, and waits for this file in the agent's
    /// configuration directory (Claude Code reads what arrives while it writes its last answer
    /// in a turn of its own).
    Deaf(String),
    /// Ends the process in the middle of the turn.
    Crash,
    /// Ends the turn with a message, and a verdict if one was asked for.
    Final {
        /// The message.
        text: String,
        /// `passed`, `failed` or `blocked`.
        verdict: String,
    },
}

fn text(value: &Value, key: &str) -> Option<String> {
    value.get(key)?.as_str().map(str::to_owned)
}

impl Action {
    fn parse(value: &Value) -> Result<Self, String> {
        if let Some(tool) = text(value, "tool") {
            let args = value.get("args").cloned().unwrap_or_else(|| json!({}));
            return Ok(Self::Tool { tool, args });
        }
        if let Some(say) = text(value, "say") {
            return Ok(Self::Say(say));
        }
        if let Some(path) = text(value, "write") {
            let bytes = match (text(value, "text"), text(value, "hex")) {
                (Some(text), _) => text.into_bytes(),
                (None, Some(hex)) => (0..hex.len() / 2)
                    .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16))
                    .collect::<Result<_, _>>()
                    .map_err(|e| format!("bad hex in {value}: {e}"))?,
                (None, None) => Vec::new(),
            };
            return Ok(Self::Write { path, bytes });
        }
        if let Some(ms) = value.get("sleepMs").and_then(Value::as_u64) {
            return Ok(Self::Sleep(Duration::from_millis(ms)));
        }
        if let Some(name) = text(value, "deafUntilFile") {
            return Ok(Self::Deaf(name));
        }
        if value.get("waitMessage").is_some() {
            return Ok(Self::WaitMessage);
        }
        if let Some(name) = text(value, "waitFile") {
            return Ok(Self::WaitFile(name));
        }
        if value.get("crash").is_some() {
            return Ok(Self::Crash);
        }
        if let Some(end) = text(value, "final") {
            let verdict = text(value, "verdict").unwrap_or_else(|| "passed".to_owned());
            return Ok(Self::Final { text: end, verdict });
        }
        Err(format!("unknown script action: {value}"))
    }
}

/// The actions of turn `turn` (counted from 0) of the scenario file `settings`; always ends
/// with [`Action::Final`] or [`Action::Crash`].
pub fn actions(settings: &Value, turn: usize) -> Result<Vec<Action>, String> {
    let mut actions = match settings["turns"].get(turn).and_then(Value::as_array) {
        Some(list) => list.iter().map(Action::parse).collect::<Result<_, _>>()?,
        None => Vec::new(),
    };
    if !matches!(actions.last(), Some(Action::Final { .. } | Action::Crash)) {
        actions.push(Action::Final {
            text: "nothing more to do".to_owned(),
            verdict: "passed".to_owned(),
        });
    }
    Ok(actions)
}

/// `{cwd}` replaced by the working directory in every string of `value`.
pub fn with_cwd(value: &Value, cwd: &Path) -> Value {
    match value {
        Value::String(text) => Value::String(text.replace("{cwd}", &cwd.to_string_lossy())),
        Value::Array(items) => items.iter().map(|v| with_cwd(v, cwd)).collect(),
        Value::Object(map) => map
            .iter()
            .map(|(k, v)| (k.clone(), with_cwd(v, cwd)))
            .collect(),
        other => other.clone(),
    }
}

/// Writes a [`Action::Write`]'s file.
pub fn write_file(path: &str, bytes: &[u8], cwd: &Path) -> std::io::Result<()> {
    let path = cwd.join(path.replace("{cwd}", &cwd.to_string_lossy()));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, bytes)
}

/// POSTs `body` to an `http://host:port/path` URL with extra headers; the status and the
/// response's body.
pub fn http_post(
    url: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Result<(u16, String), String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("not an http URL: {url}"))?;
    let (host, path) = match rest.split_once('/') {
        Some((host, path)) => (host, format!("/{path}")),
        None => (rest, "/".to_owned()),
    };
    let mut stream = TcpStream::connect(host).map_err(|e| e.to_string())?;
    let timeout = Some(Duration::from_secs(20));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);
    let mut head = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream
        .write_all(head.as_bytes())
        .and_then(|()| stream.write_all(body))
        .map_err(|e| e.to_string())?;
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .map_err(|e| e.to_string())?;
    let response = String::from_utf8_lossy(&response);
    let status = response
        .split_whitespace()
        .nth(1)
        .and_then(|status| status.parse().ok())
        .ok_or_else(|| "no status line".to_owned())?;
    let body = response
        .split_once("\r\n\r\n")
        .map(|(_, body)| body.to_owned())
        .unwrap_or_default();
    Ok((status, body))
}

/// A client of one streamable HTTP MCP server that answers with plain JSON.
#[derive(Debug)]
pub struct McpClient {
    url: String,
    next: u64,
}

impl McpClient {
    /// Connects: `initialize` and `notifications/initialized`.
    pub fn connect(url: &str) -> Result<Self, String> {
        let mut client = Self {
            url: url.to_owned(),
            next: 1,
        };
        client.request(
            "initialize",
            &json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "qarig-testkit", "version": "0" }
            }),
        )?;
        client.post(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))?;
        Ok(client)
    }

    fn post(&self, message: &Value) -> Result<(u16, String), String> {
        http_post(
            &self.url,
            &[
                ("Content-Type", "application/json"),
                ("Accept", "text/event-stream, application/json"),
                ("MCP-Protocol-Version", "2025-06-18"),
            ],
            message.to_string().as_bytes(),
        )
    }

    fn request(&mut self, method: &str, params: &Value) -> Result<Value, String> {
        let id = self.next;
        self.next += 1;
        let (status, body) =
            self.post(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))?;
        if status != 200 {
            return Err(format!("`{method}` answered {status}: {body}"));
        }
        let mut answer: Value =
            serde_json::from_str(&body).map_err(|e| format!("`{method}`: {e}: {body}"))?;
        match answer.get("error") {
            Some(error) => Err(error["message"].as_str().unwrap_or("an error").to_owned()),
            None => Ok(answer["result"].take()),
        }
    }

    /// The server's tools as `tools/list` returns them.
    pub fn tools(&mut self) -> Result<Vec<Value>, String> {
        let result = self.request("tools/list", &json!({}))?;
        Ok(result["tools"].as_array().cloned().unwrap_or_default())
    }

    /// Calls a tool; returns the whole result (`content`, `isError`).
    pub fn call(&mut self, tool: &str, args: &Value) -> Result<Value, String> {
        self.request("tools/call", &json!({ "name": tool, "arguments": args }))
    }
}

/// Calls `tool` on the first of `servers` (name and URL) that offers it; returns the
/// server's name and the result, as an error result when none does or the call fails.
pub fn call_tool(servers: &[(String, String)], tool: &str, args: &Value) -> (String, Value) {
    let failed =
        |why: String| json!({ "content": [{ "type": "text", "text": why }], "isError": true });
    let mut last = format!("no MCP server offers `{tool}`");
    for (name, url) in servers {
        let mut client = match McpClient::connect(url) {
            Ok(client) => client,
            Err(e) => {
                last = format!("{name}: {e}");
                continue;
            }
        };
        let offered = client
            .tools()
            .is_ok_and(|tools| tools.iter().any(|t| t["name"] == tool));
        if offered {
            let result = client.call(tool, args).unwrap_or_else(failed);
            return (name.clone(), result);
        }
    }
    let name = servers.first().map(|(n, _)| n.clone()).unwrap_or_default();
    (name, failed(last))
}
