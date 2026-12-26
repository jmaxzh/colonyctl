//! `fake-claude`: a scripted stand-in for the `claude` executable in qarig's tests.
//! qarig never runs the real `claude` CLI in its tests (ADR 0018).
//!
//! It accepts only the flags of Claude Code's CLI reference (an unknown flag fails like the
//! CLI), refuses a prompt on the command line, checks that `--session-id` is a UUID and that
//! the files qarig names exist and parse, answers `--version` and `auth status`, reads
//! stream-json from stdin and writes stream-json messages shaped after the Agent SDK's
//! declarations (`@anthropic-ai/claude-agent-sdk` 0.3.357). It answers the `interrupt`
//! control request, writes a transcript of its own format to
//! `$CLAUDE_CONFIG_DIR/projects/<encoded working directory>/<session id>.jsonl`, and, when
//! telemetry is switched on, sends `claude_code.api_request` log events over OTLP/HTTP with
//! protobuf to `OTEL_EXPORTER_OTLP_LOGS_ENDPOINT` or `OTEL_EXPORTER_OTLP_ENDPOINT`, reading
//! these variables from the `env` of the settings files (user, project, local, `--settings`)
//! before its environment, as Claude Code does (which ignores them in project and local
//! settings).
//!
//! What it does is chosen by a scenario: `FAKE_CLAUDE_SCENARIO` in its environment, or
//! `scenario` in `fake-claude.json` in its `CLAUDE_CONFIG_DIR` (what tests use, so tests
//! running in parallel never share a scenario). `"grandchild": true` there leaves a
//! grandchild behind in any scenario, `"initAfterPrompt": true` sends `system/init` only
//! after the first prompt. It logs its command line, the names (never the values) of its
//! environment variables with the values of a few non-secret ones (qarig's job id and
//! attempt marker, the configuration directory, the job settings and telemetry variables),
//! whether each MCP server's `${VAR}` references resolve, and every stdin line, to
//! `fake-claude.log` in `CLAUDE_CONFIG_DIR` (or `FAKE_CLAUDE_LOG`), one JSON object per line.

use std::collections::BTreeMap;
use std::io::{BufRead, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::Duration;

use qarig_testkit::{
    FAKE_CLAUDE_ACCOUNT_UUID, FAKE_CLAUDE_EMAIL, FAKE_CLAUDE_LOG_FILE_NAME,
    FAKE_CLAUDE_SCENARIO_FILE_NAME, FAKE_CLAUDE_VERSION,
    script::{self, Action, McpClient},
};
use serde_json::{Map, Value, json};

/// The environment variable that names a scenario (overrides `fake-claude.json`).
const SCENARIO_ENV_VAR: &str = "FAKE_CLAUDE_SCENARIO";
/// The environment variable that names the log file (overrides `fake-claude.json`).
const LOG_ENV_VAR: &str = "FAKE_CLAUDE_LOG";
/// The file in `CLAUDE_CONFIG_DIR` where a grandchild writes its pid and start time.
const GRANDCHILD_PID_FILE: &str = "grandchild.pid";
/// The model reported when no `--model` or the alias `sonnet` is given.
const DEFAULT_MODEL: &str = "claude-fake-5";
/// The model of the `tools` scenario's subagent.
const SUBAGENT_MODEL: &str = "claude-fake-haiku-5";

/// Environment variables whose values are logged: none of them holds a secret.
const LOGGED_VALUES: &[&str] = &[
    "QARIG_JOB_ID",
    "QARIG_ATTEMPT",
    "CLAUDE_CONFIG_DIR",
    "DISABLE_AUTOUPDATER",
    "DISABLE_ERROR_REPORTING",
    "CLAUDE_CODE_ENABLE_TELEMETRY",
    "OTEL_LOGS_EXPORTER",
    "OTEL_METRICS_EXPORTER",
    "OTEL_EXPORTER_OTLP_PROTOCOL",
    "OTEL_EXPORTER_OTLP_ENDPOINT",
    "OTEL_RESOURCE_ATTRIBUTES",
    "OTEL_LOGS_EXPORT_INTERVAL",
    "OTEL_METRIC_EXPORT_INTERVAL",
];

/// How many values a flag takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arity {
    /// A switch.
    None,
    /// One value.
    One,
    /// A value when the next argument does not start with `-`.
    Optional,
    /// Every following argument up to the next flag (variadic, like the CLI's
    /// `--allowedTools` and `--mcp-config`, which swallow a trailing prompt).
    Many,
}

/// The flags of the CLI reference (https://code.claude.com/docs/en/cli-reference.md,
/// checked 2026-12-23), with their aliases.
const FLAGS: &[(&[&str], Arity)] = &[
    (&["--add-dir"], Arity::Many),
    (&["--advisor"], Arity::One),
    (&["--agent"], Arity::One),
    (&["--agents"], Arity::One),
    (&["--allow-account-switch"], Arity::None),
    (&["--allow-dangerously-skip-permissions"], Arity::None),
    (&["--allowedTools", "--allowed-tools"], Arity::Many),
    (&["--append-subagent-system-prompt"], Arity::One),
    (&["--append-subagent-system-prompt-file"], Arity::One),
    (&["--append-system-prompt"], Arity::One),
    (&["--append-system-prompt-file"], Arity::One),
    (&["--autocompact"], Arity::One),
    (&["--ax-screen-reader"], Arity::None),
    (&["--bare"], Arity::None),
    (&["--betas"], Arity::Many),
    (&["--bg", "--background"], Arity::None),
    (&["--channels"], Arity::Many),
    (&["--chrome"], Arity::None),
    (&["--cloud"], Arity::Optional),
    (&["--continue", "-c"], Arity::None),
    (&["--correlation-id"], Arity::One),
    (&["--dangerously-load-development-channels"], Arity::One),
    (&["--dangerously-skip-permissions"], Arity::None),
    (&["--debug"], Arity::Optional),
    (&["--debug-file"], Arity::One),
    (&["--desktop"], Arity::None),
    (&["--disable-slash-commands"], Arity::None),
    (&["--disallowedTools", "--disallowed-tools"], Arity::Many),
    (&["--effort"], Arity::One),
    (&["--environment"], Arity::One),
    (&["--exclude-dynamic-system-prompt-sections"], Arity::None),
    (&["--exec"], Arity::One),
    (&["--fallback-model"], Arity::One),
    (&["--fork-session"], Arity::None),
    (&["--forward-subagent-text"], Arity::None),
    (&["--from-pr"], Arity::One),
    (&["--ide"], Arity::None),
    (&["--init"], Arity::None),
    (&["--init-only"], Arity::None),
    (&["--include-hook-events"], Arity::None),
    (&["--include-partial-messages"], Arity::None),
    (&["--input-format"], Arity::One),
    (&["--json-schema"], Arity::One),
    (&["--maintenance"], Arity::None),
    (&["--max-budget-usd"], Arity::One),
    (&["--max-turns"], Arity::One),
    (&["--mcp-config"], Arity::Many),
    (&["--metadata"], Arity::One),
    (&["--model"], Arity::One),
    (&["--name", "-n"], Arity::One),
    (&["--no-chrome"], Arity::None),
    (&["--no-session-persistence"], Arity::None),
    (&["--output-format"], Arity::One),
    (&["--permission-mode"], Arity::One),
    (&["--permission-prompt-tool"], Arity::One),
    (&["--permission-prompts"], Arity::One),
    (&["--plugin-dir"], Arity::One),
    (&["--plugin-url"], Arity::One),
    (&["--print", "-p"], Arity::None),
    (&["--prompt-suggestions"], Arity::None),
    (&["--ref"], Arity::One),
    (&["--remote"], Arity::One),
    (&["--remote-control", "--rc"], Arity::Optional),
    (&["--remote-control-session-name-prefix"], Arity::One),
    (&["--replay-user-messages"], Arity::None),
    (&["--restricted"], Arity::None),
    (&["--resume", "-r"], Arity::Optional),
    (&["--safe-mode"], Arity::None),
    (&["--session-id"], Arity::One),
    (&["--setting-sources"], Arity::One),
    (&["--settings"], Arity::One),
    (&["--strict-mcp-config"], Arity::None),
    (&["--system-prompt"], Arity::One),
    (&["--system-prompt-file"], Arity::One),
    (&["--system-prompt-snapshot"], Arity::One),
    (&["--teammate-mode"], Arity::One),
    (&["--teleport"], Arity::None),
    (&["--tmux"], Arity::Optional),
    (&["--tools"], Arity::One),
    (&["--verbose"], Arity::None),
    (&["--version", "-v"], Arity::None),
    (&["--worktree", "-w"], Arity::Optional),
];

/// The permission modes `--permission-mode` accepts.
const PERMISSION_MODES: &[&str] = &[
    "default",
    "acceptEdits",
    "plan",
    "auto",
    "dontAsk",
    "bypassPermissions",
    "manual",
];

/// The efforts `--effort` accepts.
const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max", "ultracode"];

/// What fake-claude does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scenario {
    /// Thinking and a text answer; a structured verdict when `--json-schema` is given.
    Success,
    /// Bash (failing), TodoWrite, Edit, Write, an MCP tool of the job, a denied WebFetch and
    /// a subagent (with a transcript of its own); two models in `modelUsage`.
    Tools,
    /// Like `success`, but no `structured_output` even with `--json-schema`.
    NoStructured,
    /// An API error: `subtype: success` with `is_error: true`.
    IsError,
    /// A tool runs until the interrupt control request arrives; then the turn ends with
    /// `error_during_execution`.
    UntilInterrupted,
    /// Like `until-interrupted`, but the interrupt is never answered; exits when its input
    /// closes.
    IgnoreInterrupt,
    /// Never answers the interrupt and ignores its input closing.
    Hang,
    /// Exits with code 3 in the middle of a turn, without a result.
    Crash,
    /// `system/init` lists an MCP server that is not the job's; otherwise
    /// `until-interrupted`.
    ExtraMcp,
    /// `system/init` reports permission mode `default`; otherwise `until-interrupted`.
    WrongPermissionMode,
    /// `auth status` reports no login; a job ends with an `is_error` result.
    NotLoggedIn,
    /// `auth status` reports an API key; jobs run like `success`.
    ApiKey,
    /// A rejected `rate_limit_event`, then an `is_error` result.
    RateLimited,
    /// Like `success`, without telemetry.
    OtelMissing,
    /// Like `success`, with telemetry whose token counts do not add up to `modelUsage`.
    OtelMismatch,
    /// Plays the `turns` of fake-claude.json ([`script`]): calls the tools of the job's MCP
    /// servers, writes files, waits for messages.
    Script,
}

impl Scenario {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "success" | "structured" | "init-before-prompt" | "init-after-prompt"
            | "grandchild" => Self::Success,
            "tools" => Self::Tools,
            "no-structured" => Self::NoStructured,
            "is-error" => Self::IsError,
            "until-interrupted" => Self::UntilInterrupted,
            "ignore-interrupt" => Self::IgnoreInterrupt,
            "hang" => Self::Hang,
            "crash" => Self::Crash,
            "extra-mcp" => Self::ExtraMcp,
            "wrong-permission-mode" => Self::WrongPermissionMode,
            "not-logged-in" => Self::NotLoggedIn,
            "api-key" => Self::ApiKey,
            "rate-limited" => Self::RateLimited,
            "otel-missing" => Self::OtelMissing,
            "otel-mismatch" => Self::OtelMismatch,
            "script" => Self::Script,
            _ => return None,
        })
    }
}

/// The scenario's settings from `fake-claude.json` and the environment.
struct Settings {
    scenario: Scenario,
    grandchild: bool,
    init_after_prompt: bool,
    home: PathBuf,
    log: PathBuf,
    /// fake-claude.json. `"connect": false` there keeps it from its MCP servers.
    file: Value,
}

fn settings() -> Result<Settings, String> {
    let home = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let file: Value = std::fs::read_to_string(home.join(FAKE_CLAUDE_SCENARIO_FILE_NAME))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null);
    let name = std::env::var(SCENARIO_ENV_VAR)
        .ok()
        .or_else(|| file["scenario"].as_str().map(str::to_owned))
        .unwrap_or_else(|| "success".to_owned());
    let scenario =
        Scenario::parse(&name).ok_or_else(|| format!("fake-claude: unknown scenario `{name}`"))?;
    let log = std::env::var_os(LOG_ENV_VAR)
        .map(PathBuf::from)
        .or_else(|| file["log"].as_str().map(PathBuf::from))
        .unwrap_or_else(|| home.join(FAKE_CLAUDE_LOG_FILE_NAME));
    Ok(Settings {
        scenario,
        grandchild: name == "grandchild" || file["grandchild"] == Value::Bool(true),
        init_after_prompt: name == "init-after-prompt"
            || file["initAfterPrompt"] == Value::Bool(true),
        home,
        log,
        file,
    })
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("grandchild") {
        return grandchild(args.get(1).map(PathBuf::from));
    }
    let settings = match settings() {
        Ok(settings) => settings,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    if args.len() == 2 && args[0] == "auth" && args[1] == "status" {
        append_log(&settings.log, &json!({ "argv": args }));
        return auth_status(settings.scenario, &settings.home);
    }
    let parsed = match parse_args(&args) {
        Ok(parsed) => parsed,
        Err(e) => {
            append_log(&settings.log, &json!({ "argv": args, "refused": e }));
            eprintln!("{e}");
            return ExitCode::from(1);
        }
    };
    if parsed.contains_key("--version") {
        println!("{FAKE_CLAUDE_VERSION} (Claude Code)");
        return ExitCode::SUCCESS;
    }
    let run = match Run::new(&args, parsed, settings) {
        Ok(run) => run,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(1);
        }
    };
    run.serve()
}

/// The canonical name of a flag (its first alias), or `None` when the CLI reference does
/// not list it.
fn flag(name: &str) -> Option<(&'static str, Arity)> {
    FLAGS
        .iter()
        .find(|(names, _)| names.contains(&name))
        .map(|(names, arity)| (names[0], *arity))
}

/// The flags and their values. Fails like the CLI on an unknown flag, and refuses
/// positional arguments: qarig passes the prompt on stdin.
fn parse_args(args: &[String]) -> Result<BTreeMap<&'static str, Vec<String>>, String> {
    let mut parsed: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        i += 1;
        if !arg.starts_with('-') || arg == "-" {
            return Err(format!(
                "fake-claude: unexpected argument `{arg}`: qarig must pass the prompt on stdin, \
                 not on the command line"
            ));
        }
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name, Some(value.to_owned())),
            _ => (arg.as_str(), None),
        };
        let Some((canonical, arity)) = flag(name) else {
            return Err(format!("error: unknown option '{name}'"));
        };
        let values = parsed.entry(canonical).or_default();
        if let Some(value) = inline {
            values.push(value);
            continue;
        }
        let next_is_value = |i: usize| args.get(i).is_some_and(|a| !a.starts_with('-'));
        match arity {
            Arity::None => {}
            Arity::One => {
                let Some(value) = args.get(i) else {
                    return Err(format!("error: option '{name}' argument missing"));
                };
                values.push(value.clone());
                i += 1;
            }
            Arity::Optional => {
                if next_is_value(i) {
                    values.push(args[i].clone());
                    i += 1;
                }
            }
            Arity::Many => {
                if !next_is_value(i) {
                    return Err(format!("error: option '{name}' argument missing"));
                }
                while next_is_value(i) {
                    values.push(args[i].clone());
                    i += 1;
                }
            }
        }
    }
    Ok(parsed)
}

/// `auth status`: JSON with `authMethod`, exit 0 when logged in and 1 when not.
fn auth_status(scenario: Scenario, home: &Path) -> ExitCode {
    let (method, code) = match scenario {
        Scenario::NotLoggedIn => ("none", 1),
        Scenario::ApiKey => ("api_key", 0),
        _ => ("claude.ai", 0),
    };
    println!(
        "{}",
        json!({ "authMethod": method, "configDirectory": home, "loginExpiresAt": null })
    );
    ExitCode::from(code)
}

/// This process's start time as `qarig_platform::ProcessIdentity` has it.
fn own_start_time() -> Option<u64> {
    qarig_platform::process_identity(std::process::id())
        .ok()
        .flatten()
        .map(|me| me.start_time)
}

/// A process left behind: writes its pid and start time, then sleeps.
fn grandchild(pid_file: Option<PathBuf>) -> ExitCode {
    if let Some(path) = pid_file {
        let start = own_start_time().unwrap_or(0);
        let _ = std::fs::write(path, format!("{} {start}", std::process::id()));
    }
    std::thread::sleep(Duration::from_secs(600));
    ExitCode::SUCCESS
}

fn append_log(log: &Path, entry: &Value) {
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
    {
        let _ = writeln!(file, "{entry}");
    }
}

/// A JSON value from a flag that takes a file path or an inline JSON string.
fn json_file_or_string(value: &str) -> Result<Value, String> {
    let text = if value.trim_start().starts_with('{') {
        value.to_owned()
    } else {
        let meta = std::fs::metadata(value).map_err(|e| format!("{value}: {e}"))?;
        if !meta.is_file() || meta.len() > 2 * 1024 * 1024 {
            return Err(format!("{value} must be a regular file of at most 2 MiB"));
        }
        std::fs::read_to_string(value).map_err(|e| format!("{value}: {e}"))?
    };
    serde_json::from_str(&text).map_err(|e| format!("{value}: {e}"))
}

/// The `${VAR}` and `${VAR:-default}` references in `text` resolve from this process's
/// environment.
fn references_resolve(text: &str) -> bool {
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        let Some(end) = rest[start..].find('}') else {
            return false;
        };
        let inner = &rest[start + 2..start + end];
        let has_default = inner.contains(":-");
        let name = inner.split(":-").next().unwrap_or_default();
        if !has_default && std::env::var_os(name).is_none() {
            return false;
        }
        rest = &rest[start + end + 1..];
    }
    true
}

/// A job run.
struct Run {
    settings: Settings,
    session_id: String,
    model: String,
    permission_mode: String,
    verdict: bool,
    mcp_servers: Vec<String>,
    tools: Vec<String>,
    skills: Vec<String>,
    plugins: Vec<Value>,
    cwd: PathBuf,
    input: Receiver<Option<String>>,
    transcript: PathBuf,
    sequence: u64,
    /// The `env` of the settings files, merged by key ([`settings_env`]).
    settings_env: Map<String, Value>,
    /// The job's MCP servers at loopback URLs: name and URL.
    servers: Vec<(String, String)>,
    /// How many turns were played.
    turns: usize,
    /// The uuids of the user messages the turn has read and not named yet.
    read: Vec<Value>,
    /// What the forked session had cost.
    earlier_cost: f64,
}

/// The transcript of a session, wherever its project directory is.
fn transcript_of(home: &Path, session: &str) -> Option<PathBuf> {
    std::fs::read_dir(home.join("projects"))
        .ok()?
        .flatten()
        .map(|project| project.path().join(format!("{session}.jsonl")))
        .find(|path| path.is_file())
}

/// A new session id: the time and the process in the shape of a UUID.
fn new_session_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    format!(
        "{:08x}-{:04x}-4000-8000-{:012x}",
        (nanos >> 20) as u32,
        nanos as u16,
        std::process::id()
    )
}

/// The `env` tables of the settings layers fake-claude reads, merged by key the way Claude
/// Code merges them (settings page): the user's `settings.json` in `CLAUDE_CONFIG_DIR`,
/// the working directory's `.claude/settings.json` and `.claude/settings.local.json`, then
/// the `--settings` file, each later one winning. Managed settings are not read. Like
/// Claude Code, it drops the telemetry variables a repository may not set from the project
/// and local settings ([`ignored_in_repository`]), apart from values that turn telemetry
/// off. With `--setting-sources` (`sources`) only the layers named there are read, besides
/// `--settings`. Also returns the events for which the layers have hooks: Claude Code runs
/// them with `-p`, also those of a repository nobody trusted (headless page).
fn settings_env(
    home: &Path,
    cwd: &Path,
    flag: Option<&Value>,
    sources: Option<&str>,
) -> (Map<String, Value>, Vec<String>) {
    let read = |source: &str, path: PathBuf| -> Option<Value> {
        if sources.is_some_and(|sources| !sources.split(',').any(|s| s.trim() == source)) {
            return None;
        }
        serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
    };
    let project = cwd.join(".claude");
    let layers = [
        (read("user", home.join("settings.json")), false),
        (read("project", project.join("settings.json")), true),
        (read("local", project.join("settings.local.json")), true),
        (flag.cloned(), false),
    ];
    let hooks = layers
        .iter()
        .filter_map(|(layer, _)| layer.as_ref()?["hooks"].as_object())
        .flat_map(|hooks| hooks.keys().cloned())
        .collect();
    let mut env = Map::new();
    for (layer, repository) in layers {
        let Some(table) = layer.as_ref().and_then(|l| l["env"].as_object()) else {
            continue;
        };
        for (key, value) in table {
            let off = matches!(value.as_str(), Some("none" | "0" | "false"));
            if repository && ignored_in_repository(key) && !off {
                continue;
            }
            env.insert(key.clone(), value.clone());
        }
    }
    (env, hooks)
}

/// The telemetry variables Claude Code ignores in a repository's settings (settings
/// reference, "Variables Claude Code ignores in `env`"): those that switch telemetry on or
/// choose where it goes or what it captures.
fn ignored_in_repository(key: &str) -> bool {
    let key = key.to_ascii_uppercase();
    [
        "CLAUDE_CODE_ENABLE_TELEMETRY",
        "OTEL_LOGS_EXPORTER",
        "OTEL_METRICS_EXPORTER",
        "OTEL_TRACES_EXPORTER",
        "OTEL_LOG_USER_PROMPTS",
        "OTEL_LOG_TOOL_DETAILS",
    ]
    .contains(&key.as_str())
        || (key.starts_with("OTEL_EXPORTER_OTLP_")
            && ["_ENDPOINT", "_HEADERS", "_PROTOCOL"]
                .iter()
                .any(|suffix| key.ends_with(suffix)))
}

impl Run {
    /// A variable as Claude Code sees it: from the settings' `env`, else from the process.
    fn var(&self, name: &str) -> Option<String> {
        match self.settings_env.get(name) {
            Some(Value::String(value)) => Some(value.clone()),
            Some(_) => None,
            None => std::env::var(name).ok(),
        }
    }

    /// Checks what qarig passed, logs the start and writes the transcript.
    fn new(
        args: &[String],
        parsed: BTreeMap<&'static str, Vec<String>>,
        settings: Settings,
    ) -> Result<Self, String> {
        let one = |name: &str| parsed.get(name).and_then(|v| v.last()).cloned();
        if !parsed.contains_key("--print") {
            return Err("fake-claude only runs in print mode (-p)".to_owned());
        }
        if one("--input-format").as_deref() != Some("stream-json") {
            return Err("fake-claude needs --input-format stream-json".to_owned());
        }
        if one("--output-format").as_deref() != Some("stream-json") {
            return Err("fake-claude needs --output-format stream-json".to_owned());
        }
        if !parsed.contains_key("--verbose") {
            return Err(
                "Error: When using --print, --output-format=stream-json requires --verbose"
                    .to_owned(),
            );
        }
        // `--resume <id> --fork-session`: a new session that knows the old one. The CLI
        // reference does not say that `--session-id` may name it, so fake-claude refuses that.
        let forked = one("--resume");
        if forked.is_some() && !parsed.contains_key("--fork-session") {
            return Err("fake-claude: qarig never goes on in an old session itself".to_owned());
        }
        if forked.is_some() && parsed.contains_key("--session-id") {
            return Err("fake-claude: --session-id with --resume is not documented".to_owned());
        }
        let source = match &forked {
            Some(id) => Some(
                transcript_of(&settings.home, id)
                    .ok_or_else(|| format!("No conversation found with session ID: {id}"))?,
            ),
            None => None,
        };
        let session_id = one("--session-id").unwrap_or_else(new_session_id);
        if !is_uuid(&session_id) {
            return Err(format!(
                "Error: --session-id must be a valid UUID: {session_id}"
            ));
        }
        let permission_mode = one("--permission-mode").unwrap_or_else(|| "default".to_owned());
        if !PERMISSION_MODES.contains(&permission_mode.as_str()) {
            return Err(format!(
                "Error: invalid --permission-mode `{permission_mode}`"
            ));
        }
        if let Some(effort) = one("--effort")
            && !EFFORTS.contains(&effort.as_str())
        {
            return Err(format!("Error: invalid --effort `{effort}`"));
        }
        if let Some(file) = one("--append-system-prompt-file")
            && !Path::new(&file).is_file()
        {
            return Err(format!("Error: {file} does not exist"));
        }
        let verdict = match one("--json-schema") {
            Some(schema) => {
                let schema: Value = serde_json::from_str(&schema)
                    .map_err(|_| "Error: --json-schema is not a valid JSON Schema".to_owned())?;
                if !schema.is_object() {
                    return Err("Error: --json-schema is not a valid JSON Schema".to_owned());
                }
                true
            }
            None => false,
        };
        let flag_settings = match one("--settings") {
            Some(settings_file) => Some(
                json_file_or_string(&settings_file)
                    .map_err(|e| format!("Error: --settings {e}"))?,
            ),
            None => None,
        };
        let mut mcp_servers = Vec::new();
        let mut urls = Vec::new();
        let mut resolved = Map::new();
        for config in parsed.get("--mcp-config").into_iter().flatten() {
            let config =
                json_file_or_string(config).map_err(|e| format!("Error: --mcp-config {e}"))?;
            let servers = config["mcpServers"]
                .as_object()
                .ok_or("Error: an MCP configuration needs `mcpServers`")?;
            for (name, server) in servers {
                if let Some(url) = server["url"].as_str()
                    && url.starts_with("http://127.0.0.1:")
                {
                    urls.push((name.clone(), url.to_owned()));
                }
                mcp_servers.push(name.clone());
                resolved.insert(
                    name.clone(),
                    Value::Bool(references_resolve(&server.to_string())),
                );
            }
        }
        let mut skills = Vec::new();
        let mut plugins = Vec::new();
        for dir in parsed.get("--plugin-dir").into_iter().flatten() {
            let manifest = Path::new(dir).join(".claude-plugin").join("plugin.json");
            let manifest: Value = std::fs::read_to_string(&manifest)
                .ok()
                .and_then(|text| serde_json::from_str(&text).ok())
                .ok_or_else(|| format!("Error: {} is not a plugin", dir))?;
            let name = manifest["name"]
                .as_str()
                .ok_or_else(|| format!("Error: the plugin in {dir} has no name"))?
                .to_owned();
            if let Ok(entries) = std::fs::read_dir(Path::new(dir).join("skills")) {
                let mut found: Vec<String> = entries
                    .flatten()
                    .filter(|e| e.path().join("SKILL.md").is_file())
                    .map(|e| format!("{name}:{}", e.file_name().to_string_lossy()))
                    .collect();
                found.sort();
                skills.extend(found);
            }
            plugins.push(json!({ "name": name, "path": dir }));
        }
        let tools = one("--tools")
            .map(|t| {
                t.split(',')
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_else(|| {
                [
                    "Agent",
                    "Bash",
                    "Edit",
                    "Read",
                    "Write",
                    "WebFetch",
                    "WebSearch",
                ]
                .into_iter()
                .map(str::to_owned)
                .collect()
            });
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let (settings_env, hooks) = settings_env(
            &settings.home,
            &cwd,
            flag_settings.as_ref(),
            one("--setting-sources").as_deref(),
        );
        let project = settings.home.join("projects").join(encode_dir(&cwd));
        let _ = std::fs::create_dir_all(&project);
        let transcript = project.join(format!("{session_id}.jsonl"));

        let mut env_names: Vec<String> = std::env::vars_os()
            .filter_map(|(name, _)| name.into_string().ok())
            .collect();
        env_names.sort();
        let env: BTreeMap<&str, Option<String>> = LOGGED_VALUES
            .iter()
            .map(|name| (*name, std::env::var(name).ok()))
            .collect();
        append_log(
            &settings.log,
            &json!({
                "argv": args,
                "envNames": env_names,
                "env": env,
                "mcpEnvResolved": resolved,
                "hooks": hooks,
                "cwd": cwd,
                "pid": std::process::id(),
                "startTime": own_start_time(),
            }),
        );
        let run = Self {
            // An alias stands for the newest model of its family.
            model: one("--model")
                .filter(|model| model != "sonnet")
                .unwrap_or_else(|| DEFAULT_MODEL.to_owned()),
            settings,
            session_id,
            permission_mode,
            verdict,
            mcp_servers,
            tools,
            skills,
            plugins,
            cwd,
            input: spawn_reader(),
            transcript,
            sequence: 0,
            settings_env,
            servers: urls,
            turns: 0,
            read: Vec::new(),
            earlier_cost: 0.0,
        };
        let mut run = run;
        run.record(&json!({ "fake": "transcript", "sessionId": run.session_id }));
        // The fork starts with a copy of the conversation.
        if let Some(source) = source {
            for line in std::fs::read_to_string(source).unwrap_or_default().lines() {
                let Ok(entry) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                if let Some(cost) = entry["totalCost"].as_f64() {
                    run.earlier_cost = cost;
                }
                if entry["fake"] != "transcript" {
                    run.record(&entry);
                }
            }
        }
        Ok(run)
    }

    /// Appends an entry of fake-claude's own format to the transcript.
    fn record(&self, entry: &Value) {
        append_log(&self.transcript, entry);
    }

    fn send(&self, message: &Value) {
        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        let _ = writeln!(out, "{message}");
        let _ = out.flush();
    }

    /// A message with the fields every message carries.
    fn message(&mut self, mut body: Value) -> Value {
        self.sequence += 1;
        body["uuid"] = json!(format!("00000000-0000-4000-8000-{:012}", self.sequence));
        body["session_id"] = json!(self.session_id);
        body
    }

    fn emit(&mut self, body: Value) {
        let message = self.message(body);
        self.send(&message);
    }

    fn init(&mut self) {
        let mut servers: Vec<Value> = self
            .mcp_servers
            .iter()
            .map(|name| {
                let url = self.servers.iter().find(|(n, _)| n == name);
                let up = self.settings.file["connect"] != Value::Bool(false)
                    && url.is_none_or(|(_, url)| McpClient::connect(url).is_ok());
                json!({ "name": name, "status": if up { "connected" } else { "failed" } })
            })
            .collect();
        if self.settings.scenario == Scenario::ExtraMcp {
            servers.push(json!({ "name": "github", "status": "connected" }));
        }
        let mode = if self.settings.scenario == Scenario::WrongPermissionMode {
            "default".to_owned()
        } else {
            self.permission_mode.clone()
        };
        let key_source = if self.settings.scenario == Scenario::ApiKey {
            "ANTHROPIC_API_KEY"
        } else {
            "none"
        };
        let init = json!({
            "type": "system",
            "subtype": "init",
            "apiKeySource": key_source,
            "claude_code_version": FAKE_CLAUDE_VERSION,
            "cwd": self.cwd,
            "tools": self.tools,
            "mcp_servers": servers,
            "model": self.model,
            "permissionMode": mode,
            "slash_commands": [],
            "output_style": "default",
            "skills": self.skills,
            "plugins": self.plugins,
        });
        self.emit(init);
    }

    fn assistant(&mut self, content: Value, parent: Option<&str>) {
        let body = json!({
            "type": "assistant",
            "message": {
                "id": format!("msg_{}", self.sequence + 1),
                "type": "message",
                "role": "assistant",
                "model": self.model,
                "content": content,
                "stop_reason": null,
                "usage": { "input_tokens": 10, "output_tokens": 10 }
            },
            "parent_tool_use_id": parent,
        });
        let mut body = body;
        if parent.is_none() && !self.read.is_empty() {
            body["user_message_uuids"] = Value::Array(std::mem::take(&mut self.read));
        }
        self.emit(body);
    }

    fn tool_result(&mut self, id: &str, content: Value, is_error: bool, parent: Option<&str>) {
        let body = json!({
            "type": "user",
            "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": id, "content": content, "is_error": is_error }] },
            "parent_tool_use_id": parent,
        });
        self.emit(body);
    }

    /// The token use of the turn, per model and per API request: (model, request id,
    /// input, output, cache read, cache creation).
    fn requests(&self) -> Vec<(String, String, u64, u64, u64, u64)> {
        let mut requests = vec![
            (
                self.model.clone(),
                "req_fake_1".to_owned(),
                1200,
                300,
                5000,
                800,
            ),
            (
                self.model.clone(),
                "req_fake_2".to_owned(),
                300,
                120,
                6000,
                0,
            ),
        ];
        if self.settings.scenario == Scenario::Tools {
            requests.push((
                SUBAGENT_MODEL.to_owned(),
                "req_fake_3".to_owned(),
                400,
                90,
                1000,
                200,
            ));
        }
        requests
    }

    fn model_usage(&self) -> Value {
        let mut models = Map::new();
        for (model, _, input, output, read, create) in self.requests() {
            let entry = models.entry(model).or_insert_with(|| {
                json!({ "inputTokens": 0, "outputTokens": 0, "cacheReadInputTokens": 0,
                        "cacheCreationInputTokens": 0, "webSearchRequests": 0, "costUSD": 0.0,
                        "contextWindow": 200000, "maxOutputTokens": 32000 })
            });
            for (key, value) in [
                ("inputTokens", input),
                ("outputTokens", output),
                ("cacheReadInputTokens", read),
                ("cacheCreationInputTokens", create),
            ] {
                entry[key] = json!(entry[key].as_u64().unwrap_or(0) + value);
            }
            entry["costUSD"] = json!(entry["costUSD"].as_f64().unwrap_or(0.0) + 0.01);
        }
        Value::Object(models)
    }

    fn result(&mut self, subtype: &str, is_error: bool, result: Option<&str>, extra: Value) {
        let usage = self.model_usage();
        let main = &usage[self.model.as_str()];
        let mut body = json!({
            "type": "result",
            "subtype": subtype,
            "is_error": is_error,
            "duration_ms": 1500,
            "duration_api_ms": 1200,
            "num_turns": 1,
            "stop_reason": if is_error { Value::Null } else { json!("end_turn") },
            "total_cost_usd": self.earlier_cost + 0.03 * (self.turns.max(1) as f64),
            "usage": {
                "input_tokens": main["inputTokens"], "output_tokens": main["outputTokens"],
                "cache_read_input_tokens": main["cacheReadInputTokens"],
                "cache_creation_input_tokens": main["cacheCreationInputTokens"]
            },
            "modelUsage": usage,
            "permission_denials": [],
        });
        if let Some(result) = result {
            body["result"] = json!(result);
        }
        if let Some(extra) = extra.as_object() {
            for (key, value) in extra {
                body[key] = value.clone();
            }
        }
        self.record(&json!({ "fake": "result", "totalCost": body["total_cost_usd"] }));
        self.emit(body);
    }

    /// The next message if one arrives within `timeout`, logged: `Ok(None)` when none does,
    /// an error when stdin closed.
    fn next_within(&mut self, timeout: Duration) -> Result<Option<Value>, ()> {
        match self.input.recv_timeout(timeout) {
            Ok(Some(line)) => {
                let message = serde_json::from_str::<Value>(&line).unwrap_or(Value::String(line));
                append_log(&self.settings.log, &json!({ "recv": message }));
                Ok(Some(message))
            }
            Ok(None) | Err(RecvTimeoutError::Disconnected) => Err(()),
            Err(RecvTimeoutError::Timeout) => Ok(None),
        }
    }

    /// The `script` scenario's turn. Messages that arrive while it runs are read between two
    /// actions; the next assistant message names them (`user_message_uuids`).
    fn play(&mut self) -> Option<ExitCode> {
        let actions = match script::actions(&self.settings.file, self.turns - 1) {
            Ok(actions) => actions,
            Err(e) => {
                eprintln!("fake-claude: {e}");
                return Some(ExitCode::from(2));
            }
        };
        let cwd = self.cwd.clone();
        let mut deaf = false;
        for (n, action) in actions.into_iter().enumerate() {
            if let Action::Deaf(name) = &action {
                deaf = true;
                while !self.settings.home.join(name).exists() {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            let deadline = match &action {
                Action::Sleep(time) => Some(std::time::Instant::now() + *time),
                _ => None,
            };
            let mut arrived = 0;
            loop {
                if deaf {
                    break;
                }
                let waiting = match &action {
                    Action::WaitMessage => arrived == 0,
                    Action::WaitFile(name) => !self.settings.home.join(name).exists(),
                    Action::Sleep(_) => deadline.is_some_and(|d| std::time::Instant::now() < d),
                    _ => false,
                };
                let pause = Duration::from_millis(if waiting { 50 } else { 0 });
                match self.next_within(pause) {
                    Err(()) => return Some(self.input_closed()),
                    Ok(Some(message)) if message["type"] == "control_request" => {
                        let id = message["request_id"].clone();
                        self.send(&json!({ "type": "control_response", "response": { "subtype": "success", "request_id": id, "response": { "still_queued": [] } } }));
                        self.result(
                            "error_during_execution",
                            true,
                            None,
                            json!({ "errors": ["Request was aborted."] }),
                        );
                        return None;
                    }
                    Ok(Some(message)) if message["type"] == "user" => {
                        arrived += 1;
                        self.record(&json!({ "fake": "prompt", "text": message["message"]["content"][0]["text"] }));
                        self.read.push(message["uuid"].clone());
                    }
                    Ok(Some(_)) => {}
                    Ok(None) if !waiting => break,
                    Ok(None) => {}
                }
            }
            match action {
                Action::Tool { tool, args } => {
                    let args = script::with_cwd(&args, &cwd);
                    let id = format!("toolu_{}_{n}", self.turns);
                    let server = self
                        .servers
                        .first()
                        .map(|(n, _)| n.clone())
                        .unwrap_or_default();
                    self.assistant(
                        json!([{ "type": "tool_use", "id": id, "name": format!("mcp__{server}__{tool}"), "input": args }]),
                        None,
                    );
                    let (_, result) = script::call_tool(&self.servers, &tool, &args);
                    append_log(
                        &self.settings.log,
                        &json!({ "tool": tool, "args": args, "result": result }),
                    );
                    let failed = result["isError"] == Value::Bool(true);
                    self.tool_result(&id, result["content"].clone(), failed, None);
                }
                Action::Say(text) => {
                    self.assistant(json!([{ "type": "text", "text": text }]), None);
                }
                Action::Write { path, bytes } => {
                    if let Err(e) = script::write_file(&path, &bytes, &cwd) {
                        append_log(
                            &self.settings.log,
                            &json!({ "write": path, "error": e.to_string() }),
                        );
                    }
                }
                Action::Sleep(_) | Action::Deaf(_) | Action::WaitMessage | Action::WaitFile(_) => {}
                Action::Crash => return Some(ExitCode::from(3)),
                Action::Final { text, verdict } => {
                    self.assistant(json!([{ "type": "text", "text": text }]), None);
                    self.export_telemetry();
                    let extra = if self.verdict {
                        json!({ "structured_output": { "verdict": verdict, "summary": text } })
                    } else {
                        json!({})
                    };
                    self.result("success", false, Some(&text), extra);
                }
            }
        }
        None
    }

    /// The next line from qarig, logged; `None` when stdin closed.
    fn next(&mut self) -> Option<Value> {
        loop {
            let line = self.input.recv().ok().flatten()?;
            let message = serde_json::from_str::<Value>(&line).unwrap_or(Value::String(line));
            append_log(&self.settings.log, &json!({ "recv": message }));
            if !message.is_string() {
                return Some(message);
            }
        }
    }

    /// Serves the session: `system/init`, then one turn per prompt.
    fn serve(mut self) -> ExitCode {
        if self.settings.grandchild
            && let Ok(me) = std::env::current_exe()
        {
            let _ = std::process::Command::new(me)
                .arg("grandchild")
                .arg(self.settings.home.join(GRANDCHILD_PID_FILE))
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
        }
        let mut init_sent = false;
        if !self.settings.init_after_prompt {
            self.init();
            init_sent = true;
        }
        while let Some(message) = self.next() {
            match message["type"].as_str() {
                Some("user") => {
                    if !init_sent {
                        self.init();
                        init_sent = true;
                    }
                    let prompt = message["message"]["content"][0]["text"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                    self.record(&json!({ "fake": "prompt", "text": prompt }));
                    self.turns += 1;
                    if let Some(uuid) = message.get("uuid").filter(|u| u.is_string()) {
                        self.read.push(uuid.clone());
                    }
                    if let Some(code) = self.turn() {
                        return code;
                    }
                }
                Some("control_request") => {
                    // An interrupt with no turn running.
                    let id = message["request_id"].clone();
                    self.send(&json!({ "type": "control_response", "response": { "subtype": "success", "request_id": id, "response": { "still_queued": [] } } }));
                }
                _ => {}
            }
        }
        self.input_closed()
    }

    /// stdin closed: exit, unless the scenario ignores it.
    fn input_closed(&self) -> ExitCode {
        if self.settings.scenario == Scenario::Hang {
            loop {
                std::thread::sleep(Duration::from_secs(60));
            }
        }
        ExitCode::SUCCESS
    }

    /// One turn. Returns an exit code to stop.
    fn turn(&mut self) -> Option<ExitCode> {
        match self.settings.scenario {
            Scenario::Success
            | Scenario::ApiKey
            | Scenario::OtelMissing
            | Scenario::OtelMismatch
            | Scenario::NoStructured => {
                self.assistant(
                    json!([{ "type": "thinking", "thinking": "Looking at the task.", "signature": "c2ln" }]),
                    None,
                );
                self.assistant(json!([{ "type": "text", "text": "all good" }]), None);
                self.export_telemetry();
                let extra = if self.verdict && self.settings.scenario != Scenario::NoStructured {
                    json!({ "structured_output": { "verdict": "passed", "summary": "all good" } })
                } else {
                    json!({})
                };
                self.result("success", false, Some("all good"), extra);
            }
            Scenario::Tools => self.tools(),
            Scenario::Script => return self.play(),
            Scenario::IsError => {
                let body = json!({
                    "type": "assistant",
                    "message": { "id": "msg_err", "type": "message", "role": "assistant", "model": self.model,
                                 "content": [{ "type": "text", "text": "API Error: 500 Internal server error" }],
                                 "stop_reason": "stop_sequence", "usage": { "input_tokens": 0, "output_tokens": 0 } },
                    "parent_tool_use_id": null,
                    "error": "server_error",
                });
                self.emit(body);
                self.result(
                    "success",
                    true,
                    Some("API Error: 500 Internal server error"),
                    json!({ "api_error_status": 500 }),
                );
            }
            Scenario::NotLoggedIn => {
                self.result(
                    "success",
                    true,
                    Some("Not logged in · Please run /login"),
                    json!({}),
                );
            }
            Scenario::RateLimited => {
                let resets = 1_798_018_000;
                self.emit(json!({ "type": "rate_limit_event", "rate_limit_info": { "status": "allowed_warning", "rateLimitType": "five_hour", "resetsAt": resets, "utilization": 0.9 } }));
                self.emit(json!({ "type": "rate_limit_event", "rate_limit_info": { "status": "rejected", "rateLimitType": "five_hour", "resetsAt": resets, "utilization": 1 } }));
                let body = json!({
                    "type": "assistant",
                    "message": { "id": "msg_rl", "type": "message", "role": "assistant", "model": self.model,
                                 "content": [{ "type": "text", "text": "Claude usage limit reached." }],
                                 "stop_reason": "stop_sequence", "usage": { "input_tokens": 0, "output_tokens": 0 } },
                    "parent_tool_use_id": null,
                    "error": "rate_limit",
                });
                self.emit(body);
                self.result(
                    "success",
                    true,
                    Some("Claude usage limit reached."),
                    json!({}),
                );
            }
            Scenario::UntilInterrupted
            | Scenario::ExtraMcp
            | Scenario::WrongPermissionMode
            | Scenario::IgnoreInterrupt
            | Scenario::Hang => return self.until_interrupted(),
            Scenario::Crash => {
                self.assistant(
                    json!([{ "type": "tool_use", "id": "toolu_1", "name": "Bash", "input": { "command": "make" } }]),
                    None,
                );
                eprintln!("fake-claude: crashing in the middle of a turn");
                return Some(ExitCode::from(3));
            }
        }
        None
    }

    /// A long command until the interrupt control request: answered with a receipt and an
    /// `error_during_execution` result, ignored (`ignore-interrupt`), or the start of a
    /// hang (`hang`).
    fn until_interrupted(&mut self) -> Option<ExitCode> {
        self.assistant(
            json!([{ "type": "tool_use", "id": "toolu_1", "name": "Bash", "input": { "command": "sleep 600" } }]),
            None,
        );
        loop {
            let Some(message) = self.next() else {
                return Some(self.input_closed());
            };
            if message["type"] != "control_request" || message["request"]["subtype"] != "interrupt"
            {
                continue;
            }
            match self.settings.scenario {
                Scenario::IgnoreInterrupt => continue,
                Scenario::Hang => loop {
                    std::thread::sleep(Duration::from_secs(60));
                },
                _ => {}
            }
            let id = message["request_id"].clone();
            self.send(&json!({ "type": "control_response", "response": { "subtype": "success", "request_id": id, "response": { "still_queued": [] } } }));
            self.tool_result("toolu_1", json!("Interrupted by user"), true, None);
            self.result(
                "error_during_execution",
                true,
                None,
                json!({ "errors": ["Request was aborted."] }),
            );
            return None;
        }
    }

    /// The `tools` scenario.
    fn tools(&mut self) {
        let cwd = self.cwd.clone();
        self.assistant(
            json!([{ "type": "text", "text": "Running the tests." },
                   { "type": "tool_use", "id": "toolu_1", "name": "Bash", "input": { "command": "npm test" } }]),
            None,
        );
        self.tool_result("toolu_1", json!("1 failing"), true, None);
        self.assistant(
            json!([{ "type": "tool_use", "id": "toolu_2", "name": "TodoWrite", "input": { "todos": [
                { "content": "Fix the form", "status": "in_progress", "activeForm": "Fixing the form" },
                { "content": "Run the tests", "status": "pending", "activeForm": "Running the tests" }] } }]),
            None,
        );
        self.tool_result(
            "toolu_2",
            json!("Todos have been modified successfully"),
            false,
            None,
        );
        let file = cwd.join("hello.txt");
        let _ = std::fs::write(&file, "hello\n");
        self.assistant(
            json!([{ "type": "tool_use", "id": "toolu_3", "name": "Write", "input": { "file_path": file, "content": "hello\n" } }]),
            None,
        );
        self.tool_result("toolu_3", json!("File created successfully"), false, None);
        if let Some(server) = self.mcp_servers.first().cloned() {
            self.assistant(
                json!([{ "type": "tool_use", "id": "toolu_4", "name": format!("mcp__{server}__tap"), "input": { "x": 1, "y": 2 } }]),
                None,
            );
            self.tool_result(
                "toolu_4",
                json!([{ "type": "text", "text": "tapped" }]),
                false,
                None,
            );
        }
        self.assistant(
            json!([{ "type": "tool_use", "id": "toolu_5", "name": "WebFetch", "input": { "url": "https://example.test", "prompt": "Read" } }]),
            None,
        );
        self.emit(json!({ "type": "system", "subtype": "permission_denied", "tool_name": "WebFetch", "tool_use_id": "toolu_5", "message": "WebFetch is not available" }));
        self.tool_result("toolu_5", json!("Permission denied"), true, None);
        self.assistant(
            json!([{ "type": "tool_use", "id": "toolu_6", "name": "Agent", "input": { "description": "Review the change", "prompt": "Review hello.txt" } }]),
            None,
        );
        self.assistant(
            json!([{ "type": "tool_use", "id": "toolu_7", "name": "Read", "input": { "file_path": file } }]),
            Some("toolu_6"),
        );
        self.tool_result("toolu_7", json!("hello"), false, Some("toolu_6"));
        self.assistant(
            json!([{ "type": "text", "text": "Looks right." }]),
            Some("toolu_6"),
        );
        self.tool_result(
            "toolu_6",
            json!([{ "type": "text", "text": "Looks right." }]),
            false,
            None,
        );
        if let Some(project) = self.transcript.parent() {
            let subagents = project.join(&self.session_id).join("subagents");
            let _ = std::fs::create_dir_all(&subagents);
            append_log(
                &subagents.join("agent-1.jsonl"),
                &json!({ "fake": "subagent transcript" }),
            );
        }
        self.assistant(json!([{ "type": "text", "text": "Fixed it." }]), None);
        self.export_telemetry();
        let extra = if self.verdict {
            json!({ "structured_output": { "verdict": "passed", "summary": "fixed" } })
        } else {
            json!({})
        };
        self.result("success", false, Some("Fixed it."), extra);
    }

    /// Sends the turn's `claude_code.api_request` events when telemetry is switched on:
    /// OTLP/HTTP with protobuf to `OTEL_EXPORTER_OTLP_LOGS_ENDPOINT`, else to
    /// `$OTEL_EXPORTER_OTLP_ENDPOINT/v1/logs`, the per-signal variables winning as in the
    /// OpenTelemetry exporters; variables come from the settings' `env` before the
    /// process's. The token counts add up to `modelUsage`, except in `otel-mismatch`;
    /// `otel-missing` sends none.
    fn export_telemetry(&self) {
        let var = |name: &str| self.var(name).filter(|value| !value.is_empty());
        if self.settings.scenario == Scenario::OtelMissing
            || var("CLAUDE_CODE_ENABLE_TELEMETRY").as_deref() != Some("1")
            || var("OTEL_LOGS_EXPORTER").as_deref() != Some("otlp")
        {
            return;
        }
        let Some(url) = var("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT").or_else(|| {
            var("OTEL_EXPORTER_OTLP_ENDPOINT")
                .map(|endpoint| format!("{}/v1/logs", endpoint.trim_end_matches('/')))
        }) else {
            return;
        };
        let protocol =
            var("OTEL_EXPORTER_OTLP_LOGS_PROTOCOL").or_else(|| var("OTEL_EXPORTER_OTLP_PROTOCOL"));
        if protocol.as_deref() != Some("http/protobuf") {
            append_log(
                &self.settings.log,
                &json!({ "otlp": "not http/protobuf: nothing sent" }),
            );
            return;
        }
        let mut records = Vec::new();
        for (n, (model, request_id, input, output, read, create)) in
            self.requests().into_iter().enumerate()
        {
            let input = if self.settings.scenario == Scenario::OtelMismatch && n == 0 {
                input + 7
            } else {
                input
            };
            records.push(vec![
                ("event.name", Attr::Str("api_request".to_owned())),
                ("event.sequence", Attr::Int(n as i64)),
                ("session.id", Attr::Str(self.session_id.clone())),
                (
                    "user.account_uuid",
                    Attr::Str(FAKE_CLAUDE_ACCOUNT_UUID.to_owned()),
                ),
                ("user.email", Attr::Str(FAKE_CLAUDE_EMAIL.to_owned())),
                ("organization.id", Attr::Str("org-fake".to_owned())),
                ("model", Attr::Str(model)),
                ("input_tokens", Attr::Int(input as i64)),
                ("output_tokens", Attr::Int(output as i64)),
                ("cache_read_tokens", Attr::Int(read as i64)),
                ("cache_creation_tokens", Attr::Int(create as i64)),
                ("cost_usd", Attr::Double(0.01)),
                ("duration_ms", Attr::Int(500)),
                ("request_id", Attr::Str(request_id)),
            ]);
        }
        let mut resource: Vec<(String, Attr)> = vec![(
            "service.name".to_owned(),
            Attr::Str("claude-code".to_owned()),
        )];
        if let Some(attributes) = var("OTEL_RESOURCE_ATTRIBUTES") {
            for pair in attributes.split(',') {
                if let Some((key, value)) = pair.split_once('=') {
                    resource.push((key.to_owned(), Attr::Str(value.to_owned())));
                }
            }
        }
        let body = otlp::logs_request(&resource, &records);
        let outcome = otlp::post(&url, &body);
        append_log(
            &self.settings.log,
            &json!({ "otlp": { "records": records.len(), "bytes": body.len(), "url": url, "status": outcome } }),
        );
    }
}

/// An attribute value of a log record.
enum Attr {
    Str(String),
    Int(i64),
    Double(f64),
}

/// Just enough OTLP to send log records: the protobuf messages of
/// `opentelemetry/proto/collector/logs/v1` (ExportLogsServiceRequest, ResourceLogs,
/// ScopeLogs, LogRecord, KeyValue, AnyValue), encoded by hand, and an HTTP/1.1 POST.
mod otlp {
    use super::{Attr, Read, TcpStream, Write};
    use std::time::Duration;

    fn varint(out: &mut Vec<u8>, mut value: u64) {
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            if value == 0 {
                out.push(byte);
                return;
            }
            out.push(byte | 0x80);
        }
    }

    fn tag(out: &mut Vec<u8>, field: u32, wire: u8) {
        varint(out, (u64::from(field) << 3) | u64::from(wire));
    }

    fn bytes(out: &mut Vec<u8>, field: u32, value: &[u8]) {
        tag(out, field, 2);
        varint(out, value.len() as u64);
        out.extend_from_slice(value);
    }

    fn fixed64(out: &mut Vec<u8>, field: u32, value: u64) {
        tag(out, field, 1);
        out.extend_from_slice(&value.to_le_bytes());
    }

    fn any_value(value: &Attr) -> Vec<u8> {
        let mut out = Vec::new();
        match value {
            Attr::Str(text) => bytes(&mut out, 1, text.as_bytes()),
            Attr::Int(n) => {
                tag(&mut out, 3, 0);
                varint(&mut out, *n as u64);
            }
            Attr::Double(f) => fixed64(&mut out, 4, f.to_bits()),
        }
        out
    }

    fn key_value(key: &str, value: &Attr) -> Vec<u8> {
        let mut out = Vec::new();
        bytes(&mut out, 1, key.as_bytes());
        bytes(&mut out, 2, &any_value(value));
        out
    }

    /// An ExportLogsServiceRequest with one resource, one scope and one log record per
    /// entry of `records`, each with body and event name `claude_code.api_request`.
    pub(super) fn logs_request(
        resource: &[(String, Attr)],
        records: &[Vec<(&str, Attr)>],
    ) -> Vec<u8> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let mut resource_message = Vec::new();
        for (key, value) in resource {
            bytes(&mut resource_message, 1, &key_value(key, value));
        }
        let mut scope = Vec::new();
        bytes(&mut scope, 1, b"com.anthropic.claude_code.events");
        bytes(&mut scope, 2, super::FAKE_CLAUDE_VERSION.as_bytes());
        let mut scope_logs = Vec::new();
        bytes(&mut scope_logs, 1, &scope);
        for attributes in records {
            let mut record = Vec::new();
            fixed64(&mut record, 1, now);
            tag(&mut record, 2, 0);
            varint(&mut record, 9); // SEVERITY_NUMBER_INFO
            bytes(
                &mut record,
                5,
                &any_value(&Attr::Str("claude_code.api_request".to_owned())),
            );
            for (key, value) in attributes {
                bytes(&mut record, 6, &key_value(key, value));
            }
            fixed64(&mut record, 11, now);
            bytes(&mut record, 12, b"claude_code.api_request");
            bytes(&mut scope_logs, 2, &record);
        }
        let mut resource_logs = Vec::new();
        bytes(&mut resource_logs, 1, &resource_message);
        bytes(&mut resource_logs, 2, &scope_logs);
        let mut request = Vec::new();
        bytes(&mut request, 1, &resource_logs);
        request
    }

    /// POSTs `body` as `application/x-protobuf` to an `http://host:port/path` URL; the
    /// response's status code, or the error.
    pub(super) fn post(url: &str, body: &[u8]) -> Result<u16, String> {
        let rest = url
            .strip_prefix("http://")
            .ok_or_else(|| format!("not an http URL: {url}"))?;
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let mut stream = TcpStream::connect(authority).map_err(|e| e.to_string())?;
        let timeout = Some(Duration::from_secs(5));
        stream
            .set_read_timeout(timeout)
            .map_err(|e| e.to_string())?;
        stream
            .set_write_timeout(timeout)
            .map_err(|e| e.to_string())?;
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: {authority}\r\nContent-Type: application/x-protobuf\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream
            .write_all(head.as_bytes())
            .map_err(|e| e.to_string())?;
        stream.write_all(body).map_err(|e| e.to_string())?;
        let mut response = Vec::new();
        let _ = stream.read_to_end(&mut response);
        let text = String::from_utf8_lossy(&response);
        text.split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .ok_or_else(|| "no HTTP status in the answer".to_owned())
    }
}

/// The transcript directory name of a working directory, as the sessions page describes
/// it: every character that is not a letter or digit replaced by `-`; names over 200
/// characters cut and followed by a hash (fake-claude's own: the documentation does not
/// give the hash).
fn encode_dir(cwd: &Path) -> String {
    let full: String = cwd
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    if full.len() <= 200 {
        return full;
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in full.bytes() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
    format!("{}-{hash:016x}", &full[..200])
}

/// Whether `text` is a UUID (`8-4-4-4-12` hexadecimal digits).
fn is_uuid(text: &str) -> bool {
    let groups: Vec<&str> = text.split('-').collect();
    groups.len() == 5
        && groups
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(group, len)| group.len() == len && group.chars().all(|c| c.is_ascii_hexdigit()))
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
