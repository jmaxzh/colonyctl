//! `fake-codex`: a scripted stand-in for the `codex` executable in colonyctl's tests.
//!
//! It answers `--version` and speaks the subset of the `app-server` JSON-RPC protocol the
//! Codex runtime uses (`initialize`, `skills/extraRoots/set`, `thread/start`,
//! `mcpServerStatus/list`, `turn/start`, `turn/interrupt`, `account/read`,
//! `account/rateLimits/read`), with message shapes taken from the app-server JSON Schema of
//! Codex 0.179.0.
//!
//! What it does is chosen by a scenario ([`Scenario`]): `FAKE_CODEX_SCENARIO` in its
//! environment, or `scenario` in `fake-codex.json` in its `CODEX_HOME` (what tests use, so
//! tests running in parallel never share a scenario through the test process's
//! environment). It logs its command line, selected environment variables and every line
//! it receives to `FAKE_CODEX_LOG`, or `log` in `fake-codex.json`, or `fake-codex.log` in
//! `CODEX_HOME`, one JSON object per line.
//!
//! Like Codex, it refuses `-c` keys with quotes. Like Codex 0.180 without a thread,
//! `mcpServerStatus/list` lists every MCP server of its `-c` overrides and of its
//! configuration files, those switched off with `mcp_servers.<name>.enabled=false`
//! included, with no `runtimeStatus`; `config/read` reports the files merged with the
//! `-c` overrides of `mcp_servers.*`, so a switched-off server says `enabled = false`.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::Duration;

use colonyctl_testkit::{
    FAKE_CODEX_LOG_FILE_NAME, FAKE_CODEX_SCENARIO_FILE_NAME, FAKE_CODEX_VERSION,
};
use serde_json::{Value, json};

/// The environment variable that names a scenario (overrides `fake-codex.json`).
const SCENARIO_ENV_VAR: &str = "FAKE_CODEX_SCENARIO";
/// The environment variable that names the log file (overrides `fake-codex.json`).
const LOG_ENV_VAR: &str = "FAKE_CODEX_LOG";
/// The file in `CODEX_HOME` where a grandchild writes its pid and start time.
const GRANDCHILD_PID_FILE: &str = "grandchild.pid";
/// The file in `CODEX_HOME` that ends the `until-released` scenario's turn.
const RELEASE_FILE: &str = "release";
/// The length of the `long-message` scenario's final message.
const LONG_MESSAGE_CHARS: usize = 10_000;
/// The thread id fake-codex reports.
const THREAD_ID: &str = "thr_fake";

/// What fake-codex does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scenario {
    /// A turn with thinking, a command, a file change, usage updates, an unknown
    /// notification, a broken line and a JSON final message.
    Success,
    /// A turn whose command fails.
    FailingCommand,
    /// A turn that asks for approvals and a user answer, and reports the answers.
    Approval,
    /// A turn that runs until `turn/interrupt`.
    UntilInterrupted,
    /// Exits in the middle of a turn.
    Crash,
    /// Reports an MCP server that is not the job's as active.
    ExtraMcp,
    /// Spawns a grandchild and keeps running when its stdin closes.
    IgnoreStdin,
    /// Exits at once with a configuration error.
    ConfigError,
    /// A turn that runs a command and reports a thinking step every 100 ms (or
    /// `stepsPerTick` of them, from fake-codex.json) until the file [`RELEASE_FILE`]
    /// appears in `CODEX_HOME` (or `turn/interrupt` arrives), then ends like `success`.
    UntilReleased,
    /// A turn whose final message is 10,000 characters long.
    LongMessage,
    /// A turn that hangs once `turn/interrupt` arrives: never answers it, never ends the
    /// turn and ignores its input closing.
    Hang,
}

impl Scenario {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "success" => Self::Success,
            "failing-command" => Self::FailingCommand,
            "approval" => Self::Approval,
            "until-interrupted" => Self::UntilInterrupted,
            "crash" => Self::Crash,
            "extra-mcp" => Self::ExtraMcp,
            "ignore-stdin" => Self::IgnoreStdin,
            "config-error" => Self::ConfigError,
            "until-released" => Self::UntilReleased,
            "long-message" => Self::LongMessage,
            "hang" => Self::Hang,
            _ => return None,
        })
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version") => {
            println!("codex-cli {FAKE_CODEX_VERSION}");
            ExitCode::SUCCESS
        }
        Some("grandchild") => grandchild(args.get(1).map(PathBuf::from)),
        _ if args.last().map(String::as_str) == Some("app-server") => app_server(&args),
        _ => {
            eprintln!("fake-codex: expected `--version` or `[-c key=value]... app-server`");
            ExitCode::from(2)
        }
    }
}

/// This process's start time as `colonyctl_platform::ProcessIdentity` has it, logged
/// next to its pid so that tests tell it from a later process that reuses the pid.
fn own_start_time() -> Option<u64> {
    colonyctl_platform::process_identity(std::process::id())
        .ok()
        .flatten()
        .map(|me| me.start_time)
}

/// A process the `ignore-stdin` scenario leaves behind: writes its pid and start time,
/// then sleeps.
fn grandchild(pid_file: Option<PathBuf>) -> ExitCode {
    if let Some(path) = pid_file {
        let start = own_start_time().unwrap_or(0);
        let _ = std::fs::write(path, format!("{} {start}", std::process::id()));
    }
    std::thread::sleep(Duration::from_secs(600));
    ExitCode::SUCCESS
}

fn app_server(args: &[String]) -> ExitCode {
    let overrides = match parse_overrides(args) {
        Ok(overrides) => overrides,
        Err(e) => {
            eprintln!("Error loading configuration: {e}");
            return ExitCode::from(1);
        }
    };
    let home = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let settings: Value = std::fs::read_to_string(home.join(FAKE_CODEX_SCENARIO_FILE_NAME))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null);
    let scenario_name = std::env::var(SCENARIO_ENV_VAR)
        .ok()
        .or_else(|| settings["scenario"].as_str().map(str::to_owned))
        .unwrap_or_else(|| "success".to_owned());
    let Some(scenario) = Scenario::parse(&scenario_name) else {
        eprintln!("fake-codex: unknown scenario `{scenario_name}`");
        return ExitCode::from(2);
    };
    let log = std::env::var_os(LOG_ENV_VAR)
        .map(PathBuf::from)
        .or_else(|| settings["log"].as_str().map(PathBuf::from))
        .unwrap_or_else(|| home.join(FAKE_CODEX_LOG_FILE_NAME));
    let mut fake = Fake {
        scenario,
        home,
        untrusted_project: settings["untrustedProject"] == Value::Bool(true),
        steps_per_tick: settings["stepsPerTick"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(1)
            .max(1),
        log,
        overrides,
        input: spawn_reader(),
        turns: 0,
    };
    fake.log_start(args);
    if scenario == Scenario::ConfigError {
        eprintln!(
            "Error loading config.toml: invalid type: string \"x\", expected a boolean in `features`"
        );
        return ExitCode::from(1);
    }
    // Like Codex, switching off a server no configuration layer defines leaves an
    // entry without a transport, which fails to load.
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let effective = fake.effective_config(&cwd);
    let defined = effective.get("mcp_servers").and_then(|v| v.as_table());
    for (key, _) in &fake.overrides {
        let parts: Vec<&str> = key.split('.').collect();
        if parts.len() == 3
            && parts[0] == "mcp_servers"
            && parts[2] == "enabled"
            && !defined.is_some_and(|d| d.contains_key(parts[1]))
            && !fake.overrides.iter().any(|(k, _)| {
                k.starts_with(&format!("mcp_servers.{}.", parts[1])) && !k.ends_with(".enabled")
            })
        {
            eprintln!(
                "Error loading config.toml: invalid transport in `mcp_servers.{}`",
                parts[1]
            );
            return ExitCode::from(1);
        }
    }
    // `"grandchild": true` in fake-codex.json leaves a grandchild in any scenario; only
    // a job's Codex gets one, not the short-lived app-servers colonyctl asks questions.
    let in_job = std::env::var_os("COLONYCTL_JOB_ID").is_some();
    if in_job && (scenario == Scenario::IgnoreStdin || settings["grandchild"] == Value::Bool(true))
    {
        fake.spawn_grandchild();
    }
    fake.serve()
}

/// Merges `layer` into `base`: tables merge, anything else is replaced.
fn merge(base: &mut toml::Table, layer: toml::Table) {
    for (key, value) in layer {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(base)), toml::Value::Table(layer)) => merge(base, layer),
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

/// The `-c key=value` overrides, in order. Refuses keys with quotes like Codex, which
/// splits keys at dots without unquoting them.
fn parse_overrides(args: &[String]) -> Result<Vec<(String, String)>, String> {
    let mut overrides = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg != "-c" {
            continue;
        }
        let Some(pair) = iter.next() else {
            return Err("`-c` without a value".to_owned());
        };
        let Some((key, value)) = pair.split_once('=') else {
            return Err(format!("`{pair}` is not key=value"));
        };
        if key.contains('"') || key.contains('\'') || key.split('.').any(str::is_empty) {
            return Err(format!("invalid key `{key}`"));
        }
        // The value must be TOML, like Codex parses it.
        format!("v = {value}")
            .parse::<toml::Table>()
            .map_err(|e| format!("invalid value for `{key}`: {e}"))?;
        overrides.push((key.to_owned(), value.to_owned()));
    }
    Ok(overrides)
}

fn spawn_reader() -> Receiver<Option<String>> {
    let (sender, receiver) = channel();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(line) => {
                    if sender.send(Some(line)).is_err() {
                        return;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = sender.send(None);
    });
    receiver
}

/// What [`Fake::next_within`] found.
enum Next {
    /// A message.
    Message(Value),
    /// Nothing within the timeout.
    Idle,
    /// stdin closed.
    Closed,
}

struct Fake {
    scenario: Scenario,
    home: PathBuf,
    /// Whether project `.codex/` layers are left out, like Codex does for a project it
    /// does not trust (`"untrustedProject": true` in fake-codex.json).
    untrusted_project: bool,
    /// How many thinking steps `until-released` reports every 100 ms (`"stepsPerTick"`
    /// in fake-codex.json, default 1): many make a steady stream of events.
    steps_per_tick: u32,
    log: PathBuf,
    overrides: Vec<(String, String)>,
    input: Receiver<Option<String>>,
    turns: u32,
}

impl Fake {
    fn append_log(&self, entry: &Value) {
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)
        {
            let _ = writeln!(file, "{entry}");
        }
    }

    /// Logs the command line, the working directory and the environment variables the
    /// overrides name (`env_vars`, `env_http_headers`) plus colonyctl's own.
    fn log_start(&self, args: &[String]) {
        let mut names: BTreeSet<String> = ["COLONYCTL_JOB_ID", "COLONYCTL_ATTEMPT", "CODEX_HOME"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        for (key, value) in &self.overrides {
            let names_variables = key.ends_with(".env_vars") || key.ends_with(".env_http_headers");
            if names_variables && let Ok(table) = format!("v = {value}").parse::<toml::Table>() {
                match &table["v"] {
                    toml::Value::Array(items) => {
                        names.extend(items.iter().filter_map(|v| v.as_str()).map(str::to_owned));
                    }
                    toml::Value::Table(headers) => {
                        names.extend(
                            headers
                                .values()
                                .filter_map(|v| v.as_str())
                                .map(str::to_owned),
                        );
                    }
                    _ => {}
                }
            }
        }
        let env: BTreeMap<String, Option<String>> = names
            .into_iter()
            .map(|name| {
                let value = std::env::var(&name).ok();
                (name, value)
            })
            .collect();
        let cwd = std::env::current_dir().ok();
        self.append_log(&json!({
            "argv": args,
            "env": env,
            "cwd": cwd,
            "pid": std::process::id(),
            "startTime": own_start_time(),
        }));
    }

    fn spawn_grandchild(&self) {
        if let Ok(me) = std::env::current_exe() {
            let _ = std::process::Command::new(me)
                .arg("grandchild")
                .arg(self.home.join(GRANDCHILD_PID_FILE))
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
        }
    }

    fn send(&self, message: &Value) {
        self.send_raw(&message.to_string());
    }

    fn send_raw(&self, line: &str) {
        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }

    fn notify(&self, method: &str, params: Value) {
        self.send(&json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    fn respond(&self, id: &Value, result: Value) {
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }

    /// The next message from colonyctl, logged. `None` when stdin closed.
    fn next(&mut self) -> Option<Value> {
        loop {
            let line = self.input.recv().ok().flatten()?;
            let message = serde_json::from_str::<Value>(&line).unwrap_or(Value::String(line));
            self.append_log(&json!({ "recv": message }));
            if !message.is_string() {
                return Some(message);
            }
        }
    }

    /// stdin closed: exit, unless the scenario ignores it.
    fn input_closed(&self) -> ExitCode {
        if self.scenario == Scenario::IgnoreStdin {
            loop {
                std::thread::sleep(Duration::from_secs(60));
            }
        }
        ExitCode::SUCCESS
    }

    fn serve(&mut self) -> ExitCode {
        while let Some(message) = self.next() {
            if let Some(code) = self.handle(&message) {
                return code;
            }
        }
        self.input_closed()
    }

    /// Handles one message outside a scripted wait. Returns an exit code to stop.
    fn handle(&mut self, message: &Value) -> Option<ExitCode> {
        let Some(method) = message["method"].as_str() else {
            return None; // a response to a request fake-codex no longer waits for
        };
        let id = message.get("id").cloned();
        let Some(id) = id else {
            return None; // a notification (`initialized`)
        };
        let params = &message["params"];
        match method {
            "initialize" => self.respond(
                &id,
                json!({
                    "codexHome": self.home,
                    "platformFamily": std::env::consts::FAMILY,
                    "platformOs": std::env::consts::OS,
                    "userAgent": format!("fake-codex/{FAKE_CODEX_VERSION}"),
                }),
            ),
            "skills/extraRoots/set" => self.respond(&id, json!({})),
            "thread/start" => self.thread_start(&id, params),
            "mcpServerStatus/list" => self.mcp_status(&id),
            "config/read" => {
                let cwd = params["cwd"]
                    .as_str()
                    .map(PathBuf::from)
                    .or_else(|| std::env::current_dir().ok())
                    .unwrap_or_else(|| PathBuf::from("."));
                let mut config = self.effective_config(&cwd);
                self.apply_mcp_overrides(&mut config);
                let config = serde_json::to_value(config).unwrap_or(Value::Null);
                self.respond(&id, json!({ "config": config, "origins": {} }));
            }
            "turn/start" => return self.turn_start(&id, params),
            "turn/interrupt" => self.respond(&id, json!({})),
            "account/read" => self.respond(
                &id,
                json!({
                    "account": { "type": "chatgpt", "email": "user@example.test", "planType": "pro" },
                    "requiresOpenaiAuth": true
                }),
            ),
            "account/rateLimits/read" => self.respond(
                &id,
                json!({
                    "rateLimits": {
                        "limitId": "codex",
                        "planType": "pro",
                        "primary": { "usedPercent": 42, "windowDurationMins": 300, "resetsAt": 1_798_018_000 },
                        "secondary": { "usedPercent": 7, "windowDurationMins": 10080, "resetsAt": 1_798_600_000 }
                    },
                    "rateLimitsByLimitId": null
                }),
            ),
            _ => self.send(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("fake-codex does not implement `{method}`") }
            })),
        }
        None
    }

    fn thread_start(&self, id: &Value, params: &Value) {
        let cwd = params["cwd"].as_str().unwrap_or(".").to_owned();
        let sessions = self
            .home
            .join("sessions")
            .join("2026")
            .join("12")
            .join("22");
        let rollout = sessions.join(format!("rollout-2026-12-22T00-00-00-{THREAD_ID}.jsonl"));
        let _ = std::fs::create_dir_all(&sessions);
        let _ = std::fs::write(&rollout, "{\"type\":\"session_meta\"}\n");
        let thread = json!({
            "id": THREAD_ID,
            "sessionId": THREAD_ID,
            "cliVersion": FAKE_CODEX_VERSION,
            "createdAt": 1_798_000_000,
            "updatedAt": 1_798_000_000,
            "cwd": cwd,
            "ephemeral": false,
            "modelProvider": "openai",
            "path": rollout,
            "preview": "",
            "source": "appServer",
            "status": { "type": "idle" },
            "turns": []
        });
        self.notify("thread/started", json!({ "thread": thread }));
        self.respond(
            id,
            json!({
                "thread": thread,
                "model": params["model"].as_str().unwrap_or("gpt-fake"),
                "modelProvider": "openai",
                "cwd": cwd,
                "approvalPolicy": params["approvalPolicy"],
                "approvalsReviewer": "user",
                "sandbox": self.sandbox(params["sandbox"].as_str().unwrap_or("workspace-write")),
                "reasoningEffort": null
            }),
        );
    }

    /// The sandbox policy Codex would apply for `mode`: for `workspace-write` the
    /// `sandbox_workspace_write` table of `CODEX_HOME/config.toml`, overridden by `-c`.
    fn sandbox(&self, mode: &str) -> Value {
        let kind = match mode {
            "read-only" => "readOnly",
            "danger-full-access" => "dangerFullAccess",
            _ => "workspaceWrite",
        };
        if kind != "workspaceWrite" {
            return json!({ "type": kind });
        }
        let mut settings: BTreeMap<String, Value> = BTreeMap::new();
        if let Ok(text) = std::fs::read_to_string(self.home.join("config.toml"))
            && let Ok(table) = text.parse::<toml::Table>()
            && let Some(configured) = table
                .get("sandbox_workspace_write")
                .and_then(|v| v.as_table())
        {
            for (key, value) in configured {
                if let Ok(value) = serde_json::to_value(value) {
                    settings.insert(key.clone(), value);
                }
            }
        }
        for (key, value) in &self.overrides {
            if let Some(name) = key.strip_prefix("sandbox_workspace_write.")
                && let Ok(table) = format!("v = {value}").parse::<toml::Table>()
                && let Ok(value) = serde_json::to_value(&table["v"])
            {
                settings.insert(name.to_owned(), value);
            }
        }
        json!({
            "type": kind,
            "writableRoots": settings.get("writable_roots").cloned().unwrap_or_else(|| json!([])),
            "networkAccess": settings.get("network_access").cloned().unwrap_or(Value::Bool(false)),
        })
    }

    /// The MCP servers Codex would start: those of the overrides and of
    /// `CODEX_HOME/config.toml`, minus those switched off.
    /// The configuration Codex would use from `cwd`: `CODEX_HOME/config.toml`, then the
    /// `.codex/config.toml` of every directory from the project root (the nearest
    /// ancestor with `.git`, else `cwd` itself) down to `cwd`, unless the project is
    /// untrusted; later layers win.
    fn effective_config(&self, cwd: &Path) -> toml::Table {
        let mut layers = vec![self.home.join("config.toml")];
        if !self.untrusted_project {
            let root = cwd
                .ancestors()
                .find(|dir| dir.join(".git").exists())
                .unwrap_or(cwd);
            let mut dirs: Vec<&Path> = cwd.ancestors().take_while(|d| *d != root).collect();
            dirs.push(root);
            dirs.reverse();
            layers.extend(dirs.iter().map(|d| d.join(".codex").join("config.toml")));
        }
        let mut merged = toml::Table::new();
        for layer in layers {
            if let Ok(text) = std::fs::read_to_string(&layer)
                && let Ok(table) = text.parse::<toml::Table>()
            {
                merge(&mut merged, table);
            }
        }
        merged
    }

    /// Merges the `-c` overrides of `mcp_servers.<name>.<key>` into `config`, as Codex's
    /// effective configuration has them (`true` and `false` as booleans).
    fn apply_mcp_overrides(&self, config: &mut toml::Table) {
        for (key, value) in &self.overrides {
            let parts: Vec<&str> = key.split('.').collect();
            let [section, name, field] = parts[..] else {
                continue;
            };
            if section != "mcp_servers" {
                continue;
            }
            let value = match value.as_str() {
                "true" => toml::Value::Boolean(true),
                "false" => toml::Value::Boolean(false),
                other => toml::Value::String(other.trim_matches('"').to_owned()),
            };
            let servers = config
                .entry("mcp_servers")
                .or_insert_with(|| toml::Value::Table(toml::Table::new()));
            if let Some(servers) = servers.as_table_mut() {
                let server = servers
                    .entry(name)
                    .or_insert_with(|| toml::Value::Table(toml::Table::new()));
                if let Some(server) = server.as_table_mut() {
                    server.insert(field.to_owned(), value);
                }
            }
        }
    }

    /// Every configured MCP server, switched off or not, like Codex 0.180 without a
    /// thread: the job's own (from `-c`), the configuration files' and, in the
    /// `extra-mcp` scenario, an active `github` server.
    fn mcp_status(&self, id: &Value) {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let mut config = self.effective_config(&cwd);
        self.apply_mcp_overrides(&mut config);
        let mut servers: BTreeSet<String> = config
            .get("mcp_servers")
            .and_then(|v| v.as_table())
            .map(|servers| servers.keys().cloned().collect())
            .unwrap_or_default();
        if self.scenario == Scenario::ExtraMcp {
            servers.insert("github".to_owned());
        }
        let data: Vec<Value> = servers
            .iter()
            .map(|name| {
                json!({ "name": name, "runtimeStatus": null, "authStatus": "unsupported", "tools": {}, "resources": [], "resourceTemplates": [] })
            })
            .collect();
        self.respond(id, json!({ "data": data, "nextCursor": null }));
    }

    fn turn_start(&mut self, id: &Value, params: &Value) -> Option<ExitCode> {
        self.turns += 1;
        let turn = format!("turn_{}", self.turns);
        let cwd = self.cwd();
        self.respond(
            id,
            json!({ "turn": { "id": turn, "items": [], "status": "inProgress" } }),
        );
        self.notify(
            "turn/started",
            json!({ "threadId": THREAD_ID, "turn": { "id": turn, "items": [], "status": "inProgress" } }),
        );
        let item = |method: &str, item: Value| {
            let at = if method == "item/started" {
                "startedAtMs"
            } else {
                "completedAtMs"
            };
            json!({ "threadId": THREAD_ID, "turnId": turn, at: 1_798_000_000_000_i64, "item": item })
        };
        let verdict_requested = params.get("outputSchema").is_some_and(|s| !s.is_null());
        let final_message = |fake: &Fake, verdict: &str, summary: &str| {
            let text = if verdict_requested {
                json!({ "verdict": verdict, "summary": summary }).to_string()
            } else {
                summary.to_owned()
            };
            fake.notify(
                "item/completed",
                item("item/completed", json!({ "type": "agentMessage", "id": "msg_1", "text": text, "phase": "final_answer" })),
            );
        };
        match self.scenario {
            Scenario::Success | Scenario::ExtraMcp | Scenario::IgnoreStdin => {
                self.notify(
                    "item/completed",
                    item("item/completed", json!({ "type": "reasoning", "id": "rs_1", "summary": ["Thinking about the task."], "content": [] })),
                );
                let command = json!({ "type": "commandExecution", "id": "call_1", "command": "echo hello", "commandActions": [], "cwd": cwd, "status": "inProgress" });
                self.notify("item/started", item("item/started", command));
                self.notify(
                    "item/commandExecution/outputDelta",
                    json!({ "threadId": THREAD_ID, "turnId": turn, "itemId": "call_1", "delta": "hello\n" }),
                );
                self.notify(
                    "item/completed",
                    item("item/completed", json!({ "type": "commandExecution", "id": "call_1", "command": "echo hello", "commandActions": [], "cwd": cwd, "status": "completed", "aggregatedOutput": "hello\n", "exitCode": 0, "durationMs": 15 })),
                );
                let file = Path::new(&cwd).join("hello.txt");
                let change = json!({ "type": "fileChange", "id": "fc_1", "status": "inProgress", "changes": [{ "path": file, "kind": { "type": "add" }, "diff": "hello\n" }] });
                self.notify("item/started", item("item/started", change.clone()));
                let mut done = change;
                done["status"] = json!("completed");
                self.notify("item/completed", item("item/completed", done));
                self.usage(&turn, 1000, 200, 50, 10);
                self.notify(
                    "thread/someFutureNotification",
                    json!({ "threadId": THREAD_ID, "extra": [1, 2, 3] }),
                );
                self.send_raw("this line is not JSON");
                self.usage(&turn, 2000, 500, 80, 20);
                final_message(self, "passed", "all good");
                self.complete(&turn, "completed", None);
            }
            Scenario::FailingCommand => {
                self.notify(
                    "item/completed",
                    item("item/completed", json!({ "type": "commandExecution", "id": "call_1", "command": "npm test", "commandActions": [], "cwd": cwd, "status": "failed", "aggregatedOutput": "1 failing\n", "exitCode": 2, "durationMs": 40 })),
                );
                final_message(self, "failed", "the tests fail");
                self.complete(&turn, "completed", None);
            }
            Scenario::Approval => {
                let inside = Path::new(&cwd).join("inside.txt");
                self.notify(
                    "item/started",
                    item("item/started", json!({ "type": "fileChange", "id": "fc_2", "status": "inProgress", "changes": [{ "path": inside, "kind": { "type": "add" }, "diff": "x\n" }] })),
                );
                let requests = [
                    (
                        "item/commandExecution/requestApproval",
                        json!({ "threadId": THREAD_ID, "turnId": turn, "itemId": "call_2", "startedAtMs": 1, "command": "curl https://example.test", "cwd": cwd, "reason": "needs network" }),
                    ),
                    (
                        "item/fileChange/requestApproval",
                        json!({ "threadId": THREAD_ID, "turnId": turn, "itemId": "fc_2", "startedAtMs": 1 }),
                    ),
                    (
                        "item/fileChange/requestApproval",
                        json!({ "threadId": THREAD_ID, "turnId": turn, "itemId": "fc_3", "startedAtMs": 1, "grantRoot": "/" }),
                    ),
                    (
                        "item/tool/requestUserInput",
                        json!({ "threadId": THREAD_ID, "turnId": turn, "itemId": "q_1", "questions": [{ "id": "device", "header": "Device", "question": "Which device?" }] }),
                    ),
                    ("attestation/generate", json!({})),
                ];
                let mut answers = Vec::new();
                for (n, (method, params)) in requests.into_iter().enumerate() {
                    let request_id = json!(format!("srv-{n}"));
                    self.send(&json!({ "jsonrpc": "2.0", "id": request_id, "method": method, "params": params }));
                    match self.wait_for_response(&request_id) {
                        Ok(answer) => answers.push(answer),
                        Err(code) => return Some(code),
                    }
                }
                let summary: Vec<String> = answers
                    .iter()
                    .map(|a| {
                        a["result"]["decision"]
                            .as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| a["result"].to_string())
                    })
                    .collect();
                final_message(self, "blocked", &summary.join(","));
                self.complete(&turn, "completed", None);
            }
            Scenario::Hang => {
                let command = json!({ "type": "commandExecution", "id": "call_1", "command": "sleep 600", "commandActions": [], "cwd": cwd, "status": "inProgress" });
                self.notify("item/started", item("item/started", command));
                loop {
                    let Some(message) = self.next() else {
                        return Some(self.input_closed());
                    };
                    if message["method"] == "turn/interrupt" {
                        loop {
                            std::thread::sleep(Duration::from_secs(60));
                        }
                    }
                    if let Some(code) = self.handle(&message) {
                        return Some(code);
                    }
                }
            }
            Scenario::UntilInterrupted => {
                let command = json!({ "type": "commandExecution", "id": "call_1", "command": "sleep 600", "commandActions": [], "cwd": cwd, "status": "inProgress" });
                self.notify("item/started", item("item/started", command));
                loop {
                    let Some(message) = self.next() else {
                        return Some(self.input_closed());
                    };
                    if message["method"] == "turn/interrupt" {
                        self.notify(
                            "item/completed",
                            item("item/completed", json!({ "type": "commandExecution", "id": "call_1", "command": "sleep 600", "commandActions": [], "cwd": cwd, "status": "declined" })),
                        );
                        self.complete(&turn, "interrupted", None);
                        self.respond(&message["id"], json!({}));
                        break;
                    }
                    if let Some(code) = self.handle(&message) {
                        return Some(code);
                    }
                }
            }
            Scenario::Crash => {
                let command = json!({ "type": "commandExecution", "id": "call_1", "command": "make", "commandActions": [], "cwd": cwd, "status": "inProgress" });
                self.notify("item/started", item("item/started", command));
                eprintln!("fake-codex: crashing in the middle of a turn");
                return Some(ExitCode::from(3));
            }
            Scenario::UntilReleased => {
                let command = json!({ "type": "commandExecution", "id": "call_1", "command": "make test", "commandActions": [], "cwd": cwd, "status": "inProgress" });
                self.notify("item/started", item("item/started", command));
                let release = self.home.join(RELEASE_FILE);
                let mut tick = 0_u32;
                let mut step = 0_u64;
                let interrupted = loop {
                    if release.exists() {
                        break false;
                    }
                    match self.next_within(Duration::from_millis(100)) {
                        Next::Closed => return Some(self.input_closed()),
                        Next::Message(message) if message["method"] == "turn/interrupt" => {
                            self.respond(&message["id"], json!({}));
                            break true;
                        }
                        Next::Message(message) => {
                            if let Some(code) = self.handle(&message) {
                                return Some(code);
                            }
                        }
                        Next::Idle => {
                            tick += 1;
                            for _ in 0..self.steps_per_tick {
                                step += 1;
                                let id = format!("rs_{step}");
                                self.notify(
                                    "item/completed",
                                    item("item/completed", json!({ "type": "reasoning", "id": id, "summary": [format!("Still testing ({step}).")], "content": [] })),
                                );
                            }
                        }
                    }
                };
                let status = if interrupted { "declined" } else { "completed" };
                self.notify(
                    "item/completed",
                    item("item/completed", json!({ "type": "commandExecution", "id": "call_1", "command": "make test", "commandActions": [], "cwd": cwd, "status": status, "aggregatedOutput": "ok\n", "exitCode": 0, "durationMs": 15 })),
                );
                if interrupted {
                    self.complete(&turn, "interrupted", None);
                } else {
                    self.usage(&turn, 3000, 1000, 90, 30);
                    final_message(self, "passed", &format!("released after {tick} ticks"));
                    self.complete(&turn, "completed", None);
                }
            }
            Scenario::LongMessage => {
                let text = "x".repeat(LONG_MESSAGE_CHARS);
                self.notify(
                    "item/completed",
                    item("item/completed", json!({ "type": "agentMessage", "id": "msg_0", "text": text, "phase": "commentary" })),
                );
                final_message(self, "passed", "long message sent");
                self.complete(&turn, "completed", None);
            }
            Scenario::ConfigError => {}
        }
        None
    }

    /// The next message from colonyctl if one arrives within `timeout`, logged.
    fn next_within(&mut self, timeout: Duration) -> Next {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let line = match self.input.recv_timeout(left) {
                Ok(Some(line)) => line,
                Ok(None) | Err(RecvTimeoutError::Disconnected) => return Next::Closed,
                Err(RecvTimeoutError::Timeout) => return Next::Idle,
            };
            let message = serde_json::from_str::<Value>(&line).unwrap_or(Value::String(line));
            self.append_log(&json!({ "recv": message }));
            if !message.is_string() {
                return Next::Message(message);
            }
        }
    }

    /// Waits for colonyctl's answer to a server request, handling other messages.
    fn wait_for_response(&mut self, id: &Value) -> Result<Value, ExitCode> {
        loop {
            let Some(message) = self.next() else {
                return Err(self.input_closed());
            };
            if message.get("method").is_none() && message.get("id") == Some(id) {
                return Ok(message);
            }
            if let Some(code) = self.handle(&message) {
                return Err(code);
            }
        }
    }

    fn usage(&self, turn: &str, input: u64, cached: u64, output: u64, reasoning: u64) {
        let total = json!({
            "inputTokens": input,
            "cachedInputTokens": cached,
            "outputTokens": output,
            "reasoningOutputTokens": reasoning,
            "totalTokens": input + output
        });
        self.notify(
            "thread/tokenUsage/updated",
            json!({ "threadId": THREAD_ID, "turnId": turn, "tokenUsage": { "last": total, "total": total, "modelContextWindow": 272000 } }),
        );
    }

    fn complete(&self, turn: &str, status: &str, error: Option<Value>) {
        self.notify(
            "turn/completed",
            json!({ "threadId": THREAD_ID, "turn": { "id": turn, "items": [], "status": status, "error": error } }),
        );
    }

    fn cwd(&self) -> String {
        std::env::current_dir()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}
