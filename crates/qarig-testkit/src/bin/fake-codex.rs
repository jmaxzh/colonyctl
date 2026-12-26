//! `fake-codex`: a scripted stand-in for the `codex` executable in qarig's tests.
//!
//! It answers `--version` and speaks the subset of the `app-server` JSON-RPC protocol the
//! Codex runtime uses (`initialize`, `skills/extraRoots/set`, `thread/start`,
//! `thread/fork`, `mcpServerStatus/list`, `turn/start`, `turn/steer`, `turn/interrupt`, `account/read`, `model/list`,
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
//! The `script` scenario plays the `turns` of `fake-codex.json` (`qarig_testkit::script`): it
//! calls the tools of the job's MCP servers over HTTP and reads messages `turn/steer` brings.
//! `thread/fork` gives a new thread with the old one's totals; `turn/steer` fails as Codex
//! 0.180 does when no turn runs or another one does.
//!
//! The `success` scenario reports the account's quota (`account/rateLimits/updated`)
//! after its last response, as Codex does. `rateLimits` in `fake-codex.json` replaces what
//! `account/rateLimits/read` answers, `models` what `model/list` does; with
//! `loggedOut`, nobody is logged in.
//!
//! Like Codex, it refuses `-c` keys with quotes. Like Codex 0.180 without a thread,
//! `mcpServerStatus/list` lists every MCP server of its `-c` overrides and of its
//! configuration files, those switched off with `mcp_servers.<name>.enabled=false`
//! included, with no `runtimeStatus`; `config/read` reports the files merged with the
//! `-c` overrides of `mcp_servers.*`, so a switched-off server says `enabled = false`.
//!
//! When `-c otel.exporter` names an `otlp-http` endpoint, it sends OTLP/HTTP logs there
//! (protobuf, or JSON for `protocol="json"`) when a turn ends, shaped like the Codex
//! events spikes S1 and S4 saw: a `codex.user_prompt` record and one `codex.sse_event`
//! record (`event.kind = response.completed`) per response, with token counts that add up
//! to the turn's `thread/tokenUsage/updated` totals; the `success` scenario adds a first,
//! 2-token response that the totals do not count (S4's background request). Every record
//! carries `conversation.id` and, like Codex's, the account id ([`FAKE_CODEX_ACCOUNT_ID`])
//! and e-mail address ([`FAKE_CODEX_EMAIL`]), so tests can check that neither leaves the
//! node. The resource gets `OTEL_RESOURCE_ATTRIBUTES`. When its input closes, it sends one
//! metric data point (`fake_codex.turns`, a made-up name) to `-c otel.metrics_exporter`,
//! as Codex sends its last metrics only on a graceful exit.
//!
//! `thread/start` creates a rollout file of its own under `CODEX_HOME/sessions` (a file
//! name unique to the process, so jobs never share one) with a `session_meta` line, and
//! every usage update appends a `token_usage_record` line, shaped like Codex 0.180's, for
//! the response that added the difference: the same token counts as that response's
//! telemetry record, with a `response_id` unique to the process. The records add up to
//! the protocol totals, except in the `rollout-mismatch` scenario; the background request
//! of `success` is in the telemetry only, as spike S4 saw.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::Duration;

use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue, any_value};
use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use opentelemetry_proto::tonic::metrics::v1::{
    Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics, Sum, metric, number_data_point,
};
use opentelemetry_proto::tonic::resource::v1::Resource;
use prost::Message as _;
use qarig_testkit::{
    FAKE_CODEX_ACCOUNT_ID, FAKE_CODEX_EMAIL, FAKE_CODEX_LOG_FILE_NAME,
    FAKE_CODEX_SCENARIO_FILE_NAME, FAKE_CODEX_VERSION,
    script::{self, Action, McpClient},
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
/// The thread id fake-codex reports for a thread it starts; a fork gets one of its own.
const THREAD_ID: &str = "thr_fake";
/// How many output tokens the `rollout-mismatch` scenario's last rollout record leaves out.
const ROLLOUT_MISMATCH_OUTPUT: u64 = 7;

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
    /// Reports the MCP server of ChatGPT apps as active.
    ChatgptApps,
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
    /// Like `success`, but the rollout's last `token_usage_record` reports
    /// [`ROLLOUT_MISMATCH_OUTPUT`] fewer output tokens than the response had, so the
    /// rollout does not add up to the protocol totals.
    RolloutMismatch,
    /// Plays the `turns` of fake-codex.json ([`script`]): calls the tools of the job's MCP
    /// servers, writes files, waits for `turn/steer`.
    Script,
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
            "chatgpt-apps" => Self::ChatgptApps,
            "ignore-stdin" => Self::IgnoreStdin,
            "config-error" => Self::ConfigError,
            "until-released" => Self::UntilReleased,
            "long-message" => Self::LongMessage,
            "hang" => Self::Hang,
            "rollout-mismatch" => Self::RolloutMismatch,
            "script" => Self::Script,
            _ => return None,
        })
    }
}

/// The account's quota as Codex reports it (`RateLimitSnapshot`), with the primary
/// window `used_percent` used.
fn rate_limits(used_percent: u32) -> Value {
    json!({
        "limitId": "codex",
        "planType": "pro",
        "primary": { "usedPercent": used_percent, "windowDurationMins": 300, "resetsAt": 1_798_018_000 },
        "secondary": { "usedPercent": 7, "windowDurationMins": 10080, "resetsAt": 1_798_600_000 }
    })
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

/// This process's start time as `qarig_platform::ProcessIdentity` has it, logged
/// next to its pid so that tests tell it from a later process that reuses the pid.
fn own_start_time() -> Option<u64> {
    qarig_platform::process_identity(std::process::id())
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
        otlp: Otlp::from_overrides(&overrides),
        log,
        overrides,
        input: spawn_reader(),
        turns: 0,
        totals: Tokens::default(),
        responses: Vec::new(),
        run_id: run_id(),
        quota: settings
            .get("rateLimits")
            .filter(|q| q.is_object())
            .cloned(),
        rollout: None,
        records: 0,
        thread: THREAD_ID.to_owned(),
        active_turn: None,
        steered: Vec::new(),
        settings,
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
    // a job's Codex gets one, not the short-lived app-servers qarig asks questions.
    let in_job = std::env::var_os("QARIG_JOB_ID").is_some();
    if in_job
        && (scenario == Scenario::IgnoreStdin || fake.settings["grandchild"] == Value::Bool(true))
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

/// Token counts of a response, or a thread's totals: input (cached included), cached,
/// output (reasoning included), reasoning.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Tokens {
    input: u64,
    cached: u64,
    output: u64,
    reasoning: u64,
}

/// An `otlp-http` exporter from a `-c otel.*` override.
#[derive(Debug, Clone)]
struct Exporter {
    url: String,
    json: bool,
}

/// Where fake-codex sends OpenTelemetry, and the resource it reports.
#[derive(Debug, Clone, Default)]
struct Otlp {
    logs: Option<Exporter>,
    metrics: Option<Exporter>,
    resource: Vec<KeyValue>,
}

impl Otlp {
    fn from_overrides(overrides: &[(String, String)]) -> Self {
        let exporter = |key: &str| {
            let (_, value) = overrides.iter().rev().find(|(k, _)| k == key)?;
            let table = format!("v = {value}").parse::<toml::Table>().ok()?;
            let http = table.get("v")?.get("otlp-http")?;
            Some(Exporter {
                url: http.get("endpoint")?.as_str()?.to_owned(),
                json: http.get("protocol").and_then(|p| p.as_str()) == Some("json"),
            })
        };
        let mut resource = vec![text_kv("service.name", "fake-codex")];
        if let Ok(attributes) = std::env::var("OTEL_RESOURCE_ATTRIBUTES") {
            for pair in attributes.split(',') {
                if let Some((key, value)) = pair.split_once('=') {
                    resource.push(text_kv(&percent_decode(key), &percent_decode(value)));
                }
            }
        }
        Self {
            logs: exporter("otel.exporter"),
            metrics: exporter("otel.metrics_exporter"),
            resource,
        }
    }
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok());
        match (bytes[i], hex.and_then(|h| u8::from_str_radix(h, 16).ok())) {
            (b'%', Some(byte)) => {
                out.push(byte);
                i += 3;
            }
            (byte, _) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn kv(key: &str, value: any_value::Value) -> KeyValue {
    KeyValue {
        key: key.to_owned(),
        value: Some(AnyValue { value: Some(value) }),
        ..KeyValue::default()
    }
}

fn text_kv(key: &str, value: &str) -> KeyValue {
    kv(key, any_value::Value::StringValue(value.to_owned()))
}

fn int_kv(key: &str, value: u64) -> KeyValue {
    kv(
        key,
        any_value::Value::IntValue(i64::try_from(value).unwrap_or(i64::MAX)),
    )
}

/// Nanoseconds since the Unix epoch.
fn now_nanos() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// POSTs `body` to an `http://host:port/path` URL; returns the status code.
fn post(url: &str, content_type: &str, body: &[u8]) -> Result<u16, String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("not an http URL: {url}"))?;
    let (host, path) = match rest.split_once('/') {
        Some((host, path)) => (host, format!("/{path}")),
        None => (rest, "/".to_owned()),
    };
    let mut stream = TcpStream::connect(host).map_err(|e| e.to_string())?;
    let timeout = Some(Duration::from_secs(10));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: {content_type}\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream
        .write_all(head.as_bytes())
        .and_then(|()| stream.write_all(body))
        .map_err(|e| e.to_string())?;
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .map_err(|e| e.to_string())?;
    let response = String::from_utf8_lossy(&response);
    response
        .split_whitespace()
        .nth(1)
        .and_then(|status| status.parse().ok())
        .ok_or_else(|| "no status line".to_owned())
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
    /// Where telemetry goes (`-c otel.*`).
    otlp: Otlp,
    /// The thread's token totals so far.
    totals: Tokens,
    /// The responses of the current turn, sent as telemetry when it ends.
    responses: Vec<Tokens>,
    /// Unique to this process: names its rollout file and its response ids.
    run_id: String,
    /// `rateLimits` in fake-codex.json: the account's quota instead of the default.
    quota: Option<Value>,
    /// The thread's rollout file, once `thread/start` created it.
    rollout: Option<PathBuf>,
    /// How many `token_usage_record` lines the rollout has.
    records: u32,
    /// The thread's id.
    thread: String,
    /// The turn that can be steered.
    active_turn: Option<String>,
    /// Messages that arrived by `turn/steer` and were not read yet: client id and text.
    steered: Vec<(Option<String>, String)>,
    /// fake-codex.json.
    settings: Value,
}

/// An id unique to this process: its start time in nanoseconds and its pid.
fn run_id() -> String {
    format!("{:x}{:x}", now_nanos(), std::process::id())
}

/// What `model/list` answers unless fake-codex.json has `models`: as Codex 0.180 lists them,
/// where the default is not of the Sol family.
fn default_models() -> Value {
    let model = |id: &str, default: bool, hidden: bool| {
        let effort = |e: &str| json!({ "reasoningEffort": e, "description": e });
        json!({
            "id": id, "model": id, "displayName": id, "description": id,
            "isDefault": default, "hidden": hidden, "defaultReasoningEffort": "low",
            "supportedReasoningEfforts": [effort("low"), effort("medium"), effort("high")],
        })
    };
    json!([
        model("gpt-6.3-astra", true, false),
        model("gpt-6-sol", false, false),
        model("gpt-6.2-sol", false, false),
        model("gpt-6.9-sol", false, true),
    ])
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
    /// overrides name (`env_vars`, `env_http_headers`) plus qarig's own.
    fn log_start(&self, args: &[String]) {
        let mut names: BTreeSet<String> = [
            "QARIG_JOB_ID",
            "QARIG_ATTEMPT",
            "CODEX_HOME",
            "OTEL_RESOURCE_ATTRIBUTES",
        ]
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

    /// The next message from qarig, logged. `None` when stdin closed.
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

    /// stdin closed: send the last metrics and exit, unless the scenario ignores it.
    fn input_closed(&self) -> ExitCode {
        if self.scenario != Scenario::IgnoreStdin {
            self.send_metrics();
        }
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
            "thread/fork" => self.thread_fork(&id, params),
            "turn/steer" => self.turn_steer(&id, params),
            "mcpServerStatus/list" => self.mcp_status(&id, params),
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
            "account/read" if self.settings["loggedOut"] == true => self.respond(
                &id,
                json!({ "account": null, "requiresOpenaiAuth": true }),
            ),
            "account/read" => self.respond(
                &id,
                json!({
                    "account": { "type": "chatgpt", "email": FAKE_CODEX_EMAIL, "planType": "pro" },
                    "requiresOpenaiAuth": true
                }),
            ),
            "account/rateLimits/read" => self.respond(
                &id,
                json!({
                    "rateLimits": self.quota.clone().unwrap_or_else(|| rate_limits(42)),
                    "rateLimitsByLimitId": null
                }),
            ),
            "model/list" => {
                let models = self.settings["models"].clone();
                let data = if models.is_array() { models } else { default_models() };
                self.respond(&id, json!({ "data": data, "nextCursor": null }));
            }
            _ => self.send(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("fake-codex does not implement `{method}`") }
            })),
        }
        None
    }

    fn fail(&self, id: &Value, message: &str) {
        self.send(
            &json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32600, "message": message } }),
        );
    }

    /// `turn/steer`, with the errors Codex 0.180 gives. The message is read by the turn at
    /// its next pause.
    fn turn_steer(&mut self, id: &Value, params: &Value) {
        let Some(active) = self.active_turn.clone() else {
            return self.fail(id, "no active turn to steer");
        };
        let expected = params["expectedTurnId"].as_str().unwrap_or_default();
        if expected != active {
            return self.fail(
                id,
                &format!("expected active turn id `{expected}` but found `{active}`"),
            );
        }
        let text = params["input"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let client = params["clientUserMessageId"].as_str().map(str::to_owned);
        self.steered.push((client, text));
        self.respond(id, json!({ "turnId": active }));
    }

    /// The rollout files of a thread, newest last.
    fn rollouts_of(&self, thread: &str) -> Vec<PathBuf> {
        let sessions = self
            .home
            .join("sessions")
            .join("2026")
            .join("12")
            .join("22");
        let prefix = format!("rollout-2026-12-22T00-00-00-{thread}-");
        let mut found: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(sessions)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
            .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
            .collect();
        found.sort();
        found.into_iter().map(|(_, path)| path).collect()
    }

    /// `thread/fork` as Codex 0.180 does it: a new thread that knows the old one's turns, with
    /// its totals as the starting point, reported before the first turn. The old rollout stays
    /// as it is; the new one holds the new thread's records only.
    fn thread_fork(&mut self, id: &Value, params: &Value) {
        let from = params["threadId"].as_str().unwrap_or_default().to_owned();
        let Some(source) = self.rollouts_of(&from).pop() else {
            return self.fail(id, &format!("no rollout found for thread id {from}"));
        };
        let last = std::fs::read_to_string(&source)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .rfind(|line| line["type"] == "token_usage_record")
            .map(|line| line["payload"]["thread_token_usage"].clone())
            .unwrap_or(Value::Null);
        let count = |key: &str| last[key].as_u64().unwrap_or(0);
        self.totals = Tokens {
            input: count("input_tokens"),
            cached: count("cached_input_tokens"),
            output: count("output_tokens"),
            reasoning: count("reasoning_output_tokens"),
        };
        self.thread = format!("thr_fork_{}", self.run_id);
        self.thread_start(id, params);
        self.append_log(&json!({ "forked": { "from": from, "to": self.thread } }));
        self.report_totals("turn_0");
    }

    fn thread_start(&mut self, id: &Value, params: &Value) {
        let cwd = params["cwd"].as_str().unwrap_or(".").to_owned();
        let sessions = self
            .home
            .join("sessions")
            .join("2026")
            .join("12")
            .join("22");
        let rollout = sessions.join(format!(
            "rollout-2026-12-22T00-00-00-{}-{}.jsonl",
            self.thread, self.run_id
        ));
        let _ = std::fs::create_dir_all(&sessions);
        let meta = json!({
            "timestamp": "2026-12-22T00:00:00.000Z",
            "type": "session_meta",
            "payload": { "id": self.thread, "session_id": self.thread, "cwd": cwd, "cli_version": FAKE_CODEX_VERSION }
        });
        let _ = std::fs::write(&rollout, format!("{meta}\n"));
        self.rollout = Some(rollout.clone());
        let thread = json!({
            "id": self.thread,
            "sessionId": self.thread,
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
        // Codex connects to the thread's MCP servers and lists their tools when it starts.
        for (_, url) in self.job_servers() {
            let _ = McpClient::connect(&url).and_then(|mut client| client.tools());
        }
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
    /// `extra-mcp` scenario, an active `github` server, in `chatgpt-apps` the one of ChatGPT
    /// apps.
    /// With a `threadId`, a job's server at a loopback URL says whether it answers and
    /// which tools it has, as Codex 0.180 does.
    fn mcp_status(&self, id: &Value, params: &Value) {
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
        if self.scenario == Scenario::ChatgptApps {
            servers.insert("codex_apps".to_owned());
        }
        let data: Vec<Value> = servers
            .iter()
            .filter(|name| params["serverName"].as_str().is_none_or(|only| only == *name))
            .map(|name| {
                let mut status = Value::Null;
                let mut tools = json!({});
                let url = self.job_servers().into_iter().find(|(n, _)| n == name);
                if let (true, Some((_, url))) = (params["threadId"].is_string(), url) {
                    match McpClient::connect(&url).and_then(|mut c| c.tools()) {
                        Ok(listed) => {
                            status = json!("connected");
                            for tool in listed {
                                let name = tool["name"].as_str().unwrap_or_default().to_owned();
                                tools[name] = tool;
                            }
                        }
                        Err(_) => status = json!("starting"),
                    }
                }
                json!({ "name": name, "runtimeStatus": status, "authStatus": "unsupported", "tools": tools, "resources": [], "resourceTemplates": [] })
            })
            .collect();
        self.respond(id, json!({ "data": data, "nextCursor": null }));
    }

    /// The job's MCP servers at loopback URLs: name and URL.
    fn job_servers(&self) -> Vec<(String, String)> {
        self.overrides
            .iter()
            .filter_map(|(key, value)| {
                let name = key.strip_prefix("mcp_servers.")?.strip_suffix(".url")?;
                let url = value.trim_matches('"');
                url.starts_with("http://127.0.0.1:")
                    .then(|| (name.to_owned(), url.to_owned()))
            })
            .collect()
    }

    /// Reads the messages `turn/steer` brought: each becomes a `userMessage` item with the
    /// client's id, as in Codex. Returns whether there were any.
    fn read_steered(&mut self, turn: &str) -> bool {
        let steered = std::mem::take(&mut self.steered);
        for (n, (client, text)) in steered.iter().enumerate() {
            self.notify(
                "item/completed",
                json!({ "threadId": self.thread, "turnId": turn, "completedAtMs": 1_798_000_000_000_i64,
                        "item": { "type": "userMessage", "id": format!("um_{turn}_{n}"), "clientId": client,
                                  "content": [{ "type": "text", "text": text }] } }),
            );
        }
        !steered.is_empty()
    }

    /// The `script` scenario's turn.
    fn play(&mut self, turn: &str, verdict_requested: bool) -> Option<ExitCode> {
        let cwd = PathBuf::from(self.cwd());
        let actions = match script::actions(&self.settings, self.turns as usize - 1) {
            Ok(actions) => actions,
            Err(e) => {
                eprintln!("fake-codex: {e}");
                return Some(ExitCode::from(2));
            }
        };
        let thread = self.thread.clone();
        let item = |method: &str, item: Value| {
            let at = if method == "item/started" {
                "startedAtMs"
            } else {
                "completedAtMs"
            };
            json!({ "threadId": thread, "turnId": turn, at: 1_798_000_000_000_i64, "item": item })
        };
        self.active_turn = Some(turn.to_owned());
        for (n, action) in actions.into_iter().enumerate() {
            let deadline = match &action {
                Action::Sleep(time) => Some(std::time::Instant::now() + *time),
                _ => None,
            };
            // Messages are read before every action, and while one waits.
            loop {
                let waiting = match &action {
                    Action::WaitMessage => self.steered.is_empty(),
                    Action::WaitFile(name) => !self.home.join(name).exists(),
                    Action::Sleep(_) => deadline.is_some_and(|d| std::time::Instant::now() < d),
                    _ => false,
                };
                let pause = Duration::from_millis(if waiting { 50 } else { 0 });
                match self.next_within(pause) {
                    Next::Closed => return Some(self.input_closed()),
                    Next::Message(message) if message["method"] == "turn/interrupt" => {
                        self.active_turn = None;
                        self.respond(&message["id"], json!({}));
                        self.complete(turn, "interrupted", None);
                        return None;
                    }
                    Next::Message(message) => {
                        if let Some(code) = self.handle(&message) {
                            return Some(code);
                        }
                    }
                    Next::Idle if !waiting => break,
                    Next::Idle => {}
                }
            }
            self.read_steered(turn);
            match action {
                Action::Tool { tool, args } => {
                    let args = script::with_cwd(&args, &cwd);
                    let call = format!("mcp_{turn}_{n}");
                    let servers = self.job_servers();
                    let started = json!({ "type": "mcpToolCall", "id": call, "server": servers.first().map(|(n, _)| n), "tool": tool, "arguments": args, "status": "inProgress" });
                    self.notify("item/started", item("item/started", started));
                    let (server, result) = script::call_tool(&servers, &tool, &args);
                    self.append_log(&json!({ "tool": tool, "args": args, "result": result }));
                    let failed = result["isError"] == Value::Bool(true);
                    let done = json!({ "type": "mcpToolCall", "id": call, "server": server, "tool": tool, "arguments": args,
                                       "status": if failed { "failed" } else { "completed" },
                                       "result": { "content": result["content"] }, "durationMs": 5 });
                    self.notify("item/completed", item("item/completed", done));
                }
                Action::Say(text) => self.notify(
                    "item/completed",
                    item("item/completed", json!({ "type": "agentMessage", "id": format!("msg_{turn}_{n}"), "text": text, "phase": "commentary" })),
                ),
                Action::Write { path, bytes } => {
                    if let Err(e) = script::write_file(&path, &bytes, &cwd) {
                        self.append_log(&json!({ "write": path, "error": e.to_string() }));
                    }
                }
                // Codex answers `turn/steer` whatever the model does.
                Action::Sleep(_)
                | Action::Deaf(_)
                | Action::WaitMessage
                | Action::WaitFile(_) => {}
                Action::Crash => return Some(ExitCode::from(3)),
                Action::Final { text, verdict } => {
                    let text = if verdict_requested {
                        json!({ "verdict": verdict, "summary": text }).to_string()
                    } else {
                        text
                    };
                    let totals = self.totals;
                    self.usage(turn, totals.input + 1000, totals.cached + 200, totals.output + 50, totals.reasoning + 10);
                    self.notify(
                        "item/completed",
                        item("item/completed", json!({ "type": "agentMessage", "id": format!("msg_{turn}_{n}"), "text": text, "phase": "final_answer" })),
                    );
                    self.active_turn = None;
                    self.complete(turn, "completed", None);
                }
            }
        }
        None
    }

    fn turn_start(&mut self, id: &Value, params: &Value) -> Option<ExitCode> {
        self.turns += 1;
        let turn = format!("turn_{}", self.turns);
        let cwd = self.cwd();
        let thread = self.thread.clone();
        self.respond(
            id,
            json!({ "turn": { "id": turn, "items": [], "status": "inProgress" } }),
        );
        self.notify(
            "turn/started",
            json!({ "threadId": self.thread, "turn": { "id": turn, "items": [], "status": "inProgress" } }),
        );
        let item = |method: &str, item: Value| {
            let at = if method == "item/started" {
                "startedAtMs"
            } else {
                "completedAtMs"
            };
            json!({ "threadId": thread, "turnId": turn, at: 1_798_000_000_000_i64, "item": item })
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
            Scenario::Success
            | Scenario::ExtraMcp
            | Scenario::ChatgptApps
            | Scenario::IgnoreStdin
            | Scenario::RolloutMismatch => {
                self.notify(
                    "item/completed",
                    item("item/completed", json!({ "type": "reasoning", "id": "rs_1", "summary": ["Thinking about the task."], "content": [] })),
                );
                let command = json!({ "type": "commandExecution", "id": "call_1", "command": "echo hello", "commandActions": [], "cwd": cwd, "status": "inProgress" });
                self.notify("item/started", item("item/started", command));
                self.notify(
                    "item/commandExecution/outputDelta",
                    json!({ "threadId": self.thread, "turnId": turn, "itemId": "call_1", "delta": "hello\n" }),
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
                // A background request seen only in telemetry (spike S4).
                self.responses.push(Tokens {
                    input: 2,
                    ..Tokens::default()
                });
                self.usage(&turn, 1000, 200, 50, 10);
                self.notify(
                    "thread/someFutureNotification",
                    json!({ "threadId": self.thread, "extra": [1, 2, 3] }),
                );
                self.send_raw("this line is not JSON");
                self.usage(&turn, 2000, 500, 80, 20);
                // Codex reports the account's quota after a response.
                self.notify(
                    "account/rateLimits/updated",
                    json!({ "rateLimits": rate_limits(43) }),
                );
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
                        json!({ "threadId": self.thread, "turnId": turn, "itemId": "call_2", "startedAtMs": 1, "command": "curl https://example.test", "cwd": cwd, "reason": "needs network" }),
                    ),
                    (
                        "item/fileChange/requestApproval",
                        json!({ "threadId": self.thread, "turnId": turn, "itemId": "fc_2", "startedAtMs": 1 }),
                    ),
                    (
                        "item/fileChange/requestApproval",
                        json!({ "threadId": self.thread, "turnId": turn, "itemId": "fc_3", "startedAtMs": 1, "grantRoot": "/" }),
                    ),
                    (
                        "item/tool/requestUserInput",
                        json!({ "threadId": self.thread, "turnId": turn, "itemId": "q_1", "questions": [{ "id": "device", "header": "Device", "question": "Which device?" }] }),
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
            Scenario::Script => return self.play(&turn, verdict_requested),
            Scenario::ConfigError => {}
        }
        None
    }

    /// The next message from qarig if one arrives within `timeout`, logged.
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

    /// Waits for qarig's answer to a server request, handling other messages.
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

    /// Reports the thread's new totals, and records the response that added the
    /// difference for the turn's telemetry.
    fn usage(&mut self, turn: &str, input: u64, cached: u64, output: u64, reasoning: u64) {
        let totals = Tokens {
            input,
            cached,
            output,
            reasoning,
        };
        let response = Tokens {
            input: input.saturating_sub(self.totals.input),
            cached: cached.saturating_sub(self.totals.cached),
            output: output.saturating_sub(self.totals.output),
            reasoning: reasoning.saturating_sub(self.totals.reasoning),
        };
        self.responses.push(response);
        self.totals = totals;
        self.record_usage(turn, response);
        self.report_totals(turn);
    }

    /// Reports the thread's totals (`thread/tokenUsage/updated`).
    fn report_totals(&self, turn: &str) {
        let total = json!({
            "inputTokens": self.totals.input,
            "cachedInputTokens": self.totals.cached,
            "outputTokens": self.totals.output,
            "reasoningOutputTokens": self.totals.reasoning,
            "totalTokens": self.totals.input + self.totals.output
        });
        self.notify(
            "thread/tokenUsage/updated",
            json!({ "threadId": self.thread, "turnId": turn, "tokenUsage": { "last": total, "total": total, "modelContextWindow": 272000 } }),
        );
    }

    /// Appends a response's `token_usage_record` to the rollout, as Codex 0.180 writes it,
    /// with the thread's totals after it as the running totals. The `rollout-mismatch`
    /// scenario's second record leaves some output tokens out of the response's usage
    /// (not out of the running totals).
    fn record_usage(&mut self, turn: &str, response: Tokens) {
        let Some(rollout) = &self.rollout else {
            return;
        };
        self.records += 1;
        let mut output = response.output;
        if self.scenario == Scenario::RolloutMismatch && self.records == 2 {
            output = output.saturating_sub(ROLLOUT_MISMATCH_OUTPUT);
        }
        let usage = json!({
            "input_tokens": response.input,
            "cached_input_tokens": response.cached,
            "cache_write_input_tokens": 0,
            "output_tokens": output,
            "reasoning_output_tokens": response.reasoning.min(output),
            "total_tokens": response.input + output
        });
        // The thread's running totals after the response: what the protocol reports.
        let thread = json!({
            "input_tokens": self.totals.input,
            "cached_input_tokens": self.totals.cached,
            "cache_write_input_tokens": 0,
            "output_tokens": self.totals.output,
            "reasoning_output_tokens": self.totals.reasoning,
            "total_tokens": self.totals.input + self.totals.output
        });
        let line = json!({
            "timestamp": "2026-12-22T00:00:01.000Z",
            "type": "token_usage_record",
            "payload": {
                "thread_id": self.thread,
                "turn_id": turn,
                "session_id": self.thread,
                "root_turn_id": turn,
                "response_id": format!("resp_{}_{}", self.run_id, self.records),
                "model": "gpt-fake",
                "usage": usage,
                "turn_token_usage": thread,
                "thread_token_usage": thread
            }
        });
        if let Ok(mut file) = std::fs::OpenOptions::new().append(true).open(rollout) {
            let _ = writeln!(file, "{line}");
        }
    }

    /// Codex's attributes on every log record: the session, the version, the model and the
    /// account.
    fn common_attributes(&self, event: &str) -> Vec<KeyValue> {
        vec![
            text_kv("event.name", event),
            text_kv("conversation.id", &self.thread),
            text_kv("app.version", FAKE_CODEX_VERSION),
            text_kv("auth_mode", "Chatgpt"),
            text_kv("user.account_id", FAKE_CODEX_ACCOUNT_ID),
            text_kv("user.email", FAKE_CODEX_EMAIL),
            text_kv("terminal.type", "fake"),
            text_kv("model", "gpt-fake"),
            text_kv("slug", "gpt-fake"),
        ]
    }

    /// Sends the turn's telemetry: its prompt and its responses.
    fn send_turn_logs(&mut self) {
        let responses = std::mem::take(&mut self.responses);
        let Some(exporter) = self.otlp.logs.clone() else {
            return;
        };
        let time = now_nanos();
        let mut prompt = self.common_attributes("codex.user_prompt");
        prompt.push(int_kv("prompt_length", 12));
        let mut records = vec![LogRecord {
            time_unix_nano: time,
            attributes: prompt,
            ..LogRecord::default()
        }];
        for response in responses {
            let mut attributes = self.common_attributes("codex.sse_event");
            attributes.extend([
                text_kv("event.kind", "response.completed"),
                int_kv("input_token_count", response.input),
                int_kv("cached_token_count", response.cached),
                int_kv("output_token_count", response.output),
                int_kv("reasoning_token_count", response.reasoning),
                int_kv("tool_token_count", 0),
            ]);
            records.push(LogRecord {
                time_unix_nano: time,
                attributes,
                ..LogRecord::default()
            });
        }
        let count = records.len();
        let request = ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                resource: Some(Resource {
                    attributes: self.otlp.resource.clone(),
                    ..Resource::default()
                }),
                scope_logs: vec![ScopeLogs {
                    log_records: records,
                    ..ScopeLogs::default()
                }],
                ..ResourceLogs::default()
            }],
        };
        let body = if exporter.json {
            serde_json::to_vec(&request).unwrap_or_default()
        } else {
            request.encode_to_vec()
        };
        self.export("logs", &exporter, body, count);
    }

    /// Sends the last metrics, as Codex does on a graceful exit.
    fn send_metrics(&self) {
        let Some(exporter) = self.otlp.metrics.clone() else {
            return;
        };
        let point = NumberDataPoint {
            time_unix_nano: now_nanos(),
            value: Some(number_data_point::Value::AsInt(i64::from(self.turns))),
            attributes: vec![
                text_kv("model", "gpt-fake"),
                text_kv("user.email", FAKE_CODEX_EMAIL),
            ],
            ..NumberDataPoint::default()
        };
        let request = ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                resource: Some(Resource {
                    attributes: self.otlp.resource.clone(),
                    ..Resource::default()
                }),
                scope_metrics: vec![ScopeMetrics {
                    metrics: vec![Metric {
                        name: "fake_codex.turns".to_owned(),
                        data: Some(metric::Data::Sum(Sum {
                            data_points: vec![point],
                            is_monotonic: true,
                            ..Sum::default()
                        })),
                        ..Metric::default()
                    }],
                    ..ScopeMetrics::default()
                }],
                ..ResourceMetrics::default()
            }],
        };
        let body = if exporter.json {
            serde_json::to_vec(&request).unwrap_or_default()
        } else {
            request.encode_to_vec()
        };
        self.export("metrics", &exporter, body, 1);
    }

    /// POSTs an export request and logs the answer.
    fn export(&self, signal: &str, exporter: &Exporter, body: Vec<u8>, records: usize) {
        let content_type = if exporter.json {
            "application/json"
        } else {
            "application/x-protobuf"
        };
        let status = post(&exporter.url, content_type, &body);
        self.append_log(&json!({
            "otlp": {
                "signal": signal,
                "records": records,
                "status": status.as_ref().ok(),
                "error": status.as_ref().err(),
            }
        }));
    }

    fn complete(&mut self, turn: &str, status: &str, error: Option<Value>) {
        self.send_turn_logs();
        self.notify(
            "turn/completed",
            json!({ "threadId": self.thread, "turn": { "id": turn, "items": [], "status": status, "error": error } }),
        );
    }

    fn cwd(&self) -> String {
        std::env::current_dir()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}
