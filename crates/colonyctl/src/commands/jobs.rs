//! The commands that call the API: `status`, `logs`, `dispatch`, `wait`, `stop`,
//! `cancel` (`docs/api.md` §8, which maps them to MCP tools and routes).

use std::io::Read as _;
use std::time::Duration;

use colonyctl_protocol::api::EXIT_WAIT_TIMED_OUT;
use colonyctl_protocol::api::ErrorDetail;
use colonyctl_protocol::api::{
    AgentView, DispatchRequest, DispatchResponse, JobActionResponse, JobList, JobView,
    ListJobsQuery, ListTasksQuery, MAX_WAIT_TIMEOUT_S, NodeView, StepList, StepsQuery, StopRequest,
    TaskList, WaitMode, WaitRequest, WaitResponse,
};
use colonyctl_protocol::domain::{Requirements, WorkspaceSpec};
use colonyctl_protocol::ids::{JobId, TaskId};
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::cli::{DispatchArgs, LogsArgs, StatusArgs, StopArgs, WaitArgs};
use crate::client::{ApiClient, REQUEST_TIMEOUT, WAIT_MARGIN, decode, query_pairs};
use crate::failure::Failure;
use crate::identity::Environment;
use crate::output::{self, Output};

/// The longest pause between retries of a wait after the hub went away.
const MAX_WAIT_BACKOFF: Duration = Duration::from_secs(30);

/// `colonyctl status`.
pub async fn status(client: &ApiClient, args: StatusArgs, out: Output) -> Result<u8, Failure> {
    if let Some(job) = args.job {
        let value = client.get(&job_path(job), &[]).await?;
        return print(out, value, |job: JobView| output::job_detail(&job));
    }
    if args.agents {
        let value = client.get(&["api", "v1", "agents"], &[]).await?;
        return print(out, value, |agents: Vec<AgentView>| {
            output::agents_table(&agents)
        });
    }
    if args.nodes {
        let value = client.get(&["api", "v1", "nodes"], &[]).await?;
        return print(out, value, |nodes: Vec<NodeView>| {
            output::nodes_table(&nodes)
        });
    }
    let query = ListJobsQuery {
        task: args.task.clone(),
        state: args.state,
        limit: args.limit,
        before: args.before,
    };
    let value = client
        .get(&["api", "v1", "jobs"], &query_pairs(&query)?)
        .await?;
    if out.json {
        out.print_json(&value);
        return Ok(0);
    }
    let list: JobList = decode(value)?;
    // Task titles for the group headers; the list is still useful without them.
    let tasks = match &args.task {
        Some(task) => client
            .get(&["api", "v1", "tasks", task.as_str()], &[])
            .await
            .ok()
            .and_then(|v| decode(v).ok())
            .into_iter()
            .collect(),
        None => client
            .get(
                &["api", "v1", "tasks"],
                &query_pairs(&ListTasksQuery {
                    limit: Some(500),
                    ..ListTasksQuery::default()
                })?,
            )
            .await
            .ok()
            .and_then(|v| decode::<TaskList>(v).ok())
            .map(|list| list.tasks)
            .unwrap_or_default(),
    };
    print!("{}", jobs_by_task(&list, &tasks));
    Ok(0)
}

fn jobs_by_task(list: &JobList, tasks: &[colonyctl_protocol::api::TaskView]) -> String {
    use std::fmt::Write as _;
    if list.jobs.is_empty() {
        return "no jobs\n".to_owned();
    }
    let mut order: Vec<&TaskId> = Vec::new();
    for job in &list.jobs {
        if !order.contains(&&job.task) {
            order.push(&job.task);
        }
    }
    let mut text = String::new();
    for task in order {
        match tasks.iter().find(|t| &t.id == task) {
            Some(view) => {
                let _ = writeln!(text, "{}", output::task_line(view));
            }
            None => {
                let _ = writeln!(text, "task {task}");
            }
        }
        let _ = writeln!(text, "  {}", output::JOB_HEADER);
        for job in list.jobs.iter().filter(|j| &j.task == task) {
            let _ = writeln!(text, "  {}", output::job_line(job));
        }
    }
    if let Some(next) = list.next_before {
        let _ = writeln!(text, "more: --before {}", next.get());
    }
    text
}

/// `colonyctl logs`.
pub async fn logs(client: &ApiClient, args: LogsArgs, out: Output) -> Result<u8, Failure> {
    let query = StepsQuery {
        attempt: args.attempt,
        after_seq: args.after_seq,
        tail: args.tail,
        kinds: args.kinds,
        limit: args.limit,
    };
    let mut path = job_path(args.job);
    path.push("steps".to_owned());
    let value = client.get(&path, &query_pairs(&query)?).await?;
    print(out, value, |list: StepList| {
        let mut text: String = list
            .steps
            .iter()
            .map(|s| output::step_text(s) + "\n")
            .collect();
        if list.steps.is_empty() {
            text.push_str("no steps\n");
        }
        if let Some(next) = list.next_after_seq {
            text.push_str(&format!("more: --after-seq {next}\n"));
        }
        text
    })
}

/// `colonyctl dispatch`.
pub async fn dispatch(
    client: &ApiClient,
    env: &Environment,
    args: DispatchArgs,
    out: Output,
) -> Result<u8, Failure> {
    env.refuse_inside_job()?;
    let request = dispatch_request(env, args)?;
    crate::client::check_prompt(&request.prompt)?;
    let value = client
        .post(&["api", "v1", "jobs"], &request, REQUEST_TIMEOUT)
        .await?;
    print(out, value, |response: DispatchResponse| {
        output::dispatch_line(&response) + "\n"
    })
}

/// The dispatch request of `colonyctl dispatch`.
pub fn dispatch_request(env: &Environment, args: DispatchArgs) -> Result<DispatchRequest, Failure> {
    let prompt = match (args.prompt, args.prompt_file) {
        (Some(prompt), _) => prompt,
        (None, Some(path)) if path.as_os_str() == "-" => {
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .map_err(|e| Failure::invalid(Some("prompt"), format!("cannot read stdin: {e}")))?;
            text
        }
        (None, Some(path)) => std::fs::read_to_string(&path).map_err(|e| {
            Failure::invalid(
                Some("prompt"),
                format!("cannot read {}: {e}", path.display()),
            )
        })?,
        (None, None) => return Err(Failure::invalid(Some("prompt"), "a prompt is required")),
    };
    let workspace = match args.workspace {
        Some(path) => path,
        None => std::env::current_dir().map_err(|e| {
            Failure::invalid(
                Some("workspace"),
                format!("cannot read the current directory: {e}"),
            )
        })?,
    };
    let workspace = std::path::absolute(&workspace).map_err(|e| {
        Failure::invalid(
            Some("workspace"),
            format!("invalid workspace {}: {e}", workspace.display()),
        )
    })?;
    let Some(path) = workspace.to_str() else {
        return Err(Failure::invalid(
            Some("workspace"),
            format!("the workspace path is not UTF-8: {}", workspace.display()),
        ));
    };
    Ok(DispatchRequest {
        agent: args.agent,
        prompt,
        title: args.title,
        task: args.task,
        task_title: args.task_title,
        dispatcher: env.cli_dispatcher(),
        client_request_id: args.client_request_id,
        workspace: WorkspaceSpec::Directory {
            path: crate::client::local_workspace_form(path),
        },
        requires: Requirements {
            resources: args.resources,
            platform: args.platform,
            labels: args.labels,
        },
        timeout_s: args.timeout_s,
    })
}

/// `colonyctl stop` and `colonyctl cancel`.
pub async fn stop_or_cancel(
    client: &ApiClient,
    env: &Environment,
    args: StopArgs,
    action: &str,
    out: Output,
) -> Result<u8, Failure> {
    let request = StopRequest {
        reason: args.reason,
        by: Some(env.cli_dispatcher()),
    };
    let mut path = job_path(args.job);
    path.push(action.to_owned());
    let value = client.post(&path, &request, REQUEST_TIMEOUT).await?;
    print(out, value, |response: JobActionResponse| {
        output::action_line(&response) + "\n"
    })
}

/// `colonyctl board`: asks the hub for a new one-time board login link and prints it.
pub async fn board_link(client: &ApiClient, out: Output) -> Result<u8, Failure> {
    let value = client
        .post(
            &["api", "v1", "board", "login-links"],
            &serde_json::json!({}),
            REQUEST_TIMEOUT,
        )
        .await?;
    print(
        out,
        value,
        |link: colonyctl_protocol::api::BoardLoginLink| format!("{}\n", link.url),
    )
}

/// `colonyctl wait`: long-polls `POST /api/v1/wait` (at most 280 s per call), continuing
/// with the previous response's `pending`, until the jobs are done or `--timeout` has
/// passed. Prints a [`WaitResponse`] whose `finished` gathers every call's; exits with 9
/// when it timed out with jobs still pending. After a first successful call, or when the
/// connection was lost after the hub took the request, a hub that goes away is waited
/// for (it may be restarting) until the timeout.
pub async fn wait(client: &ApiClient, args: WaitArgs, out: Output) -> Result<u8, Failure> {
    let mode = if args.all {
        WaitMode::All
    } else {
        WaitMode::Any
    };
    let deadline = Instant::now() + args.timeout;
    let mut jobs = args.jobs;
    let mut task = args.task;
    let mut finished: Vec<Value> = Vec::new();
    let mut pending: Vec<JobId> = jobs.clone();
    let mut retry_after_s = None;
    let mut answered = false;
    let mut backoff = Duration::from_secs(1);
    let timed_out = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break true;
        }
        let timeout_s = u32::try_from(remaining.as_secs())
            .unwrap_or(u32::MAX)
            .clamp(1, MAX_WAIT_TIMEOUT_S);
        let request = WaitRequest {
            jobs: jobs.clone(),
            task: task.clone(),
            mode,
            timeout_s,
        };
        let budget = Duration::from_secs(u64::from(timeout_s)) + WAIT_MARGIN;
        let value = match client.post(&["api", "v1", "wait"], &request, budget).await {
            Ok(value) => value,
            // A hub that answered once, or that took the request and then went away,
            // may be restarting; one that cannot be reached at all is not running.
            Err(failure) if (answered || failure.connection_lost) && is_transient(&failure) => {
                tracing::warn!("{failure}; retrying");
                tokio::time::sleep(backoff.min(remaining)).await;
                backoff = (backoff * 2).min(MAX_WAIT_BACKOFF);
                continue;
            }
            Err(failure) => return Err(failure),
        };
        answered = true;
        backoff = Duration::from_secs(1);
        let response: WaitResponse = decode(value.clone())?;
        if let Some(Value::Array(items)) = value.get("finished") {
            finished.extend(items.iter().cloned());
        }
        pending = response.pending;
        retry_after_s = response.retry_after_s;
        let done = pending.is_empty() || (mode == WaitMode::Any && !finished.is_empty());
        if done {
            break false;
        }
        // Continue with the pending ids, never with the task again (api §3.4).
        jobs = pending.clone();
        task = None;
        if let Some(seconds) = response.retry_after_s.filter(|s| *s > 0) {
            let pause = Duration::from_secs(u64::from(seconds));
            tokio::time::sleep(pause.min(deadline.saturating_duration_since(Instant::now()))).await;
        }
    };
    let timed_out = timed_out && !pending.is_empty();
    let result = json!({
        "finished": finished,
        "pending": pending,
        "timedOut": timed_out,
        "retryAfterS": if pending.is_empty() { None } else { retry_after_s },
    });
    if out.json {
        out.print_json(&result);
    } else {
        let finished: Vec<JobView> = decode(Value::Array(finished))?;
        for job in &finished {
            println!("{}", output::job_line(job));
        }
        if !pending.is_empty() {
            let ids: Vec<String> = pending.iter().map(ToString::to_string).collect();
            let why = if timed_out { "timed out; " } else { "" };
            println!("{why}still pending: {}", ids.join(" "));
        } else if finished.is_empty() {
            println!("nothing to wait for");
        }
    }
    Ok(if timed_out { EXIT_WAIT_TIMED_OUT } else { 0 })
}

fn is_transient(failure: &Failure) -> bool {
    matches!(
        failure.error.detail,
        ErrorDetail::HubUnreachable | ErrorDetail::Unavailable
    )
}

fn job_path(job: JobId) -> Vec<String> {
    vec![
        "api".to_owned(),
        "v1".to_owned(),
        "jobs".to_owned(),
        job.get().to_string(),
    ]
}

/// Prints `value` as it is with `--json`, otherwise decodes it and prints `text`.
fn print<T: serde::de::DeserializeOwned>(
    out: Output,
    value: Value,
    text: impl FnOnce(T) -> String,
) -> Result<u8, Failure> {
    if out.json {
        out.print_json(&value);
    } else {
        print!("{}", text(decode(value)?));
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    /// Reads one HTTP request (headers and a body of `Content-Length` bytes).
    async fn read_request(stream: &mut tokio::net::TcpStream) {
        let mut data = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let Ok(n) = stream.read(&mut buf).await else {
                return;
            };
            if n == 0 {
                return;
            }
            data.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&data);
            if let Some(end) = text.find("\r\n\r\n") {
                let length = text[..end]
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .and_then(|v| v.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                if data.len() >= end + 4 + length {
                    return;
                }
            }
        }
    }

    /// A hub that takes the first wait and goes away (a restart), then answers: the
    /// wait goes on, also when the very first call was the one interrupted.
    #[tokio::test]
    async fn wait_survives_a_hub_restart_during_its_first_call() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let addr = listener.local_addr().unwrap_or_else(|e| panic!("{e}"));
        let server = tokio::spawn(async move {
            // The first request is read, then the connection drops without an answer.
            let (mut first, _) = listener.accept().await.unwrap_or_else(|e| panic!("{e}"));
            read_request(&mut first).await;
            drop(first);
            let (mut second, _) = listener.accept().await.unwrap_or_else(|e| panic!("{e}"));
            read_request(&mut second).await;
            let body = r#"{"finished":[],"pending":[],"timedOut":false,"retryAfterS":null}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = second.write_all(response.as_bytes()).await;
        });
        let client = ApiClient::new(
            url::Url::parse(&format!("http://{addr}")).unwrap_or_else(|e| panic!("{e}")),
            "token",
        )
        .unwrap_or_else(|e| panic!("{}", e.error.message));
        let args = WaitArgs {
            jobs: vec![JobId::new(1)],
            task: None,
            any: false,
            all: false,
            timeout: Duration::from_secs(20),
        };
        let code = wait(&client, args, Output { json: true }).await;
        assert!(
            matches!(code, Ok(0)),
            "{:?}",
            code.err().map(|f| f.error.message)
        );
        server.await.unwrap_or_else(|e| panic!("{e}"));
    }

    /// Nothing listening is no restart: the first call fails at once.
    #[tokio::test]
    async fn wait_fails_at_once_without_a_hub() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .map(|a| a.port())
            .unwrap_or_else(|e| panic!("{e}"));
        let client = ApiClient::new(
            url::Url::parse(&format!("http://127.0.0.1:{port}")).unwrap_or_else(|e| panic!("{e}")),
            "token",
        )
        .unwrap_or_else(|e| panic!("{}", e.error.message));
        let args = WaitArgs {
            jobs: vec![JobId::new(1)],
            task: None,
            any: false,
            all: false,
            timeout: Duration::from_secs(20),
        };
        let started = Instant::now();
        let failure = wait(&client, args, Output { json: true })
            .await
            .err()
            .unwrap_or_else(|| panic!("the wait succeeded"));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!failure.connection_lost);
        assert!(failure.error.message.contains("cannot connect"));
    }
}
