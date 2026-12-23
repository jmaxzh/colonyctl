//! A small client of the hub's HTTP API for the end-to-end tests.

use std::time::Duration;

use serde_json::{Value, json};

use crate::{TestResult, WAIT};

/// A client of the hub's HTTP API with the API token. Redirects are not followed.
#[derive(Debug, Clone)]
pub struct Api {
    base: String,
    token: String,
    client: reqwest::Client,
}

impl Api {
    /// A client of the API at `base` (`http://127.0.0.1:<port>`) with `token`.
    pub fn new(base: String, token: String) -> Self {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Self {
            base,
            token,
            client,
        }
    }

    /// The API's base URL.
    pub fn base(&self) -> &str {
        &self.base
    }

    /// `base` + `path`.
    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// `GET path` with the token; fails unless the answer is a success.
    pub async fn get(&self, path: &str) -> TestResult<Value> {
        let response = self
            .client
            .get(self.url(path))
            .bearer_auth(&self.token)
            .send()
            .await?;
        let status = response.status();
        let text = response.text().await?;
        if !status.is_success() {
            return Err(format!("GET {path}: {status} {text}").into());
        }
        Ok(serde_json::from_str(&text)?)
    }

    /// `POST path` with a JSON body and the token; the status and the body as JSON (or
    /// as a JSON string when it is not JSON).
    pub async fn post(&self, path: &str, body: &Value) -> TestResult<(u16, Value)> {
        let response = self
            .client
            .post(self.url(path))
            .bearer_auth(&self.token)
            .json(body)
            .send()
            .await?;
        let status = response.status().as_u16();
        let text = response.text().await?;
        let value = serde_json::from_str(&text).unwrap_or(Value::String(text));
        Ok((status, value))
    }

    /// Dispatches `agent` with `prompt` in the directory `workspace` (CLI dispatcher)
    /// and returns the new job's id. `extra` fields are added to the request.
    ///
    /// Like the CLI and the MCP server, it sends an existing directory in its resolved
    /// plain form, the form nodes report their roots in: the system's temporary directory
    /// may be spelled with an 8.3 short name (Windows) or through a symbolic link (macOS).
    pub async fn dispatch(
        &self,
        agent: &str,
        prompt: &str,
        workspace: &std::path::Path,
        extra: Value,
    ) -> TestResult<u64> {
        let workspace = match std::fs::canonicalize(workspace) {
            Ok(resolved) => colonyctl_platform::paths::plain(&resolved),
            Err(_) => workspace.to_path_buf(),
        };
        let mut body = json!({
            "agent": agent,
            "prompt": prompt,
            "dispatcher": {"kind": "cli", "sessionId": null, "turnId": null},
            "workspace": {"kind": "directory", "path": workspace},
        });
        if let (Some(target), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
            for (key, value) in extra {
                target.insert(key.clone(), value.clone());
            }
        }
        let (status, answer) = self.post("/api/v1/jobs", &body).await?;
        if status != 201 {
            return Err(format!("dispatch: {status} {answer}").into());
        }
        answer["job"]
            .as_u64()
            .ok_or_else(|| format!("dispatch: no job id in {answer}").into())
    }

    /// `GET /api/v1/jobs/{job}`.
    pub async fn job(&self, job: u64) -> TestResult<Value> {
        self.get(&format!("/api/v1/jobs/{job}")).await
    }

    /// Waits up to [`WAIT`] until the job's view satisfies `check`, and returns it.
    pub async fn job_until(&self, job: u64, check: impl Fn(&Value) -> bool) -> TestResult<Value> {
        self.job_until_within(job, WAIT, check).await
    }

    /// Like [`Api::job_until`] with another timeout. Errors while the hub restarts are
    /// retried.
    pub async fn job_until_within(
        &self,
        job: u64,
        timeout: Duration,
        check: impl Fn(&Value) -> bool,
    ) -> TestResult<Value> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut last = Value::Null;
        loop {
            if let Ok(view) = self.job(job).await {
                if check(&view) {
                    return Ok(view);
                }
                last = view;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!("job {job} did not reach the expected state: {last}").into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Waits until the job finished and returns its view.
    pub async fn finished(&self, job: u64) -> TestResult<Value> {
        self.job_until(job, |view| view["state"] == "finished")
            .await
    }

    /// All steps of the job's latest attempt, in order.
    pub async fn steps(&self, job: u64) -> TestResult<Vec<Value>> {
        let mut steps = Vec::new();
        let mut after = 0_u64;
        loop {
            let page = self
                .get(&format!(
                    "/api/v1/jobs/{job}/steps?afterSeq={after}&limit=1000"
                ))
                .await?;
            let items = page["steps"].as_array().cloned().unwrap_or_default();
            steps.extend(items);
            match page["nextAfterSeq"].as_u64() {
                Some(next) if next > after => after = next,
                _ => return Ok(steps),
            }
        }
    }
}
