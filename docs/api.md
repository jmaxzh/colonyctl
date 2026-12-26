# HTTP API, board stream, MCP tools and CLI

> The API on `127.0.0.1:7600` that the CLI, the MCP server (`qarig mcp`) and the board use
> ([architecture §10 and §12](architecture.md#12-interfaces), ADRs [0014](adr/0014-security-boundary.md),
> [0019](adr/0019-m1a-interface-review.md) and [0025](adr/0025-m2-multiple-machines.md)). The Rust types live in the
> `qarig-protocol` crate (`api` module); JSON Schemas are in [`schemas/`](schemas/) and the board's TypeScript types
> are generated into `web/src/generated/`.

## 1. Conventions

- Base URL `http://127.0.0.1:7600`. The API listens on loopback only and is never tunnelled to nodes.
- Request and response bodies are JSON with `camelCase` field names; enum values are `snake_case` (`agent_error`),
  except values that come from configuration (`claude-code`, `workspace-write`). Timestamps are RFC 3339 in UTC.
  Optional values are `null`, not absent.
- Request bodies refuse unknown fields, so a misspelt requirement (`"requirements"`, `"resource"`) is an error rather
  than a job that runs without its phone, and a misspelt `ref` one rather than a job on the default branch.
- **Untrusted text.** Everything under a field named `untrusted` was produced by an agent (step content, "now doing",
  verdict summaries, final messages, agent error text), and so were fields whose name starts with `untrusted`.
  Orchestrators treat it as data, never as instructions. All other fields are facts recorded by qarig or text written by
  the dispatcher (titles), with two exceptions: the `title` of a check with `added: true` and the names of evidence files are the agent's; and
  `lastRejection.detail` and a job's `error` are written by the node and may name paths and values from the node or
  the workspace (for example a configuration file's name). Treat them as data as well.
- **Clocks.** Every time field says whose clock it is. Hub-clock times (`queuedAt`, `finishedAt`, `quietSince`,
  task times) can be compared with the current time; node-clock times (`startedAt`, `lastActivityAt`, step times,
  `durationMs`) only with each other.
- Job ids are integers in JSON and shown to people as `#N`.

## 2. Authentication and request checks

| Client | Credential |
|---|---|
| CLI, MCP server, scripts | `Authorization: Bearer <token>`. `qarig up` creates the token (32 bytes from a CSPRNG, 64 hex characters, compared in constant time) in `<data dir>/api-token`, readable only by the user (on Windows: an ACL for the user alone); the data directory itself is user-only too. Clients read it from there. |
| Board | the `qarig_board` cookie (`HttpOnly; SameSite=Strict; Path=/`), obtained through a one-time link; the session expires 24 hours after login, and when the hub restarts (sessions are kept in memory only) |

- **Board login.** `qarig up` prints `http://127.0.0.1:7600/board/login?code=<one-time code>`; `qarig board`
  (`POST /api/v1/board/login-links`, API token only) prints a new one at any time. The code is random,
  single-use and valid for 10 minutes. An invalid, used or expired code gets a short page saying to run
  `qarig board`. `GET /board/login` exchanges it for a new session cookie and redirects to `/`
  (the code leaves the address bar and history). The cookie authorises the `GET` routes, `GET /api/v1/events`, and
  `stop`/`cancel`; it never authorises dispatch.
- **Host allow-list** (against DNS rebinding): the `Host` header must be `127.0.0.1:<port>` or `localhost:<port>`;
  anything else gets `403 forbidden`.
- **Origin check** (against cross-site requests): if a request carries `Origin`, it must be `http://127.0.0.1:<port>`
  or `http://localhost:<port>`. Requests authenticated by the cookie that change state must carry a matching `Origin`.
- `GET /api/v1/health` needs no credential. With `?challenge=` it also proves that it is the hub (below).
- The board is served with `Content-Security-Policy: default-src 'self'; img-src 'self' data:; connect-src 'self';
  frame-ancestors 'none'` and `X-Frame-Options: DENY`, so no other page can frame it;
  it renders Markdown with `react-markdown` and images as links.

**What the token protects, and what it does not.** The token keeps out other users of the machine, other machines and
web pages. It does not keep out processes of the same user: every agent that runs on the hub's machine (the built-in
node of `qarig up` runs agents as the logged-in user) can read `api-token` and call every route, also when it is
sandboxed for writing only. Likewise, browsers send the `qarig_board` cookie to every port on `127.0.0.1` and
`localhost` (cookies are not separated by port), so a server a job starts on the machine receives it; such a process
could read the token anyway, so for processes of the same user the cookie adds no new exposure. A server of **another
system user** on `127.0.0.1` receives the cookie too, when your browser opens one of its pages: on shared machines it
can then read jobs and stop or cancel them until the session ends (24 hours after login, or when the hub restarts). This
is a known gap; the cookie is kept as it is ([ADR 0022](adr/0022-m1a-review-decisions.md)). To keep agents away from
the API, do not give agents on the hub's machine `full-access`, or run the hub as a separate system user
(architecture §10, §16).

**Clients check the hub before they send the token** ([ADR 0022](adr/0022-m1a-review-decisions.md),
[ADR 0024](adr/0024-m1b-hub-hardening.md)). While the hub is not running (before `up`, after it stopped), another
program, possibly of another system user, can listen on `127.0.0.1:<api_port>`. So before every request that carries
the token (every CLI command, every MCP tool call, each of `wait`'s repeated calls, `doctor`, `qarig board`), the
CLI and the MCP server send a fresh random challenge to the health endpoint and send the token only when the answer
proves that what listens holds the same token:

- `GET /api/v1/health?challenge=<64 lowercase hex>` (32 bytes from a CSPRNG) answers
  `{"status": "ok", "proof": "<64 hex>"}` with
  `proof = HMAC-SHA256(key = the 32 bytes the API token's 64 hex characters encode,
  msg = "qarig api hub proof v1" || 0x00 || the 32 challenge bytes)`. A `challenge` that is not 64 lowercase hex
  characters is `400 invalid_request` (`field: "challenge"`); without `challenge` the answer is `{"status": "ok"}`.
- The client compares the proof in constant time. A missing or wrong proof (an older hub, another program, an error
  page) means the token is not sent and the command fails with the local code `hub_unverified` (exit code 8, §4, §8).
  The client follows no redirect, on the health check or any other request: the API never redirects them, and a
  program on the API port could otherwise pass the check by redirecting the challenge to another hub that holds the
  same token, then receive the token itself. A redirect is an answer without a proof.
- Checking before every request, not once per process, also covers a hub that restarts while a long `wait` or an MCP
  server runs. It costs one more loopback request per request.

If the token may have leaked (for example a client of M1a sent it to such a program), stop the hub, delete `api-token`
in the data directory and start the hub again; `qarig up` creates a new token.

**Test vector** (also in `crates/qarig-protocol/tests/auth_vector.rs`, computed independently with Python's `hmac`):

| Input or output | Value |
|---|---|
| API token | `000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f` |
| challenge | 32 × `0x42`: `4242424242424242424242424242424242424242424242424242424242424242` |
| MAC input (55 bytes) | `"qarig api hub proof v1"`, `0x00`, the 32 challenge bytes |
| proof | `9978b4691093218092923c3308bed25f5dbfe5db93d6beb6eb7ee123dce56103` |

## 3. Routes

| Method | Path | Request | Response | Errors |
|---|---|---|---|---|
| `GET` | `/api/v1/health` | query `challenge` (optional, §2) | `200 {"status": "ok"}`, with `proof` when `challenge` is given | `invalid_request` |
| `GET` | `/api/v1/agents` | | `AgentView[]` | |
| `GET` | `/api/v1/nodes` | | `NodeView[]` | |
| `POST` | `/api/v1/nodes` | `AddNodeRequest` (API token only) | `201 AddNodeResponse` | `invalid_request`, `conflict` (the name is in use), `forbidden` |
| `POST` | `/api/v1/nodes/{name}/drain` | `NodeActionRequest` (API token only) | `NodeActionResponse` | `not_found`, `forbidden` |
| `POST` | `/api/v1/nodes/{name}/resume` | `NodeActionRequest` (API token only) | `NodeActionResponse` | `not_found`, `forbidden` |
| `POST` | `/api/v1/nodes/{name}/forget` | `NodeActionRequest` (API token only) | `ForgetNodeResponse` | `not_found`, `invalid_request`, `forbidden` |
| `GET` | `/api/v1/jobs` | query `ListJobsQuery` (`task`, `state`, `limit` ≤ 500, `before`) | `JobList` (newest first, `nextBefore`) | `invalid_request` |
| `POST` | `/api/v1/jobs` | `DispatchRequest` | `201 DispatchResponse`, or `200` when deduplicated | `invalid_request`, `unknown_agent`, `unsatisfiable_requirements`, `task_job_limit`, `job_limit`, `conflict`, `payload_too_large`, `forbidden` |
| `POST` | `/api/v1/commands` | `RunRequest` | `DispatchResponse` | as for a dispatch |
| `GET` | `/api/v1/jobs/{job}` | | `JobView` | `not_found` |
| `GET` | `/api/v1/jobs/{job}/steps` | query `StepsQuery` (`attempt`, `afterSeq`, `tail`, `kinds` comma-separated, `limit` ≤ 1000) | `StepList` (`nextAfterSeq`) | `not_found`, `invalid_request` |
| `POST` | `/api/v1/jobs/{job}/stop` | `StopRequest` | `JobActionResponse` | `not_found` |
| `GET` | `/api/v1/jobs/{job}/report` | – | `JobReport` (§3.5) | `not_found` |
| `GET` | `/api/v1/tasks/{task}/report` | – | `TaskReport` (§3.5) | `not_found` |
| `POST` | `/api/v1/jobs/{job}/checks/{check}/review` | `ReviewCheckRequest` (API token only) | `JobReport` | `not_found`, `invalid_request` |
| `GET` | `/api/v1/files/{sha256}` | `Range` | the file (§3.5) | `not_found` |
| `POST` | `/api/v1/jobs/{job}/cancel` | `StopRequest` | `JobActionResponse` | `not_found`, `conflict` (the job is no longer queued) |
| `GET` | `/api/v1/tasks` | query `ListTasksQuery` (`session`, `before`, `limit` ≤ 500) | `TaskList` (most recent activity first, `nextBefore`) | `invalid_request` |
| `GET` | `/api/v1/tasks/{task}` | | `TaskView` | `not_found` |
| `POST` | `/api/v1/jobs/{job}/messages` | `SendMessageRequest` | `MessageView` (§3.6) | `invalid_request`, `not_found`, `conflict` |
| `POST` | `/api/v1/jobs/{job}/continue` | `ContinueRequest` | `DispatchResponse` (§3.6) | as for a dispatch, `not_found` |
| `GET` | `/api/v1/uploads/{sha256}` | (API token only) | `UploadStatus` (§3.7) | `invalid_request` |
| `PUT` | `/api/v1/uploads/{sha256}` | query `UploadQuery` (`offset`, `size`), the bytes, at most 8 MiB (API token only) | `UploadStatus` (§3.7) | `invalid_request`, `conflict`, `payload_too_large`, `unavailable` |
| `POST` | `/api/v1/wait` | `WaitRequest` | `WaitResponse` | `invalid_request`, `not_found` |
| `GET` | `/api/v1/board` | | `BoardSnapshot` | |
| `GET` | `/api/v1/events` | query `job` (optional) | `text/event-stream` of `BoardEvent` | |
| `POST` | `/api/v1/board/login-links` | `{}` (API token only) | `BoardLoginLink` (`url`) | `forbidden` with the board cookie |
| `GET` | `/board/login` | query `code` | `303` to `/` with the cookie | `401` with a short HTML page |

**Managing nodes.** `AddNodeResponse.token` is a credential and the only copy: the hub keeps the derived key
([protocol §3](protocol.md#3-tokens-and-keys)). `NodeActionRequest` is an empty object, or no body.

- *Add*: 1-64 letters, digits, `.`, `_` or `-`. A name in use is a `conflict`, and so is `local`. A forgotten name can be
  added again and starts afresh, with a new token.
- *Drain*: the node gets no new jobs until *resume*, also after a restart of the hub; its jobs go on. `drain` does not
  wait: a client polls the node until `running`, which counts attempts from the assignment to the end, is 0.
- *Forget*: the node's token stops working and its connection ends. Nothing can arrive from it any more, so its running
  jobs end as `lost`, and queued jobs that no other node can run end as `infra_error` with an error that names it. Its
  jobs and events stay; `GET /api/v1/nodes` and the board leave it out. `local` cannot be forgotten (`invalid_request`).

### 3.1 Dispatch

`DispatchRequest`:

| Field | Meaning |
|---|---|
| `agent` | a named definition (`[agents.<name>]`). Inline definitions are not accepted through the API in v0.1. |
| `prompt` | at most 512 KiB; passed to the agent on stdin |
| `title`, `taskTitle` | shown on the board; `title` defaults to the prompt's first line |
| `task` | the task to join; see §6 for the default |
| `dispatcher` | `{kind, sessionId, turnId}`, see §6 |
| `clientRequestId` | idempotency key, best a UUID (keys are global): a repeated dispatch with the same key and the same request returns the first job (`200`, `deduplicated: true`); the same key with a different request is `409 conflict` |
| `workspace` | `{"kind": "directory", "path": "..."}` (an existing directory on the node, under one of its `workspace_roots`) or `{"kind": "git_worktree", "repo": "<name>", "ref": "..."}` (a new worktree of the repository the nodes register under that name in `node.toml`, `[repos.<name>]`, at `ref`, a branch of the remote, a tag or a commit; without `ref` at the remote's default branch) or `{"kind": "repository", "repo": "<name>"}` (that checkout itself, as it is; for jobs that change nothing). The hub compares the path with the roots the nodes report, which are resolved (no Windows 8.3 short names, symbolic links followed), as text; the CLI and the MCP server therefore send a directory that exists on their own machine in that resolved form. A directory on another machine is sent as given and matches only if it is spelled the way the node reports its root; a repository's name needs no path |
| `node` | the only node that may run the job, by the name it was registered under; the job waits while that node is offline, busy, draining or out of quota. A name that is not registered fails with `unsatisfiable_requirements` |
| `requires` | additive overrides: resources and labels are united with the definition's; platforms must agree |
| `timeoutS` | seconds; `null` uses `[hub] default_timeout_s` |
| `model`, `effort` | instead of the definition's, for this job. Without a `model` in either, the machine takes the newest suitable one when the job starts (`RuntimeView.automaticModel`; [ADR 0031](adr/0031-models-and-fewer-calls.md)). One that no node lists fails with `unsatisfiable_requirements` (`model`), and the message names those there are |
| `local`, `files` | code to test instead of a `ref`, and files the agent gets, uploaded before (§3.7); only with a `git_worktree` workspace |

"The same request" is decided by a hash: `SHA-256("qarig dispatch v1" || 0x00 || canonical JSON of the request
as received)` ([protocol §1.1](protocol.md#11-canonical-json)), without `dispatcher.turnId` (which changes when an
orchestrator retries in a later turn), without `local.bundle` and `local.bundleSize` (git may pack the same commit differently) and without filling in defaults (an omitted field and `null` are the same).
`dispatcher.kind` and `dispatcher.sessionId` are part of it, so another session that reuses a key gets a conflict
rather than someone else's job.

The hub snapshots the definition at dispatch (full instructions text, skill bundle hashes, MCP definitions; secrets
stay `${node:NAME}` references; the definition's own requirements, without the dispatch's overrides) and returns once
the job is queued. Requirements that no node can ever satisfy fail immediately with `unsatisfiable_requirements`,
listing for each missing requirement the nodes that do have it: runtime, resource, platform, label, permission level,
MCP command (against the nodes' `mcpCommands`: an entry that is a command allows it with any arguments, an array entry
only with its argument prefix), workspace (a directory under no node's `workspaceRoots`) and skills (one entry per
skill, value the skill's name, when no node's runtime reports that it runs skills; a node of protocol 1.0 reports no
capabilities, so it never gets a job whose agent has skills), MCP URL (the URL of a streamable HTTP MCP server under
no node's `mcpUrls` prefix, compared after parsing, so `https://mcp.example.com.evil.example` is not under
`https://mcp.example.com/`) and MCP secret (a `${node:NAME}` secret an MCP server refers to that no node's
`mcpSecrets` lists; value the name). Both lists are empty unless the node's owner fills them. Also: the node
the dispatch names (`node`), the registered repository its workspace names (`repo`) and the user's plugins
(`user_plugins`, value the runtime: the agent sets `user_plugins` and no node reports that its owner allows them; a node
of protocol 1.1 reports neither repositories nor plugins). A node that is registered but never connected counts as
having everything except a repository. A dispatch whose
`start_job` frame would exceed 1 MiB (long instructions or prompt) fails with `payload_too_large`.

**Nodes outside the desktop session.** In Windows session 0 (a node started over SSH or as a service) Codex's
sandboxed commands time out, so such a node rejects Codex jobs with `read-only` or `workspace-write` permissions with
`runtime_unavailable` and a detail that says so ("... the node runs in Windows session 0 ...; start the node in the
desktop session"). The hub does not offer the job to that node again until its `node_info` changes (for example after
it was started in the desktop session); with no other node the job finishes as `infra_error` with that error.
`full-access` jobs run without the sandbox and are not refused for this, but the hub gives them only to a node whose
`max_permissions` allows `full-access`: `qarig init` writes `workspace-write`, and `full-access` agents are
advised against on the hub's machine, where they can read the API token (architecture §10). So with the `node.toml`
that `init` writes, a node in session 0 runs no Codex job. The node's Codex runtime also reports the problem as a
warning in `node_info`, and `qarig doctor` shows it.

### 3.1.1 Commands

`RunRequest {command, node, workspace, title, task, resources, timeoutS, clientRequestId, dispatcher}` runs `command`, a program and its
arguments, on `node`, without an agent ([ADR 0033](adr/0033-commands-without-an-agent.md)). It is a job with the agent `command`:
`untrusted.finalMessage` starts with the exit code, followed by the end of the output (at most 32 KiB), and `verdict` is `passed` for exit
code 0. The node's owner must allow it (`[policy] allow_commands`, on the hub's own machine `allow_commands_on_hub` too), otherwise it
fails with `unsatisfiable_requirements` (`commands`). It cannot be continued.

### 3.2 Jobs and outcomes

`JobView.state` is `queued`, `assigned`, `running`, `stopping` or `finished`. `outcome` is non-null exactly when
`state` is `finished`: `completed`, `agent_error`, `infra_error`, `quota_exhausted`, `timeout`, `stopped`, `lost`.
Once set it does not change: when the hub ended a job as `lost` because its node stayed offline and the node later
reports how the attempt really ended, that report appears in `nodeOutcome`, and `outcome` stays `lost` (orchestrators
may already have acted on it).

`verdict` (`passed`, `failed`, `blocked`) is the agent's own structured report and is independent of the outcome: a
failed test is `completed` + `failed`; a crashed agent is `agent_error` with no verdict. `untrusted.finalMessage` is
the latest attempt's last message step (at most 16 KiB, `finalMessageTruncated` when cut): usually the agent's report.

A job whose node rejected it goes back to `queued` (`lastRejection` says which node, why and when). Temporary reasons
(`resource_busy`, `capacity`, `draining`, `disk_full`) wait for that node's next heartbeat (`waitingFor.reason =
rejected`); when the same node rejects the job for such a reason again, the job also waits 15 s before it is offered
to that node again, twice as long after each further rejection in a row, at most 10 minutes, so a node whose disk
stays full or whose device stays busy does not get the job back at every heartbeat. Lasting reasons keep that node
away from the job, and when no node is left the job finishes as `infra_error` with the error `<reason>: <detail>`
([protocol §7.3](protocol.md#73-commands-phases-and-rejections)).

`lastActivityAt` is the node time of the latest step. The hub decides quietness: `quietSince` (hub clock) is set when
a running job has had no activity for `[hub] quiet_after_s`, counting only time while its node is online, and the hub
sends a `job` event when it changes. `waitingFor` explains why a queued job waits (`resource`, `capacity`, `quota`,
`node_offline`, `rejected`, `draining`, `screen_locked`, `logged_out`); for `quota`, `resetsAt` says when the node's quota resets, if known.

`targetNode` is the node the dispatch named. `workingDirectory` is where the latest attempt runs on its node, once the
agent started, and `commit` the commit the node checked out there for a `git_worktree` workspace.

`tokens` is the job's token use: per attempt, the sum of its `authoritative` usage records if it has any, otherwise
its latest cumulative totals; summed over the attempts. Codex jobs get per-request records from the rollout file once
the node uploaded it, shortly after the job finished; jobs of M1a only have cumulative totals unless their node still
has the rollout and reconnects within 14 days of their end.

`usage` says what the latest attempt's counts are made of: `source` is `per_request` when it has authoritative
per-request records, `totals_only` when it has only cumulative totals, `none` when no usage arrived (yet);
`reconciled` is `true` when the per-request records add up to the cumulative totals exactly, class by class (for
Codex, also when the protocol totals lag the rollout by whole records, as a stopped turn leaves them), `false` when
they do not or a record was dropped, and `null` while that was not checked: the attempt has not ended, its records
are still arriving, or it has no per-request records or no totals
([data model §4](data-model.md#4-usage-one-row-per-api-request)). The details are in the database
(`attempts.usage_mismatch_json`).

### 3.3 Stop and cancel

`stop` asks the node to interrupt the agent and end its process tree after the grace period; the job goes to
`stopping`, then `finished` with the outcome the node reports (a job that finishes on its own while the stop is in
flight keeps its own outcome; the request is recorded in `stop`). A job stopped before its node accepted it finishes
as `stopped` without running, once the node is connected and confirms it never accepted it; if the node stays offline
beyond `lost_after_s`, the job finishes as `lost` instead (the node may have accepted and run it meanwhile). `cancel` applies to queued jobs only and finishes them as `stopped` without running.
Both return `changed: false` when there was nothing to do. `StopRequest.by` names who asks; the CLI and the MCP server
fill it in like a dispatcher (§6), the board's requests are recorded as `board`.

### 3.4 Wait

`WaitRequest {jobs | task, mode, timeoutS}`: exactly one of a non-empty `jobs` list and `task` (the task's jobs that
are unfinished when the request arrives). `mode: any` returns as soon as at least one of them has finished
(immediately if one already has), `all` when all have. `timeoutS` is 1 to 280: Codex's default MCP tool timeout is
300 s. The response lists `finished` jobs (full `JobView`s), `pending` ids, `timedOut`, and `retryAfterS` when jobs
are pending.

With `attention` (a cursor, 0 at first) it also returns when a pending job needs you: its agent asks something (`question`), it is `quiet`
(§3.2), its node has been `offline` for a minute, or it is queued until somebody does something at the machine (`person_needed`; its `waitingFor` says
what: `screen_locked` or `logged_out`). `attention` in the response lists what holds now, also what an earlier
response said; pass its `attentionCursor` next time, and only something new wakes you. `null` leaves all this out.

**To keep waiting, call again with `jobs` set to the previous response's `pending`.** Use `task` for the first call
only: a second call with `task` would only see the jobs still unfinished at that moment and miss any that finished in
between. A `task` without unfinished jobs returns at once with `finished: []`, `pending: []`, `timedOut: false` and
`retryAfterS: null`. For hour-long waits, run `qarig wait --any` in the background.

### 3.5 Checks and reports

A dispatch may list what the job has to find out: `checks: [{"id": "A1", "title": "Close the tab and open it again: still
signed in"}]` (at most 200; ids `[A-Za-z0-9._-]{1,32}`, unique; titles of 1 to 500 bytes). The agent reports each result while it
works, with files as evidence ([ADR 0027](adr/0027-checks-and-evidence.md)).

- `JobView.checks` has the counts: `total`, `reported`, `passed`, `failed`, `failedBefore` (failed, but in the old version too),
  `blocked`, `notTested`, and `verdict`. It is `null` for a job without checks. `revision` changes whenever the report does.
- `JobReport` has every check: those asked for in their order, then those the agent `added`; the latest result with
  `baseline`, `evidence` and, untrusted, what the agent saw. `status: null` means that nothing was reported (yet).
  `detailsMissing` marks a result only the end of the job names, for example after the hub was restored from a backup.
- `TaskReport` has the reports of all jobs of a task that have checks. Two checks are the same when id **and** title are:
  ids are often given out anew in every round. Results at another commit than `latestCommit` are older.
- The verdict of a job that completed follows from its checks: `failed` when one failed that is not shown to fail in the old
  version too, else `blocked` when one is blocked or has no result, else `passed`. A job that did not complete has none.
- `review` changes a result, with a reason. The agent's stays in `status`; `review` has the new one. `JobView.verdict`
  stays what the job ended with, `checks.verdict` and the task's `byVerdict` follow the change.
- `evidence[].state` is `available`, `pending` (on its way from the node) or `gone`. `GET /files/{sha256}` gives the file: PNG,
  JPEG, WebP, GIF (by their content) and text to look at, anything else as a download, always with
  `Content-Security-Policy: default-src 'none'; sandbox` and `nosniff`. With the board's cookie only evidence can be fetched,
  with the API token every file of an attempt.

### 3.6 Talking to agents, and continuing a job

Both need the API token; the board's cookie is not enough ([ADR 0028](adr/0028-questions-messages-and-continuing.md)).

- **Questions.** The agent of a job with checks can ask and then waits, at most `[hub] question_wait_s` (30 minutes).
  `JobView.question` has the number, when the wait ends, and, untrusted, the text and what the agent tried. The time does
  not count towards the timeout, and the job is not quiet. Without an answer it ends: checks without a result count as untested.
- **`POST /jobs/{job}/messages`** with `SendMessageRequest {text, question, clientRequestId, by}`. `question` makes it the answer to that
  question; without it the text goes to the agent while it works. While the agent waits for an answer, only an answer is taken.
  The response (`MessageView`) comes when the fate of the message is known, at the latest after 20 seconds: `delivered`, `failed` (the
  agent does not have it: send it again if it still matters) or `unknown`; `sent` and `received` mean that it is still on its way.
  Nothing is sent twice. `conflict`: the job does not run, its node is not connected or too old, or the question is another.
- **`POST /jobs/{job}/continue`** with `ContinueRequest {prompt, ref, onlyUnfinished, newSession, agent, model, effort, title, timeoutS, clientRequestId,
  dispatcher}` makes a new job in the same task, on the same node, in the same directory; `JobView.continues` names the earlier one.
  Its agent is a copy that remembers the earlier job. `ref` checks out another version first, only in a worktree qarig made and
  only when no file git knows is changed. The checks are those the earlier job was asked for, with `onlyUnfinished` those of them that have not
  passed; checks its agent `added` are the agent's text and not taken over. `newSession` starts a new agent there, told how the earlier job ended, and allows another `agent` or `model`; without `newSession` the session goes on with the model it ran with. `conflict`: the job has not
  ended, never ran, or has nothing left to do. What only the node can see, such as a removed worktree, ends the new job as
  `infra_error`.

### 3.7 Code and files of the dispatching machine

A job can test code that is not pushed and get files ([ADR 0029](adr/0029-local-code-and-files.md)). The CLI (`--local`, `--file`) and the MCP
server do all of this; another client uploads first and then names the digests.

- **Uploads.** `GET /uploads/{sha256}` says how much the hub has: `{complete, received}`. `PUT /uploads/{sha256}?offset=N&size=S` appends a
  chunk; `offset` must be `received`, else `conflict` (ask again and go on from there). With the last chunk the hub checks the digest;
  bytes that do not match are discarded (`invalid_request`). `payload_too_large`: over 2 GiB, or the hub's disk is almost full. A file no job was
  dispatched with is removed after a day, the others `[hub] keep_files_days` after the last job that needed them.
- **`files`**: at most 32 of `{name, sha256, size, directory, executable}`. A directory is a POSIX `ustar` archive under the rules for skills
  ([protocol §9](protocol.md#9-blob-endpoint)). The agent finds them in `.qarig/files/` in its worktree, and its prompt says so.
- **`local`**: `{commit, requires, bundle, bundleSize, changes}`. The bundle is a git bundle that holds `commit` as `refs/qarig/snapshot` and
  builds on the commits `requires`, which the nodes' remote must have. `changes` is for people: `{base, branch, unpushedCommits,
  changedFiles, changedCount}`, at most 100 names.
- `JobView.local` and `JobReport.local` are those `changes`, `null` for a job that tests what the remote has; `JobView.files` are the files.
- `POST /jobs/{job}/continue` takes both too, `local` instead of `ref`. A file with the name of an earlier one replaces it.
- The CLI and the MCP server send code the remote has as a `ref` with its commit.

## 4. Errors

Every error has the body `ApiError`: `{"code": "...", "message": "...", ...details}`.

| `code` | Status | Details |
|---|---|---|
| `invalid_request` | 400 | `field` |
| `unauthorized` | 401 | |
| `forbidden` | 403 | (bad `Host`/`Origin`, cookie used for dispatch) |
| `not_found` | 404 | `entity`, `id` |
| `unknown_agent` | 404 | `agent`, `known` |
| `conflict` | 409 | `job` |
| `payload_too_large` | 413 | `limit` |
| `unsatisfiable_requirements` | 422 | `missing: [{requirement: runtime \| resource \| platform \| label \| permissions \| mcp_command \| workspace \| skills \| mcp_url \| mcp_secret \| node \| repo \| user_plugins \| checks \| continue \| files, value, nodesWithIt}]` (`skills`, `mcp_url` and `mcp_secret` from M1b, `node`, `repo` and `user_plugins` from M2, the last three from M3) |
| `task_job_limit` | 429 | `task`, `limit` (`[hub] max_unfinished_jobs_per_task`) |
| `job_limit` | 429 | `limit` (`[hub] max_unfinished_jobs`, all tasks together) |
| `unavailable` | 503 | |
| `internal` | 500 | |
| `dispatch_inside_job` | (403) | produced by the CLI and the MCP server, never by the hub: the caller runs inside a job |
| `hub_unreachable` | (503) | produced by the CLI and the MCP server: the API could not be reached |
| `hub_unverified` | (503) | produced by the CLI and the MCP server: what answers on the API port could not prove that it is this data directory's hub (§2), so the token was not sent; the message says how to replace a token that may have leaked |

Clients treat codes they do not know as `other` and rely on the status and message. Likewise they read an
`unsatisfiable_requirements` entry whose `requirement` they do not know as `other` and rely on its `value`; the hub
never sends `other` itself.

## 5. Server-sent events

`GET /api/v1/events` streams `BoardEvent`s. Each SSE message has `event: <type>` and `data: <JSON>`, with an
increasing `id`. The first message of every connection (including reconnects with `Last-Event-ID`) is a full
`snapshot`; after that the hub sends `job`, `task` and `node` updates, each replacing the object with the same id, and
`counts` when the top-bar counts change. A job also gets a `job` event when it becomes quiet or stops being quiet, and
the jobs of a node when it goes offline or comes back. When the hub's pause (`hubPaused`, below) begins, changes or
ends, every stream gets a fresh `snapshot`. With `?job=<id>` the stream also carries that job's new `step`s. The hub
sends an SSE comment every 15 seconds to keep the connection open.

**Snapshot scope.** `BoardSnapshot` holds the tasks with unfinished jobs or with activity in the last 3 days, each
with all its unfinished jobs and its latest 3 finished ones; `TaskView.counts` (with `quiet`, `byOutcome`,
`byVerdict`) covers all of a task's jobs, so a task header can show a failed job the snapshot does not list.
`counts` holds the top bar: `running`, `quiet`, `queued` and `failedToday` (finished in the last 24 hours, hub clock,
with an outcome other than `completed` and `stopped`, or with verdict `failed`). `quietAfterS` is the hub's
threshold. Older tasks ("Earlier") and the board's `?s=<session>` links use `GET /api/v1/tasks` (`session`, paging
with `before`).

**The hub's pause.** `hubPaused` is set while the hub assigns no new work to any node because it waits to reconcile with
its nodes after it lost state, for example after a restore from a backup (protocol §7.1): `nodes` names those it still
waits for, and `since` is since when (hub clock). Meanwhile every `NodeView` has
`acceptsNewWork: false` and `pausedReason: reconciling`, and queued jobs have `waitingFor: null`; the board's top bar
names the nodes. Otherwise `hubPaused` is `null` and `pausedReason` is an online node's own reason, if it is paused.

**Nodes.** `NodeView.draining` says that the node takes no new work until `resume`. `tunnel` is the SSH tunnel the hub
keeps to it (`null` without `[nodes.<name>] ssh`): `state` (`connecting`, `up`, `down`), `since` (hub clock) and
`lastError`, the last thing `ssh` failed with, also after the tunnel recovered. A connected node counts as `up`, whatever
`ssh` said; a tunnel that is `up` with the node offline means that the machine is reachable but its node program is not
connected. `quota` sums `rateLimits` up for scheduling, one entry `{runtime, state, resetsAt}` per runtime: `ok`,
`credits_only` (the plan is used up, but the account has credits), `exhausted`, or `unknown`; a runtime without an entry
is not known either. `resetsAt` says when the used-up windows have all reset, if known (architecture §5).

**Storage warnings.** `BoardSnapshot.storageWarnings` lists why the hub refuses the files nodes upload (raw output,
transcripts, telemetry): `disk_low` (`bytes` free, `limit` kept free) or `node_limit` (`bytes` stored for `node`, `limit`
per node). Jobs go on, and the nodes keep the files.

A file that did not fit keeps the warning until there is room for it, for at most a day.
Subscribers of the event stream get a new snapshot when the warnings change.

## 6. Dispatcher identity and tasks

A job belongs to a task. Unless `task` is given, the task is the dispatching session, `<kind>:<sessionId>`; when the
session is unknown, the hub creates a new task for the job (`<kind>:job-<job id>`).

| Dispatch path | `kind` | `sessionId` | `turnId` |
|---|---|---|---|
| CLI run by Claude Code (`CLAUDE_CODE_SESSION_ID` set) | `claude-code` | that variable | `null` |
| CLI otherwise | `cli` | `null` | `null` |
| MCP tool call from Codex | `codex` | `_meta["x-codex-turn-metadata"].thread_id` | `.turn_id` |
| MCP server started by Claude Code with `CLAUDE_CODE_SESSION_ID` in its environment | `claude-code` | that variable | `null` |
| MCP otherwise | `other` | `null` | `null` |

Claude Code sets `CLAUDE_CODE_SESSION_ID` to the current session id in the commands its Bash and PowerShell tools run,
in hook commands and in the stdio MCP servers it starts
([Claude Code environment variables](https://code.claude.com/docs/en/env-vars.md)). Commands and hooks get the new id
after `/clear`; an MCP server keeps the id it was started with. After `--resume <session-id>` an MCP server gets the
resumed id; after `--continue`, or `--resume` without an id, it may get the id of the session Claude Code started
with. So after `/clear` the CLI and `qarig mcp` can name different sessions. When unsure (for example after
`/clear`), orchestrators pass `task`.
A dispatch result whose task ends in `:job-<id>` shows that no session was identified; the `dispatch_job` description
tells orchestrators to pass that task in later dispatches.
The API trusts the dispatcher identity its token holder sends; counts per dispatcher are therefore no limit, and the
global `[hub] max_unfinished_jobs` is what bounds a dispatcher that invents task names.

The node sets `QARIG_JOB_ID` in every agent process, and runtimes forward it to the job's MCP servers; the CLI and
`qarig mcp` refuse to dispatch when it is set (`dispatch_inside_job`). This prevents an agent from dispatching
jobs by accident. It is not a security boundary: an agent can unset the variable or call the API directly with the
token (§2).

## 7. MCP tools

`qarig mcp` serves these tools over stdio. Parameters use `snake_case` (they are read by models); results are the
API types above, serialised as JSON text. Schemas: `schemas/mcp-*.json`.

| Tool | Parameters | Result |
|---|---|---|
| `list_agents` | none | `AgentView[]` |
| `list_nodes` | none | `NodeView[]` |
| `list_jobs` | `task?`, `state?`, `limit?` (default 20), `before?` | `JobList`; each `untrusted` text cut to 1 KiB (`untrusted.truncated`, `finalMessageTruncated`); `get_job` has it whole |
| `get_job` | `job` | `JobView` |
| `get_job_steps` | `job`, `attempt?`, `after_seq?`, `tail?` (≤ 1000), `kinds?`, `limit?` (default 20, or `tail` when given) | `StepList`; text fields cut to 4 KiB (`truncated`) |
| `dispatch_job` | `agent`, `prompt`, `title?`, `task?`, `task_title?`, `client_request_id?`, `workspace` or `repo` (with `ref?` or `no_worktree?`), `node?`, `requires?`, `timeout_s?`, `checks?`, `model?`, `effort?`, with `repo` also `local?` instead of `ref`, and `files?` | `DispatchResponse`, with `local` (`changes`, §3.7) or the `commit` tested when `local` was given |
| `run_command` | `node`, `command`, `workspace` or `repo` (with `ref?`), `resources?`, `timeout_s?`, `wait_s?` (default 60, ≤ 280), `title?`, `task?`, `client_request_id?` | `JobView`; still `running` when it takes longer than `wait_s` |
| `wait_jobs` | `jobs?` or `task?`, `mode?` (`any`/`all`), `cursor?`, `timeout_s` (≤ 280) | `WaitResponse`; always with `attention` (§3.4) |
| `stop_job` | `job`, `reason?` | `JobActionResponse` |
| `cancel_job` | `job`, `reason?` | `JobActionResponse` |
| `get_report` | `job` or `task`, `files?` (default true), `not_passed?` | `JobReport` or `TaskReport`; each fetched file has a `localPath` on this machine (`downloads/` in the data directory, kept for a week; at most 256 MiB per call; `filesLeftOut` counts those over that and those the hub did not send) |
| `review_check` | `job`, `check`, `status`, `reason` | `JobReport` |
| `send_message` | `job`, `text`, `question?`, `client_request_id?` | `MessageView` |
| `continue_job` | `job`, `prompt`, `ref?`, `only_unfinished?`, `new_session?`, `agent?`, `model?` (with `new_session`), `effort?`, `title?`, `timeout_s?`, `client_request_id?`, `local?` instead of `ref`, `files?` | as `dispatch_job` |

- A failed call returns a tool result with `isError: true` whose text is the `ApiError` JSON (§4), including the
  local codes `dispatch_inside_job`, `hub_unreachable` and `hub_unverified`; it is never a JSON-RPC error. With one
  tool per action, the tool name tells what a `conflict` means (`dispatch_job`: the key was used for another request;
  `cancel_job`: the job is no longer queued, use `stop_job`).
- `dispatch_job` accepts named agents only; inline definitions need an explicit CLI flag and are never available
  through MCP. Unsatisfiable requirements fail immediately. The MCP server fills in `dispatcher` from the call (§6),
  and `by` of stop and cancel requests the same way.
- `local` (a checkout) and `files` are absolute paths on the machine the MCP server runs on (§3.7).
- `wait_jobs`: continue with `jobs` = the previous result's `pending` (§3.4). `hub_unreachable` and `unavailable` are
  temporary (a restarting hub): call again with the same jobs; retry `dispatch_job` with the same `client_request_id`.
- For how a job ended, `get_job` (with `untrusted.finalMessage`) is usually enough; `get_job_steps` with `tail` and
  `kinds` gets the last steps without paging through the whole attempt.

## 8. CLI

The CLI uses the same API and the same identity rules (§6). Every command takes `--json`: it then prints the API type
of the result exactly as the API returns it, and on failure the `ApiError` JSON on stderr (a command line that cannot be
parsed too: `invalid_request`, exit 2; `--help` and `--version` still print text). Exit codes are fixed:

| Exit code | Meaning |
|---|---|
| 0 | success |
| 1 | `internal`, or a code the CLI does not know |
| 2 | `invalid_request`, `payload_too_large` |
| 3 | `not_found`, `unknown_agent` |
| 4 | `conflict` |
| 5 | `unsatisfiable_requirements` |
| 6 | `task_job_limit`, `job_limit` |
| 7 | `unauthorized`, `forbidden`, `dispatch_inside_job` |
| 8 | `unavailable`, `hub_unreachable`, `hub_unverified` |
| 9 | `wait` timed out with jobs still pending |

| CLI | MCP tool | HTTP |
|---|---|---|
| `qarig status --agents` | `list_agents` | `GET /api/v1/agents` |
| `qarig status --nodes` | `list_nodes` | `GET /api/v1/nodes` |
| `qarig status [--task T] [--state S]` | `list_jobs` | `GET /api/v1/jobs`, `GET /api/v1/tasks` |
| `qarig status <job>` | `get_job` | `GET /api/v1/jobs/{job}` |
| `qarig logs <job> [--tail N] [--kinds K]` | `get_job_steps` | `GET /api/v1/jobs/{job}/steps` |
| `qarig dispatch` (`--repo R` with `--ref R`, or `--local[=DIR]`; `--file PATH`; `--model M`, `--effort E`) | `dispatch_job` | `POST /api/v1/jobs`, before it `PUT /api/v1/uploads/{sha256}` |
| `qarig run --node N (--repo R [--ref R] \| --workspace DIR) -- <command>` | `run_command` | `POST /api/v1/commands`; ends with the command's exit code |
| `qarig wait [--any \| --all] [--attention[=CURSOR]] <jobs \| --task T>` | `wait_jobs` | `POST /api/v1/wait` |
| `qarig stop <job>` | `stop_job` | `POST /api/v1/jobs/{job}/stop` |
| `qarig report <job>` or `--task <task>` (`--out <dir>` writes Markdown and the evidence) | `get_report` | `GET /api/v1/jobs/{job}/report`, `GET /api/v1/tasks/{task}/report` |
| `qarig review <job> <check> <result> --reason <text>` | `review_check` | `POST /api/v1/jobs/{job}/checks/{check}/review` |
| `qarig answer <job> <text> [--question N]`, `qarig message <job> <text>` | `send_message` | `POST /api/v1/jobs/{job}/messages`; exit code 1 when it did not arrive |
| `qarig continue <job> --prompt <text> [--ref R \| --local[=DIR]] [--file PATH] [--only unfinished] [--effort E] [--fresh [--agent A] [--model M]]` | `continue_job` | `POST /api/v1/jobs/{job}/continue` |
| `qarig cancel <job>` | `cancel_job` | `POST /api/v1/jobs/{job}/cancel` |
| `qarig node add <name> --token-file <file>` | (none: managing nodes is for the owner) | `POST /api/v1/nodes` |
| `qarig node drain <name> [--wait]`, `node resume <name>`, `node forget <name>` | (none) | `POST /api/v1/nodes/{name}/drain`, `/resume`, `/forget` |
| `qarig board` | (none: a login link is for a person) | `POST /api/v1/board/login-links` |

- The CLI and the MCP server find the API at `127.0.0.1:<[hub] api_port>` from `qarig.toml` in the data directory
  and read the token from `api-token` there, for every command or tool call; without the token they fail with
  `hub_unreachable`. Before every request with the token they check the hub's proof (§2).
- `wait` repeats `POST /api/v1/wait` (at most 280 s per call), continuing with `pending`, until the jobs are done or
  `--timeout` (default 4 h) has passed, and prints one `WaitResponse` whose `finished` gathers every call's. After a
  first answer, or when the connection is lost after the hub took the request, it keeps retrying through `unavailable`
  and `hub_unreachable` (a restarting hub) until the timeout, but not through `hub_unverified`; a hub that cannot be
  reached at all on the first call fails at once (`qarig up` is not running).
- `dispatch` takes the prompt from `--prompt` or `--prompt-file` (`-` for stdin); the workspace defaults to the
  current directory and goes out resolved when it exists on this machine (see `workspace` in §3.1). `--repo <name>`
  names a registered repository instead (`git_worktree`, at `--ref` if given); with `--no-worktree` the job runs in the
  node's checkout itself (`repository`). `dispatch_job` has the same as `repo`, `ref` and `no_worktree`.
- `dispatch --node <name>` sends `node`.
- `node add` writes the token to `--token-file`, a new file only the user can read, and never prints it; with `--json` it
  prints `{"node", "tokenFile"}`. If the file exists, nothing is registered. `node drain --wait` returns when `running` is
  0, however long that takes, and keeps asking while the hub restarts; it fails with `conflict` if the node is resumed
  meanwhile.
- `up --after-restore` is for the first start after a restore from a backup (protocol §7.1).
- `status` (job lists) and `logs` print the API's pages; `--before` and `--after-seq` fetch the next ones.
- `node install [--token-file <file>|-] [--force]`, `node uninstall [--force]`, `up --install [--force]` and
  `down [--force]` work on this machine and not through the API ([development.md §4.4](development.md#44-in-the-background)).
  They fail with `conflict` (exit 4) while jobs are being prepared or run on this machine (unless `--force`; for the hub,
  only those of its local node count), when the program was started by hand, or
  when the hub and a node would share a data directory; with `invalid_request` (exit 2) on Linux; and with `internal`
  (exit 1) when the program did not become ready, saying why and what runs now.
- Commands that later milestones add (`label`, `exp`, `reprocess`, `purge`, `self-update`) fail with `invalid_request`
  (exit 2). `up`, `node run`, `node install`, `node uninstall`, `down`, `init` and `doctor` have no API type; with
  `--json` they print a small object of their own. `doctor` exits with 1 when a check
  failed.
