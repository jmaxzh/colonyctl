//! The CLI against a fake API: requests, `--json` output, exit codes and dispatcher
//! identity (`docs/api.md` §6, §8).

mod common;

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use common::{FakeApi, error, finished_job, running_job, to_value};
use qarig_protocol::api::{
    DispatchResponse, ErrorDetail, JobActionResponse, JobList, MissingRequirement, RequirementKind,
    StepList, StepView, WaitResponse,
};
use qarig_protocol::domain::{DispatcherKind, JobState};
use qarig_protocol::ids::{AgentName, AttemptNo, JobId, TaskId};
use qarig_protocol::steps::StepPayload;
use serde_json::{Value, json};

/// Runs qarig with `QARIG_HOME` = `home` and no agent environment variables.
fn run(home: &Path, args: &[&str]) -> Output {
    run_with(home, args, &[], None)
}

fn run_with(home: &Path, args: &[&str], env: &[(&str, &str)], stdin: Option<&str>) -> Output {
    let mut command = Command::new(common::binary());
    command
        .args(args)
        .env("QARIG_HOME", home)
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("QARIG_JOB_ID")
        .env_remove("RUST_LOG")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in env {
        command.env(name, value);
    }
    let mut child = command.spawn().unwrap_or_else(|e| panic!("spawn: {e}"));
    if let (Some(mut input), Some(text)) = (child.stdin.take(), stdin) {
        let _ = input.write_all(text.as_bytes());
    }
    child
        .wait_with_output()
        .unwrap_or_else(|e| panic!("wait: {e}"))
}

fn code(output: &Output) -> i32 {
    output.status.code().unwrap_or(-1)
}

fn stdout_json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is not JSON ({e}): {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn stderr_json(output: &Output) -> Value {
    let text = String::from_utf8_lossy(&output.stderr);
    let line = text.lines().last().unwrap_or_default();
    serde_json::from_str(line).unwrap_or_else(|e| panic!("stderr is not JSON ({e}): {text}"))
}

#[test]
fn status_of_a_job_prints_the_api_json() {
    let job = to_value(&finished_job(12));
    let served = job.clone();
    let api = FakeApi::start(move |r| match r.path.as_str() {
        "/api/v1/jobs/12" => (200, served.clone()),
        _ => error(
            ErrorDetail::NotFound {
                entity: "job".into(),
                id: "99".into(),
            },
            "no job #99",
        ),
    });
    let home = api.home();

    let output = run(home.path(), &["status", "#12", "--json"]);
    assert_eq!(code(&output), 0, "{output:?}");
    assert_eq!(stdout_json(&output), job);

    let output = run(home.path(), &["status", "12"]);
    assert_eq!(code(&output), 0);
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("#12 job 12"), "{text}");
    assert!(
        text.contains("final message (agent text, untrusted)"),
        "{text}"
    );

    let output = run(home.path(), &["status", "99", "--json"]);
    assert_eq!(code(&output), 3);
    let error = stderr_json(&output);
    assert_eq!(error["code"], "not_found");
    assert_eq!(error["entity"], "job");
    assert!(output.stdout.is_empty());

    let requests = api.requests();
    assert!(requests.iter().all(|r| r.method == "GET"));
    assert!(
        requests
            .iter()
            .all(|r| r.authorization.as_deref() == Some(&format!("Bearer {}", common::TOKEN)))
    );
    // Each request with the token came after a health check with a fresh challenge and
    // without the token (api §2).
    let checks = api.health_checks();
    assert_eq!(checks.len(), requests.len());
    assert!(checks.iter().all(|c| c.authorization.is_none()));
    assert!(checks.iter().all(|c| c.query("challenge").is_some()));
    assert_ne!(checks[0].query("challenge"), checks[1].query("challenge"));
}

#[test]
fn every_error_code_has_its_exit_code() {
    let cases: Vec<(ErrorDetail, i32)> = vec![
        (
            ErrorDetail::InvalidRequest {
                field: Some("prompt".into()),
            },
            2,
        ),
        (ErrorDetail::PayloadTooLarge { limit: 1 }, 2),
        (
            ErrorDetail::UnknownAgent {
                agent: AgentName::new("x"),
                known: vec![],
            },
            3,
        ),
        (
            ErrorDetail::Conflict {
                job: Some(JobId::new(1)),
            },
            4,
        ),
        (
            ErrorDetail::UnsatisfiableRequirements {
                missing: vec![MissingRequirement {
                    requirement: RequirementKind::Resource,
                    value: "phone".into(),
                    nodes_with_it: vec![],
                }],
            },
            5,
        ),
        (
            ErrorDetail::TaskJobLimit {
                task: TaskId::new("t"),
                limit: 20,
            },
            6,
        ),
        (ErrorDetail::JobLimit { limit: 100 }, 6),
        (ErrorDetail::Forbidden, 7),
        (ErrorDetail::Unavailable, 8),
        (ErrorDetail::Internal, 1),
    ];
    for (detail, expected) in cases {
        let (status, body) = error(detail, "scripted");
        let served = body.clone();
        let api = FakeApi::start(move |_| (status, served.clone()));
        let home = api.home();
        let output = run(
            home.path(),
            &["dispatch", "--agent", "tester", "-p", "x", "--json"],
        );
        assert_eq!(code(&output), expected, "{body}");
        assert_eq!(stderr_json(&output), body);
    }

    // A code this version does not know: exit 1, the body passed on as it is.
    let api = FakeApi::start(|_| (418, json!({"code": "teapot", "message": "no", "extra": 1})));
    let home = api.home();
    let output = run(home.path(), &["status", "1", "--json"]);
    assert_eq!(code(&output), 1);
    assert_eq!(stderr_json(&output)["code"], "teapot");
    assert_eq!(stderr_json(&output)["extra"], 1);

    // Another token than the hub's: the hub's proof does not match it, so the token is
    // not sent at all (api §2).
    let api = FakeApi::start(|_| (200, json!([])));
    let home = api.home();
    std::fs::write(home.path().join("api-token"), "1".repeat(64)).unwrap_or_else(|e| panic!("{e}"));
    let output = run(home.path(), &["status", "--agents", "--json"]);
    assert_eq!(code(&output), 8);
    let refused = stderr_json(&output);
    assert_eq!(refused["code"], "hub_unverified");
    assert!(
        refused["message"]
            .as_str()
            .is_some_and(|m| m.contains("api-token")),
        "{refused}"
    );
    assert!(api.requests().is_empty());
    assert_eq!(api.health_checks().len(), 1);

    // A token the hub does not take (the hub's own check, behind the proof).
    let api = FakeApi::start(|_| error(ErrorDetail::Unauthorized, "bad token"));
    let home = api.home();
    let output = run(home.path(), &["status", "--agents", "--json"]);
    assert_eq!(code(&output), 7);
    assert_eq!(stderr_json(&output)["code"], "unauthorized");
}

#[test]
fn an_unreachable_hub_exits_with_8() {
    let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    // No token: the hub never ran here.
    let output = run(home.path(), &["status", "--json"]);
    assert_eq!(code(&output), 8);
    assert_eq!(stderr_json(&output)["code"], "hub_unreachable");
    // A token, but nothing listens.
    common::write_home(home.path(), common::closed_port());
    let output = run(home.path(), &["status", "--nodes", "--json"]);
    assert_eq!(code(&output), 8);
    assert_eq!(stderr_json(&output)["code"], "hub_unreachable");
    let output = run(home.path(), &["status", "--nodes"]);
    assert!(String::from_utf8_lossy(&output.stderr).contains("qarig up"));
}

#[test]
fn dispatch_sends_the_request_with_the_dispatcher() {
    let response = DispatchResponse {
        job: JobId::new(7),
        task: TaskId::new("claude-code:s1"),
        state: JobState::Queued,
        deduplicated: false,
    };
    let served = to_value(&response);
    let api = FakeApi::start(move |r| match (r.method.as_str(), r.path.as_str()) {
        ("POST", "/api/v1/jobs") => (201, served.clone()),
        _ => (
            404,
            json!({"code": "not_found", "message": "?", "entity": "route", "id": ""}),
        ),
    });
    let home = api.home();
    let work = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let work_path = work.path().to_string_lossy().into_owned();

    let output = run_with(
        home.path(),
        &[
            "dispatch",
            "--agent",
            "tester",
            "--prompt-file",
            "-",
            "--title",
            "check",
            "--workspace",
            &work_path,
            "--resource",
            "phone",
            "--client-request-id",
            "k1",
            "--json",
        ],
        &[("CLAUDE_CODE_SESSION_ID", "s1")],
        Some("Run the tests.\n"),
    );
    assert_eq!(code(&output), 0, "{output:?}");
    assert_eq!(stdout_json(&output), to_value(&response));
    let body = &api.requests()[0].body;
    assert_eq!(body["agent"], "tester");
    assert_eq!(body["prompt"], "Run the tests.\n");
    assert_eq!(body["title"], "check");
    assert_eq!(body["clientRequestId"], "k1");
    assert_eq!(
        body["dispatcher"],
        json!({"kind": "claude-code", "sessionId": "s1", "turnId": null})
    );
    assert_eq!(body["workspace"]["kind"], "directory");
    // In the resolved form nodes report their roots in, whatever spelling was given (the
    // system's temporary directory may be an 8.3 short name or a symbolic link).
    let resolved = std::fs::canonicalize(work.path()).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        body["workspace"]["path"],
        qarig_platform::paths::plain(&resolved)
            .to_string_lossy()
            .as_ref()
    );
    assert_eq!(body["requires"]["resources"], json!(["phone"]));

    // Without Claude Code: the CLI itself; the workspace defaults to the current directory.
    let output = run(home.path(), &["dispatch", "--agent", "tester", "-p", "x"]);
    assert_eq!(code(&output), 0, "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("#7 queued in task claude-code:s1"));
    let body = &api.requests()[1].body;
    assert_eq!(body["dispatcher"]["kind"], "cli");
    assert_eq!(body["dispatcher"]["sessionId"], Value::Null);
    let path = body["workspace"]["path"].as_str().unwrap_or_default();
    assert!(Path::new(path).is_absolute(), "{path}");

    // Inside a job: refused before any request.
    let output = run_with(
        home.path(),
        &["dispatch", "--agent", "tester", "-p", "x", "--json"],
        &[("QARIG_JOB_ID", "3")],
        None,
    );
    assert_eq!(code(&output), 7);
    assert_eq!(stderr_json(&output)["code"], "dispatch_inside_job");
    assert_eq!(api.requests().len(), 2);
}

#[test]
fn stop_and_cancel_name_who_asks() {
    let api = FakeApi::start(|r| {
        let response = JobActionResponse {
            job: running_job(5),
            changed: r.path.ends_with("/stop"),
        };
        (200, to_value(&response))
    });
    let home = api.home();
    let output = run(home.path(), &["stop", "5", "--reason", "enough", "--json"]);
    assert_eq!(code(&output), 0, "{output:?}");
    assert_eq!(stdout_json(&output)["changed"], true);
    let output = run(home.path(), &["cancel", "#5"]);
    assert_eq!(code(&output), 0);
    assert!(String::from_utf8_lossy(&output.stdout).contains("(nothing to do)"));
    let requests = api.requests();
    assert_eq!(requests[0].path, "/api/v1/jobs/5/stop");
    assert_eq!(
        requests[0].body,
        json!({"reason": "enough", "by": {"kind": "cli", "sessionId": null, "turnId": null}})
    );
    assert_eq!(requests[1].path, "/api/v1/jobs/5/cancel");
    assert_eq!(requests[1].body["reason"], Value::Null);
}

#[test]
fn status_lists_and_logs_pass_their_queries() {
    let list = JobList {
        jobs: vec![running_job(2), finished_job(1)],
        next_before: Some(JobId::new(1)),
    };
    let steps = StepList {
        steps: vec![StepView {
            job: JobId::new(2),
            attempt: AttemptNo::FIRST,
            seq: 4,
            node_time: common::ts("2026-12-22T10:00:02Z"),
            truncated: false,
            untrusted: StepPayload::Message {
                markdown: "Done.".into(),
            },
        }],
        next_after_seq: None,
    };
    let (list_value, steps_value) = (to_value(&list), to_value(&steps));
    let api = FakeApi::start(move |r| match r.path.as_str() {
        "/api/v1/jobs" => (200, list_value.clone()),
        "/api/v1/jobs/2/steps" => (200, steps_value.clone()),
        "/api/v1/tasks" => (200, json!({"tasks": [], "nextBefore": null})),
        "/api/v1/agents" | "/api/v1/nodes" => (200, json!([])),
        _ => (500, json!({"code": "internal", "message": "?"})),
    });
    let home = api.home();

    let output = run(
        home.path(),
        &[
            "status", "--task", "cli:t", "--state", "running", "--limit", "5", "--json",
        ],
    );
    assert_eq!(code(&output), 0, "{output:?}");
    assert_eq!(stdout_json(&output), to_value(&list));
    let request = &api.requests()[0];
    assert_eq!(request.query("task"), Some("cli:t"));
    assert_eq!(request.query("state"), Some("running"));
    assert_eq!(request.query("limit"), Some("5"));

    let output = run(home.path(), &["status"]);
    assert_eq!(code(&output), 0, "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.contains("task cli:t") && text.contains("more: --before 1"),
        "{text}"
    );

    let output = run(
        home.path(),
        &[
            "logs",
            "2",
            "--tail",
            "5",
            "--kinds",
            "message,error",
            "--json",
        ],
    );
    assert_eq!(code(&output), 0, "{output:?}");
    assert_eq!(stdout_json(&output), to_value(&steps));
    let request = api
        .requests()
        .into_iter()
        .find(|r| r.path.ends_with("/steps"));
    let request = request.unwrap_or_else(|| panic!("no steps request"));
    assert_eq!(request.query("tail"), Some("5"));
    assert_eq!(request.query("kinds"), Some("message,error"));
    let output = run(home.path(), &["logs", "2"]);
    assert!(String::from_utf8_lossy(&output.stdout).contains("[4] message\n    Done."));

    for args in [
        ["status", "--agents", "--json"],
        ["status", "--nodes", "--json"],
    ] {
        let output = run(home.path(), &args);
        assert_eq!(code(&output), 0);
        assert_eq!(stdout_json(&output), json!([]));
    }
}

#[test]
fn wait_continues_with_the_pending_jobs() {
    let api = FakeApi::start(|r| {
        let jobs = r.body["jobs"].as_array().map(Vec::len).unwrap_or(0);
        let response = if r.body["task"].is_string() {
            // First call: by task; one job finished, two pending.
            WaitResponse {
                finished: vec![],
                pending: vec![JobId::new(1), JobId::new(2)],
                timed_out: true,
                retry_after_s: None,
                attention: Vec::new(),
                attention_cursor: 0,
            }
        } else if jobs == 2 {
            WaitResponse {
                finished: vec![finished_job(1)],
                pending: vec![JobId::new(2)],
                timed_out: false,
                retry_after_s: Some(0),
                attention: Vec::new(),
                attention_cursor: 0,
            }
        } else {
            WaitResponse {
                finished: vec![finished_job(2)],
                pending: vec![],
                timed_out: false,
                retry_after_s: None,
                attention: Vec::new(),
                attention_cursor: 0,
            }
        };
        (200, to_value(&response))
    });
    let home = api.home();
    let output = run(home.path(), &["wait", "--task", "cli:t", "--all", "--json"]);
    assert_eq!(code(&output), 0, "{output:?}");
    let result = stdout_json(&output);
    assert_eq!(result["finished"].as_array().map(Vec::len), Some(2));
    assert_eq!(result["pending"], json!([]));
    assert_eq!(result["timedOut"], false);
    assert_eq!(result["retryAfterS"], Value::Null);
    let requests = api.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].body["task"], "cli:t");
    assert_eq!(requests[0].body["jobs"], json!([]));
    assert_eq!(requests[0].body["mode"], "all");
    assert_eq!(requests[0].body["timeoutS"], 280);
    // Continued with `pending`, never with the task again.
    assert_eq!(requests[1].body["jobs"], json!([1, 2]));
    assert_eq!(requests[1].body["task"], Value::Null);
    assert_eq!(requests[2].body["jobs"], json!([2]));
}

#[test]
fn wait_that_times_out_exits_with_9() {
    let api = FakeApi::start(|r| {
        let timeout = r.body["timeoutS"].as_u64().unwrap_or(0);
        assert!((1..=280).contains(&timeout));
        let response = WaitResponse {
            finished: vec![],
            pending: vec![JobId::new(4)],
            timed_out: true,
            retry_after_s: Some(1),
            attention: Vec::new(),
            attention_cursor: 0,
        };
        (200, to_value(&response))
    });
    let home = api.home();
    let output = run(home.path(), &["wait", "4", "--timeout", "1s", "--json"]);
    assert_eq!(code(&output), 9, "{output:?}");
    let result: WaitResponse =
        serde_json::from_value(stdout_json(&output)).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(result.pending, vec![JobId::new(4)]);
    assert!(result.timed_out);
    assert_eq!(api.requests()[0].body["timeoutS"], 1);
    assert_eq!(api.requests()[0].body["mode"], "any");

    let output = run(home.path(), &["wait", "4", "--timeout", "1s"]);
    assert_eq!(code(&output), 9);
    assert!(String::from_utf8_lossy(&output.stdout).contains("timed out; still pending: #4"));
}

/// A `NodeView` as the hub sends it.
fn node_view(name: &str, running: u32, draining: bool) -> Value {
    json!({
        "name": name, "os": null, "platform": null, "online": true, "local": false, "priority": 0,
        "maxParallel": 1, "running": running, "acceptsNewWork": !draining, "pausedReason": null,
        "draining": draining, "tunnel": null, "labels": [], "resources": [], "runtimes": [],
        "rateLimits": [], "lastSeenAt": null,
        "quota": [{"runtime": "codex", "state": "exhausted", "resetsAt": "2026-12-27T10:00:00Z"}]
    })
}

/// `node drain --wait` returns once nothing runs on the node, and asks through a restart of
/// the hub.
#[test]
fn drain_waits_until_nothing_runs() {
    let polls = std::sync::atomic::AtomicU32::new(0);
    let api = FakeApi::start(move |request| {
        if request.path.ends_with("/drain") {
            return (
                200,
                json!({"node": node_view("mac-mini", 2, true), "changed": true}),
            );
        }
        match polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
            0 => (200, json!([node_view("mac-mini", 1, true)])),
            1 => error(ErrorDetail::Unavailable, "restarting"),
            _ => (200, json!([node_view("mac-mini", 0, true)])),
        }
    });
    let home = api.home();
    let output = run(
        home.path(),
        &["node", "drain", "mac-mini", "--wait", "--json"],
    );
    assert_eq!(code(&output), 0, "{output:?}");
    let result = stdout_json(&output);
    assert_eq!(
        (&result["changed"], &result["node"]["running"]),
        (&json!(true), &json!(0))
    );
    let requests = api.requests();
    assert_eq!(requests[0].path, "/api/v1/nodes/mac-mini/drain");
    assert_eq!(requests.len(), 4);

    // Without `--wait` it says what still runs.
    let output = run(home.path(), &["node", "drain", "mac-mini"]);
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("2 job(s) still run"), "{text}");
    let output = run(home.path(), &["status", "--nodes"]);
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.contains("[draining; codex: quota used up, resets"),
        "{text}"
    );
}

/// The token goes into a new file only the user can read, and nowhere else.
#[test]
fn node_add_writes_the_token_to_a_new_private_file() {
    const NODE_TOKEN: &str = "qnode1.0123456789abcdef.secret";
    let api = FakeApi::start(|request| {
        if request.body["name"] == "taken" {
            return error(ErrorDetail::Conflict { job: None }, "registered already");
        }
        (
            201,
            json!({"node": request.body["name"], "token": NODE_TOKEN}),
        )
    });
    let home = api.home();
    let file = home.path().join("mac.token");
    let path = file.to_string_lossy().into_owned();
    for json in [true, false] {
        let mut args = vec!["node", "add", "mac-mini", "--token-file", &path];
        if json {
            args.push("--json");
        }
        let output = run(home.path(), &args);
        assert_eq!(code(&output), 0, "{output:?}");
        assert_eq!(
            std::fs::read_to_string(&file).ok().as_deref(),
            Some(NODE_TOKEN)
        );
        assert_eq!(qarig_platform::is_private_file(&file).ok(), Some(true));
        for text in [&output.stdout, &output.stderr] {
            assert!(
                !String::from_utf8_lossy(text).contains("secret"),
                "{output:?}"
            );
        }
        let _ = std::fs::remove_file(&file);
    }

    // A refused name leaves no file behind.
    let output = run(
        home.path(),
        &["node", "add", "taken", "--token-file", &path],
    );
    assert_eq!(code(&output), 4, "{output:?}");
    assert!(!file.exists());
    // An existing file is left alone, and nothing is registered.
    std::fs::write(&file, "mine").unwrap_or_else(|e| panic!("{e}"));
    let before = api.requests().len();
    let output = run(
        home.path(),
        &["node", "add", "mac-mini", "--token-file", &path],
    );
    assert_eq!(code(&output), 2, "{output:?}");
    assert_eq!(std::fs::read_to_string(&file).ok().as_deref(), Some("mine"));
    assert_eq!(api.requests().len(), before);
}

#[test]
fn commands_of_later_milestones_say_so() {
    let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    for args in [
        vec!["label", "12", "passed"],
        vec!["exp", "create", "x"],
        vec!["reprocess"],
        vec!["purge", "--older-than", "30d"],
        vec!["self-update"],
    ] {
        let output = run(home.path(), &args);
        assert_eq!(code(&output), 2, "{args:?}");
        let text = String::from_utf8_lossy(&output.stderr);
        assert!(text.contains("is not available yet"), "{args:?}: {text}");
    }
    let output = run(home.path(), &["label", "1", "--json"]);
    assert_eq!(stderr_json(&output)["code"], "invalid_request");
}

/// Only here: on Windows and macOS these commands change what starts at login, which no test
/// does (`commands/install/tests.rs` runs them against a service of the test's own).
#[cfg(target_os = "linux")]
#[test]
fn linux_installs_nothing() {
    let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    for (args, instead) in [
        (&["node", "install"][..], "qarig node run"),
        (&["node", "uninstall"][..], "qarig node run"),
        (&["up", "--install"][..], "qarig up"),
        (&["down"][..], "qarig up"),
    ] {
        let output = run(home.path(), args);
        assert_eq!(code(&output), 2, "{args:?}");
        let text = String::from_utf8_lossy(&output.stderr);
        assert!(text.contains(instead), "{args:?}: {text}");
    }
    let left = std::fs::read_dir(home.path()).map(Iterator::count);
    assert_eq!(left.ok(), Some(0));
}

#[test]
fn init_writes_valid_starting_files() {
    let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let work = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let root = work.path().to_string_lossy().into_owned();
    let output = run(home.path(), &["init", "--workspace-root", &root, "--json"]);
    assert_eq!(code(&output), 0, "{output:?}");
    assert_eq!(
        stdout_json(&output)["written"].as_array().map(Vec::len),
        Some(2)
    );
    let hub = std::fs::read_to_string(home.path().join("qarig.toml")).unwrap_or_default();
    assert!(qarig_protocol::config::HubConfig::from_toml_str(&hub).is_ok());
    let node =
        std::fs::read_to_string(home.path().join("node").join("node.toml")).unwrap_or_default();
    let node =
        qarig_protocol::config::NodeConfig::from_toml_str(&node).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(node.policy.workspace_roots, vec![work.path().to_path_buf()]);
    let output = run(home.path(), &["init", "--json"]);
    assert_eq!(
        stdout_json(&output)["kept"].as_array().map(Vec::len),
        Some(2)
    );
}

#[test]
fn bad_usage_exits_with_2() {
    let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(code(&run(home.path(), &["wait"])), 2);
    assert_eq!(code(&run(home.path(), &["dispatch", "--agent", "a"])), 2);
    assert_eq!(code(&run(home.path(), &["frobnicate"])), 2);
    let output = run(home.path(), &["--version"]);
    assert_eq!(code(&output), 0);
    assert!(String::from_utf8_lossy(&output.stdout).starts_with("qarig "));
    let _ = DispatcherKind::Cli;
}

/// A prompt over the hub's limit fails before it is sent, as `payload_too_large` (exit
/// 2), not as a broken connection.
#[test]
fn an_oversized_prompt_is_refused_before_sending() {
    let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    common::write_home(home.path(), common::closed_port());
    let prompt = home.path().join("big.txt");
    std::fs::write(&prompt, "x".repeat(600 * 1024)).unwrap_or_else(|e| panic!("{e}"));
    let prompt = prompt.to_string_lossy().into_owned();
    let output = run(
        home.path(),
        &[
            "--json",
            "dispatch",
            "--agent",
            "tester",
            "--prompt-file",
            &prompt,
        ],
    );
    assert_eq!(code(&output), 2);
    assert_eq!(stderr_json(&output)["code"], "payload_too_large");
}

/// Text mode names what the JSON error carries: the requirement no node meets (with a
/// hint for the workspace) and the agents that exist.
#[test]
fn text_errors_carry_their_details() {
    let (status, body) = error(
        ErrorDetail::UnsatisfiableRequirements {
            missing: vec![MissingRequirement {
                requirement: RequirementKind::Workspace,
                value: "D:\\elsewhere".into(),
                nodes_with_it: vec![],
            }],
        },
        "no node can satisfy the job's requirements",
    );
    let api = FakeApi::start(move |_| (status, body.clone()));
    let home = api.home();
    let output = run(home.path(), &["dispatch", "--agent", "tester", "-p", "x"]);
    assert_eq!(code(&output), 5);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(stderr.contains("workspace `D:\\elsewhere`"), "{stderr}");
    assert!(stderr.contains("workspace_roots"), "{stderr}");

    let (status, body) = error(
        ErrorDetail::UnknownAgent {
            agent: AgentName::new("codr"),
            known: vec![AgentName::new("coder"), AgentName::new("tester")],
        },
        "unknown agent `codr`",
    );
    let api = FakeApi::start(move |_| (status, body.clone()));
    let home = api.home();
    let output = run(home.path(), &["dispatch", "--agent", "codr", "-p", "x"]);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(stderr.contains("known agents: coder, tester"), "{stderr}");
}

/// With `--json`, a command line that cannot be parsed fails with the usual error JSON.
#[test]
fn usage_errors_are_json_with_json() {
    let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    for args in [
        &["status", "--bogus", "--json"][..],
        &["--json", "wait"][..],
    ] {
        let output = run(home.path(), args);
        assert_eq!(code(&output), 2);
        let error = stderr_json(&output);
        assert_eq!(error["code"], "invalid_request", "{error}");
        assert!(error["message"].as_str().is_some_and(|m| !m.is_empty()));
    }
    // Help still prints help.
    let output = run(home.path(), &["--json", "--help"]);
    assert_eq!(code(&output), 0);
}
