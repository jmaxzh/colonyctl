//! The commands that call the API: `status`, `logs`, `dispatch`, `wait`, `stop`,
//! `cancel` (`docs/api.md` §8, which maps them to MCP tools and routes).

use std::io::Read as _;
use std::time::Duration;

use qarig_protocol::api::EXIT_WAIT_TIMED_OUT;
use qarig_protocol::api::ErrorDetail;
use qarig_protocol::api::{
    AgentView, AttentionView, ContinueRequest, DispatchRequest, DispatchResponse,
    JobActionResponse, JobList, JobReport, JobView, ListJobsQuery, ListTasksQuery,
    MAX_WAIT_TIMEOUT_S, MessageView, NodeView, ReviewCheckRequest, RunRequest, SendMessageRequest,
    StepList, StepsQuery, StopRequest, TaskList, TaskReport, WaitMode, WaitRequest, WaitResponse,
};
use qarig_protocol::domain::{MessageState, Requirements, Verdict, WorkspaceSpec};
use qarig_protocol::ids::{JobId, TaskId};
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::cli::{
    AnswerArgs, ContinueArgs, DispatchArgs, LogsArgs, MessageArgs, ReportArgs, ReviewArgs,
    RunCommandArgs, StatusArgs, StopArgs, WaitArgs,
};
use crate::client::{
    ApiClient, MESSAGE_TIMEOUT, REQUEST_TIMEOUT, WAIT_MARGIN, decode, query_pairs,
};
use crate::failure::Failure;
use crate::identity::Environment;
use crate::output::{self, Output};
use crate::reports;
use crate::upload::{self, Code};

/// The longest pause between retries of a wait after the hub went away.
const MAX_WAIT_BACKOFF: Duration = Duration::from_secs(30);

/// `qarig status`.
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

fn jobs_by_task(list: &JobList, tasks: &[qarig_protocol::api::TaskView]) -> String {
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

/// `qarig logs`.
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

/// `qarig dispatch`.
pub async fn dispatch(
    client: &ApiClient,
    env: &Environment,
    args: DispatchArgs,
    out: Output,
) -> Result<u8, Failure> {
    env.refuse_inside_job()?;
    let (local, files) = (args.local.clone(), args.files.clone());
    let mut request = dispatch_request(env, args)?;
    crate::client::check_prompt(&request.prompt)?;
    request.files = upload::files(client, &files).await?;
    match local_code(client, local).await? {
        Some(Code::Sent(code)) => request.local = Some(code),
        Some(Code::Pushed(commit)) => {
            if let WorkspaceSpec::GitWorktree { git_ref, .. } = &mut request.workspace {
                *git_ref = Some(commit);
            }
        }
        None => {}
    }
    let value = client
        .post(&["api", "v1", "jobs"], &request, REQUEST_TIMEOUT)
        .await?;
    let sent = output::sent_along(request.local.as_ref(), &request.files);
    print(out, value, |response: DispatchResponse| {
        output::dispatch_line(&response) + "\n" + &sent
    })
}

/// Sends the code of the directory `--local` names, if it was given.
async fn local_code(
    client: &ApiClient,
    dir: Option<std::path::PathBuf>,
) -> Result<Option<Code>, Failure> {
    match dir {
        Some(dir) => upload::code(client, &dir).await.map(Some),
        None => Ok(None),
    }
}

/// The dispatch request of `qarig dispatch`, without the code and files that go along.
pub fn dispatch_request(env: &Environment, args: DispatchArgs) -> Result<DispatchRequest, Failure> {
    let prompt = read_prompt(args.prompt, args.prompt_file)?;
    let workspace = match args.repo {
        Some(repo) => WorkspaceSpec::of_repo(repo, args.git_ref, args.no_worktree)
            .ok_or_else(|| Failure::invalid(Some("ref"), "--ref does not go with --no-worktree"))?,
        None => directory_workspace(args.workspace)?,
    };
    Ok(DispatchRequest {
        agent: args.agent,
        prompt,
        title: args.title,
        task: args.task,
        task_title: args.task_title,
        dispatcher: env.cli_dispatcher(),
        client_request_id: args.client_request_id,
        workspace,
        node: args.node,
        requires: Requirements {
            resources: args.resources,
            platform: args.platform,
            labels: args.labels,
        },
        timeout_s: args.timeout_s,
        checks: args.checks,
        model: args.model,
        effort: args.effort,
        local: None,
        files: Vec::new(),
    })
}

/// The prompt given, or the content of the file (`-`: stdin).
fn read_prompt(
    prompt: Option<String>,
    file: Option<std::path::PathBuf>,
) -> Result<String, Failure> {
    match (prompt, file) {
        (Some(prompt), _) => Ok(prompt),
        (None, Some(path)) if path.as_os_str() == "-" => read_stdin("prompt"),
        (None, Some(path)) => std::fs::read_to_string(&path).map_err(|e| {
            Failure::invalid(
                Some("prompt"),
                format!("cannot read {}: {e}", path.display()),
            )
        }),
        (None, None) => Err(Failure::invalid(Some("prompt"), "a prompt is required")),
    }
}

fn read_stdin(what: &str) -> Result<String, Failure> {
    let mut text = String::new();
    std::io::stdin()
        .read_to_string(&mut text)
        .map_err(|e| Failure::invalid(Some(what), format!("cannot read stdin: {e}")))?;
    Ok(text)
}

/// The directory workspace at `path`, or at the current directory.
fn directory_workspace(path: Option<std::path::PathBuf>) -> Result<WorkspaceSpec, Failure> {
    let workspace = match path {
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
    Ok(WorkspaceSpec::Directory {
        path: crate::client::local_workspace_form(path),
    })
}

/// `qarig stop` and `qarig cancel`.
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

/// `qarig report`.
pub async fn report(client: &ApiClient, args: ReportArgs, out: Output) -> Result<u8, Failure> {
    let (value, of_task) = match (args.job, &args.task) {
        (Some(job), _) => {
            let mut path = job_path(job);
            path.push("report".to_owned());
            (client.get(&path, &[]).await?, false)
        }
        (None, Some(task)) => {
            let path = ["api", "v1", "tasks", task.as_str(), "report"];
            (client.get(&path, &[]).await?, true)
        }
        (None, None) => return Err(Failure::invalid(Some("job"), "give a job or a task")),
    };
    let report = if of_task {
        decode::<TaskReport>(value.clone())?
    } else {
        let job: JobReport = decode(value.clone())?;
        TaskReport {
            task: job.task.clone(),
            title: Some(job.title.clone()),
            latest_commit: job.commit.clone(),
            jobs: vec![job],
        }
    };
    let Some(dir) = args.out else {
        return print(out, value, |_: Value| {
            if report.jobs.iter().all(|job| job.checks.is_empty()) {
                return "no checks\n".to_owned();
            }
            report.jobs.iter().map(reports::text).collect()
        });
    };
    let checks = report.jobs.iter().flat_map(|job| &job.checks);
    let (fetched, missing) =
        reports::fetch(client, checks, &dir.join("evidence"), u64::MAX).await?;
    let files = fetched
        .iter()
        .filter_map(|(sha256, path)| {
            Some((*sha256, format!("evidence/{}", path.file_name()?.to_str()?)))
        })
        .collect();
    let text = if of_task {
        reports::task_markdown(&report, &files)
    } else {
        report
            .jobs
            .iter()
            .map(|job| reports::markdown(job, &files))
            .collect()
    };
    let path = dir.join("report.md");
    std::fs::write(&path, text)
        .map_err(|e| Failure::internal(format!("cannot write {}: {e}", path.display())))?;
    if out.json {
        out.print_json(&json!({ "report": path, "files": fetched.len(), "filesMissing": missing }));
    } else {
        println!("{} ({} files)", path.display(), fetched.len());
        if missing > 0 {
            eprintln!("{missing} files could not be fetched");
        }
    }
    Ok(0)
}

/// `qarig review`.
pub async fn review(
    client: &ApiClient,
    env: &Environment,
    args: ReviewArgs,
    out: Output,
) -> Result<u8, Failure> {
    let request = ReviewCheckRequest {
        status: args.status,
        reason: args.reason,
        by: Some(env.cli_dispatcher()),
    };
    let mut path = job_path(args.job);
    path.extend([
        "checks".to_owned(),
        args.check.to_string(),
        "review".to_owned(),
    ]);
    let value = client.post(&path, &request, REQUEST_TIMEOUT).await?;
    print(out, value, |report: JobReport| reports::text(&report))
}

/// `qarig answer`: to the question given, or the one the agent waits with now.
pub async fn answer(
    client: &ApiClient,
    env: &Environment,
    args: AnswerArgs,
    out: Output,
) -> Result<u8, Failure> {
    let question = match args.question {
        Some(question) => question,
        None => {
            let job: JobView = decode(client.get(&job_path(args.job), &[]).await?)?;
            job.question.map(|q| q.question).ok_or_else(|| {
                Failure::invalid(None, format!("the agent of job {} asks nothing", args.job))
            })?
        }
    };
    send(client, env, args.job, args.text, Some(question), out).await
}

/// `qarig message`.
pub async fn message(
    client: &ApiClient,
    env: &Environment,
    args: MessageArgs,
    out: Output,
) -> Result<u8, Failure> {
    send(client, env, args.job, args.text, None, out).await
}

/// Sends a message to a job's agent. Exits with 1 when it did not arrive.
async fn send(
    client: &ApiClient,
    env: &Environment,
    job: JobId,
    text: String,
    question: Option<u32>,
    out: Output,
) -> Result<u8, Failure> {
    let request = SendMessageRequest {
        text: if text == "-" {
            read_stdin("text")?
        } else {
            text
        },
        question,
        client_request_id: None,
        by: Some(env.cli_dispatcher()),
    };
    let mut path = job_path(job);
    path.push("messages".to_owned());
    let value = client.post(&path, &request, MESSAGE_TIMEOUT).await?;
    let sent: MessageView = decode(value.clone())?;
    print(out, value, |sent: MessageView| {
        let detail = sent.detail.map(|d| format!(": {d}")).unwrap_or_default();
        let said = match sent.state {
            MessageState::Delivered => "the agent has the message",
            MessageState::Failed => "the message did not reach the agent",
            MessageState::Unknown => "whether the message reached the agent is not known",
            MessageState::Received => "the message is on the node, the agent has not read it yet",
            MessageState::Sent => "the message is on its way",
        };
        format!("{said}{detail}\n")
    })?;
    Ok(u8::from(matches!(
        sent.state,
        MessageState::Failed | MessageState::Unknown
    )))
}

/// `qarig continue`.
pub async fn continue_job(
    client: &ApiClient,
    env: &Environment,
    args: ContinueArgs,
    out: Output,
) -> Result<u8, Failure> {
    let prompt = read_prompt(args.prompt, args.prompt_file)?;
    crate::client::check_prompt(&prompt)?;
    let files = upload::files(client, &args.files).await?;
    let (git_ref, local) = match local_code(client, args.local).await? {
        Some(Code::Sent(code)) => (None, Some(code)),
        Some(Code::Pushed(commit)) => (Some(commit), None),
        None => (args.git_ref, None),
    };
    let request = ContinueRequest {
        prompt,
        git_ref,
        only_unfinished: args.only.is_some(),
        new_session: args.fresh,
        agent: args.agent,
        model: args.model,
        effort: args.effort,
        title: args.title,
        timeout_s: args.timeout_s,
        client_request_id: args.client_request_id,
        dispatcher: env.cli_dispatcher(),
        local,
        files,
    };
    let mut path = job_path(args.job);
    path.push("continue".to_owned());
    let value = client.post(&path, &request, REQUEST_TIMEOUT).await?;
    let sent = output::sent_along(request.local.as_ref(), &request.files);
    print(out, value, |response: DispatchResponse| {
        output::dispatch_line(&response) + "\n" + &sent
    })
}

/// `qarig run`: a command on a machine, its output and its exit code. The connection may drop
/// meanwhile: the command goes on, and `qarig status <job>` has the result.
pub async fn run(
    client: &ApiClient,
    env: &Environment,
    args: RunCommandArgs,
    out: Output,
) -> Result<u8, Failure> {
    let workspace = match (args.repo, args.workspace) {
        (Some(repo), _) => {
            let own = args.git_ref.is_none();
            WorkspaceSpec::of_repo(repo, args.git_ref, own)
                .ok_or_else(|| Failure::invalid(Some("ref"), "--ref cannot be used here"))?
        }
        (None, Some(path)) => WorkspaceSpec::Directory { path },
        (None, None) => {
            return Err(Failure::invalid(
                Some("workspace"),
                "give --workspace or --repo",
            ));
        }
    };
    let request = RunRequest {
        command: args.command,
        node: args.node,
        workspace,
        title: args.title,
        task: args.task,
        resources: args.resources,
        timeout_s: args.timeout_s,
        client_request_id: None,
        dispatcher: env.cli_dispatcher(),
    };
    let value = client
        .post(&["api", "v1", "commands"], &request, REQUEST_TIMEOUT)
        .await?;
    if args.detach {
        return print(out, value, |response: DispatchResponse| {
            output::dispatch_line(&response) + "\n"
        });
    }
    let job = decode::<DispatchResponse>(value)?.job;
    let view = loop {
        if let Some(view) = ended(client, job, MAX_WAIT_TIMEOUT_S).await? {
            break view;
        }
    };
    let finished: JobView = decode(view.clone())?;
    if out.json {
        out.print_json(&view);
    } else if let Some(message) = &finished.untrusted.final_message {
        println!("{message}");
    } else {
        println!("{}", output::job_line(&finished));
        if let Some(error) = &finished.untrusted.error {
            println!("  {error}");
        }
    }
    Ok(command_exit_code(&finished))
}

/// Waits at most `timeout_s` for a job's end: its view, if it ended.
pub(crate) async fn ended(
    client: &ApiClient,
    job: JobId,
    timeout_s: u32,
) -> Result<Option<Value>, Failure> {
    let request = WaitRequest {
        jobs: vec![job],
        task: None,
        mode: WaitMode::Any,
        attention: None,
        timeout_s,
    };
    let budget = Duration::from_secs(u64::from(timeout_s)) + WAIT_MARGIN;
    let answer = client
        .post(&["api", "v1", "wait"], &request, budget)
        .await?;
    Ok(answer["finished"].get(0).cloned())
}

/// The exit code of a command's job: the command's own, 1 when it has none that fits.
fn command_exit_code(job: &JobView) -> u8 {
    if job.verdict == Some(Verdict::Passed) {
        return 0;
    }
    let summary = job.untrusted.verdict_summary.as_deref().unwrap_or_default();
    summary
        .strip_prefix("exit code ")
        .and_then(|code| code.parse::<u8>().ok())
        .filter(|code| *code != 0)
        .unwrap_or(1)
}

/// `qarig board`: asks the hub for a new one-time board login link and prints it.
pub async fn board_link(client: &ApiClient, out: Output) -> Result<u8, Failure> {
    let value = client
        .post(
            &["api", "v1", "board", "login-links"],
            &serde_json::json!({}),
            REQUEST_TIMEOUT,
        )
        .await?;
    print(out, value, |link: qarig_protocol::api::BoardLoginLink| {
        format!("{}\n", link.url)
    })
}

/// `qarig wait`: long-polls `POST /api/v1/wait` (at most 280 s per call), continuing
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
    let mut attention: Vec<Value> = Vec::new();
    let mut cursor = args.attention;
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
            attention: cursor,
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
        // Something new: the hub's cursor is ahead of the one it was given.
        let needed = cursor.is_some_and(|cursor| response.attention_cursor > cursor);
        if cursor.is_some() {
            cursor = Some(response.attention_cursor);
            attention = match value.get("attention") {
                Some(Value::Array(items)) => items.clone(),
                _ => Vec::new(),
            };
        }
        let done = needed || pending.is_empty() || (mode == WaitMode::Any && !finished.is_empty());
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
        "attention": attention,
        "attentionCursor": cursor.unwrap_or(0),
    });
    if out.json {
        out.print_json(&result);
    } else {
        let finished: Vec<JobView> = decode(Value::Array(finished))?;
        for job in &finished {
            println!("{}", output::job_line(job));
        }
        let attention: Vec<AttentionView> = decode(Value::Array(attention))?;
        for item in &attention {
            println!("{}", output::attention_line(item));
        }
        if let Some(cursor) = cursor.filter(|_| !attention.is_empty()) {
            println!("to go on waiting: --attention={cursor}");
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

/// Whether the hub may only be restarting.
pub fn is_transient(failure: &Failure) -> bool {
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
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::client::fake;

    /// A hub that takes the first wait and goes away (a restart), then answers: the
    /// wait goes on, also when the very first call was the one interrupted.
    #[tokio::test]
    async fn wait_survives_a_hub_restart_during_its_first_call() {
        let waits = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&waits);
        let api = fake::start(move |request, _| {
            if request.starts_with("get /api/v1/health") {
                return Some(fake::health_with_proof(request, fake::TOKEN));
            }
            // The first wait is read, then the connection drops without an answer.
            (seen.fetch_add(1, Ordering::SeqCst) > 0).then(|| {
                fake::json(
                    200,
                    r#"{"finished":[],"pending":[],"timedOut":false,"retryAfterS":null}"#,
                )
            })
        })
        .await;
        let client = ApiClient::new(api.url.clone(), fake::TOKEN)
            .unwrap_or_else(|e| panic!("{}", e.error.message));
        let args = WaitArgs {
            jobs: vec![JobId::new(1)],
            task: None,
            any: false,
            all: false,
            attention: None,
            timeout: Duration::from_secs(20),
        };
        let code = wait(&client, args, Output { json: true }).await;
        assert!(
            matches!(code, Ok(0)),
            "{:?}",
            code.err().map(|f| f.error.message)
        );
        assert_eq!(waits.load(Ordering::SeqCst), 2);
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
            attention: None,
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
