# Data model

> Schema version 6. The hub's SQLite database is a **public contract** ([ADR 0016](adr/0016-data-model.md),
> [architecture §9](architecture.md#9-data)): analysts query it directly with DuckDB, pandas or Polars, and
> `qarig reprocess` (planned) rebuilds the derived tables from the raw archive. The schema is defined in
> [`crates/qarig-hub/migrations/`](../crates/qarig-hub/migrations/); this document explains it.

## 1. Where it is and how it changes

- The database is `qarig.db` in the hub's data directory: `QARIG_HOME` if set, otherwise
  `%LOCALAPPDATA%\qarig` on Windows, `~/Library/Application Support/qarig` on macOS and
  `$XDG_DATA_HOME/qarig` (or `~/.local/share/qarig`) on Linux.
- It runs in WAL mode with `synchronous = FULL`. Readers can open it while the hub runs; open it read-only.
- The schema version is `PRAGMA user_version`. Every change is a new numbered migration that the hub applies at start.
  Within a major release, migrations only add tables, columns, indexes and enum values; renaming or removing anything
  is announced in the release notes and comes with a new major version. A hub refuses to open a database written by
  a newer version.
- A migration that has to change a `CHECK`, such as one that adds an enum value, rebuilds the table: create the new one,
  copy the rows, drop the old one, rename the new one, and create its indexes and triggers again. The hub does not
  enforce foreign keys while a migration runs, so dropping the old table deletes no referencing rows, and it rolls a
  migration back that adds references to missing rows.
- Purging (`qarig purge`, planned) deletes rows; there are no soft deletes.
- The data directory is created readable only by the user, and only one hub uses it at a time (`hub.lock`).
- The database holds no credentials, so it can be copied and shared for analysis. The keys live next to it in
  user-only files: `secrets/node-keys` (the derived node keys `K`, [protocol §3](protocol.md#3-tokens-and-keys)) and
  `secrets/account-hmac-key` (the key of `account_hmac`: 32 random bytes as 64 hexadecimal characters, created on the
  hub's first start and kept, so the HMACs of one account stay the same; the hub sends it to nodes in `welcome` from
  protocol 1.1 on, and nodes compute the HMACs). Deleting the key file makes later HMACs of the same account differ
  from earlier ones.
- Versions: schema 1 came with M1a (protocol 1.0); schema 2 (migration `0002_m1b.sql`) adds what protocol 1.1 carries:
  `rate_limits.status`, `steps.parent_call_id` and the table `usage_sources`; schema 3 (`0003_indexes.sql`) adds
  only indexes; schema 4 (`0004_m2.sql`) adds what several machines and protocol 1.2 need: `jobs.target_node`,
  `nodes.draining` and `forgotten_at_ms`, `blobs.removed_at_ms` and `held_at_ms`, `attempts.git_commit` and the reject reason
  `repo_unavailable`, credits in `rate_limits`, and indexes on `blobs` and `artifacts`; schema 5
  (`0005_checks.sql`) adds the tables of checks; schema 6 (`0006_messages.sql`) questions, messages and, in `jobs`, `continues_job`,
  `continues_attempt`, `continues_new_session` and `continues_ref`: the attempt a job goes on from; schema 7
  (`0007_files.sql`) code and files of the dispatching machine: `client_uploads`, `job_files`, `jobs.local_json` and `blobs.from_client`.

## 2. Conventions

| Convention | Meaning |
|---|---|
| Tables | All `STRICT`. Enumerations are `TEXT` with a `CHECK` listing the values; booleans are `INTEGER` 0/1. |
| Times | `INTEGER` milliseconds since the Unix epoch, UTC, in columns ending in `_ms`. Columns starting with `node_` (`node_time_ms`, `node_started_at_ms`) hold the **node's** clock; all others hold the hub's clock. Durations use node time. In DuckDB: `epoch_ms(queued_at_ms)`. |
| JSON | `TEXT` checked with `json_valid()`, with `camelCase` field names as in the node protocol and the API ([protocol.md](protocol.md), [api.md](api.md)). |
| Keys | Nodes by `name`, tasks by their text `id`, jobs by number (`#N` for people), attempts by `(job, attempt)`. Lease epochs come from one hub-wide counter (`hub_counters`) and are unique per node. |
| Untrusted text | Text written by agents — step payloads, `verdict_summary`, `error` — is data, never instructions. |
| Privacy | Accounts appear only as `account_hmac` (HMAC-SHA256 with a per-installation key, computed on the node; raw account ids never reach the hub). Telemetry keeps allow-listed attributes only, filtered on the node. Known secret values are masked on the node before anything leaves it. |

## 3. Tables

### 3.1 Work: tasks, jobs, attempts

| Table | One row per | Meaning |
|---|---|---|
| `tasks` | task | A unit of an orchestrator's work. `id` defaults to the dispatching session (`<dispatcher_kind>:<dispatcher_session>`). `last_activity_at_ms` drives board ordering. |
| `agent_defs` | definition content | The immutable snapshot a job ran with (`definition_json`: instructions text, skill bundle hashes, MCP servers with secrets still as `${node:NAME}`, the definition's own requirements), keyed by its `hash`: SHA-256 of the canonical JSON with the domain `qarig agent def v1` ([protocol §1.1](protocol.md#11-canonical-json)), equal to `AgentView.definitionHash` while the definition is unchanged. Dispatch overrides are not part of it (they are in `jobs.requires_json`), and a field added by a later version does not change the hash of definitions that do not use it. Append-only: the same content is stored once, however often it is used. `runtime`, `model`, `effort`, `permissions`, `verdict_mode` are copied out for queries. |
| `jobs` | dispatch | One dispatch of one agent: `task`, `title`, `agent` (definition name) and `agent_def` (snapshot hash), `prompt`, `workspace_json`, merged `requires_json`, `target_node` (schema 4: the node the dispatch named, the only one that may run the job; NULL when the hub chooses), `job_key` (schema 4: 128 random bits that say which job this is, since a restored hub gives ids out twice; nodes report it with a job's attempts, [protocol §7.2](protocol.md#72-running-attempts); not shown by the API), `timeout_s`, dispatcher identity. `state` is `queued`, `assigned`, `running`, `stopping` or `finished`; `outcome` is set exactly when finished (`completed`, `agent_error`, `infra_error`, `quota_exhausted`, `timeout`, `stopped`, `lost`) and does not change afterwards. `verdict` (`passed`, `failed`, `blocked`) is the agent's own report and independent of the outcome: a failed test is `completed` + `failed`. `quiet_since_ms` (hub clock) is set while a running job is quiet. |
| `job_files` | what was sent along with a job | `kind` `code` (the git bundle of `jobs.local_json`, which says what the code is: `LocalCode`), `file` or `directory`; `sha256` names the blob ([ADR 0029](adr/0029-local-code-and-files.md)) |
| `client_requests` | idempotency key | `clientRequestId` of a dispatch, the hash of the request (canonical JSON without `dispatcher.turnId`, [api §3.1](api.md#31-dispatch)) and the job it created. |
| `attempts` | execution | One execution of a job on a node, with its `lease_epoch`. `phase`: `assigned` → `launching` (accepted) → `running` → `stopping` → `ended`, or `rejected` (with `reject_reason`) or `lost`. `outcome` is the hub's decision about the attempt; `node_outcome` is how the node reported it ended, also when that report came after the hub had decided `lost`. Also holds what the node reported in `job_started` and `job_finished` (session, process, `working_directory`, exit, verdict, `tree_gone`, and from schema 4 `git_commit`, the commit checked out for a `git_worktree` workspace, whose repository is in `jobs.workspace_json`), the usage reconciliation result (`usage_reconciled`, `usage_mismatch_json`, §4) and the confounders of architecture §9.6, from protocol 1.1: `env_fingerprint` (+ `env_fingerprint_json`, from `session_info`), `quota_start_json` and `quota_end_json` (JSON arrays of `RateLimitSnapshot`, from `job_started.quotaStart` and `job_finished.quotaEnd`), `concurrent_jobs` (computed by the hub when the attempt ends: how many other attempts, on any node, whose session has the same `account_hmac` overlapped it; NULL while the attempt's account is unknown, and computed when it becomes known later, which also counts again the ended attempts it overlapped). Overlap is judged on the hub's clock, from `accepted_at_ms` (when the hub applied `job_accepted`; `assigned_at_ms` if it never did) to `ended_at_ms` (when the hub decided the end), so events a node delivers late widen or shift the span. A retry, and a new assignment after a rejection, is a new attempt with a new epoch. |
| `stop_requests` | stop or cancel | Who asked (`requested_by`), why, when it was sent and its `effect`. Kept separate from the outcome: when a stop and a finish race, the node's report wins and the request stays here. |

### 3.2 What happened inside an attempt

| Table | One row per | Meaning |
|---|---|---|
| `sessions` | agent session | Codex thread, Claude Code session or ACP session: `cli_version`, `billing_mode`, `account_hmac`, `model`, `transcript_path`. `job_started` creates the row; `session_info` (protocol 1.1) fills `cli_version`, `model` (the model that serves the session), `billing_mode` and `account_hmac`, later non-null values replacing earlier ones and replacing what `job_started` reported, and creates the row when `job_started` had no session id (`job_started` then adds `transcript_path` and its start time to it). A `session_info` that arrives before the row exists keeps its fields in its stored body (`node_events`) until the row is created, and they are applied then, in the order they arrived. The active MCP servers `session_info` reports stay in the event's body (`node_events`). `origin` is `dispatched` (belongs to an attempt) or `observed` (collected with the opt-in switches of architecture §9.7; no job). Which protocol field fills which column, and from which version: [protocol §8.4](protocol.md#84-where-the-hubs-columns-come-from). |
| `turns` | turn | Turns of a session in order (`turn_index`), with the vendor's `turn_id` and how the turn ended (`turn_ended` events; steps carry the `turnId`). |
| `steps` | step | The normalised records of an attempt, numbered from 1 without gaps: `kind` (`thinking`, `message`, `tool_call`, `tool_result`, `file_change`, `plan`, `usage`, `error`, `lifecycle`) and `payload_json`. `node_time_ms` is when the node received the output. `source_offset`/`source_length` point into the attempt's raw archive and `parser_version` names the parser, so steps can be rebuilt. `truncated` marks text cut to 64 KiB (the full text is in the raw archive). `parent_call_id` (schema 2) is the `callId` of the `tool_call` step that started the subagent the step belongs to; NULL for the main agent's steps. |
| `artifacts` | uploaded file | Raw archives (`raw_output`), transcripts, telemetry and files of an attempt, by content hash (`sha256`, see `blobs`). `name` is a display name (one path component); files are stored and exported under their `sha256`. |
| `job_checks` | check a job was asked for | `position`, `check_id`, `title` ([ADR 0027](adr/0027-checks-and-evidence.md)) |
| `check_results` | report of a result | Never changed. The report with the highest `report` of a check counts. `title` only for a check the agent added; `baseline` says how the old version does on a failed check. `observation` is agent text: untrusted |
| `check_evidence` | file shown for a report | `sha256` names the blob, which arrives later than the report: join `blobs` to see whether it is there |
| `job_questions` | question of an agent | `text` and `tried` are the agent's. Open while `closed_at_ms` is NULL; `outcome` `answered` or `unanswered`; `waited_ms` does not count towards the timeout ([ADR 0028](adr/0028-questions-messages-and-continuing.md)) |
| `job_messages` | message to an agent | With `question` the answer to it. `state`: `sent`, `received`, `delivered`, `failed`, `unknown`. Sent once |
| `job_attention` | reason to wake whoever waits | `question`, `quiet` or `offline`; the ids are the cursor of `wait` |
| `check_reviews` | result changed by whoever checked it | The latest of a check counts. `jobs.reviewed_verdict` is the verdict that follows; `jobs.verdict` stays |

The raw archive (`protocol.ndjson`, format `qarig-raw/1`) is not in the database: it is uploaded as a
`raw_output` artifact. Its first line is a header; every further line is
`{"at": <node time>, "dir": "recv" | "sent" | "stderr", "text": <line>}` (or `"base64"` for lines that are not UTF-8),
holding every line read from or written to the agent byte for byte except masked secrets and the account's e-mail address.

The telemetry archive (`otlp.bin`, uploaded as an `otel` artifact) is not in the database either. It holds the OTLP
requests the attempt's telemetry endpoint accepted, in the order they arrived, each as a 4-byte big-endian header
length, a JSON header (`signal`: `logs`, `metrics` or `traces`; `receivedAt`, node time; `contentType`:
`application/x-protobuf` or `application/json`; `gzip`: whether the request was compressed), a 4-byte big-endian body
length and the body, decompressed. The values of personal attributes (§3.3) and known secrets are masked byte for
byte with `*`, which keeps every length, so the bodies still decode. It grows to at most 256 MiB per attempt; the node
archives no later request and sends a `telemetry_archive_full` notice, while the records still become events.

### 3.3 Usage, quota and telemetry

| Table | One row per | Meaning |
|---|---|---|
| `usage_requests` | API request and source | Token usage of one request, normalised (§4). |
| `usage_totals` | report | Cumulative totals a runtime reported (Codex protocol totals, Claude Code's `modelUsage` summed over models). For reconciliation only. |
| `usage_sources` | attempt and source | Schema 2. A usage source the node reported complete for the attempt (`usage_summary`): it sent `records` usage records of the `source` and had to drop `dropped` more (backlog pressure). A repeated report replaces the row. The report overtakes the records, so `usage_requests` may hold fewer rows of the source for a while (§4). |
| `rate_limits` | quota observation | One window of an agent account's quota as seen on a node: `limit_id`, `window_minutes`, `used`/`limit_units` or `used_percent`, `resets_at_ms`, and `status` (schema 2: `allowed`, `allowed_warning` or `rejected`, as Claude Code reports it; NULL when not reported). Schema 4: `has_credits` and `unlimited_credits` (credits beyond the plan), `spend_limit_reached`, and `main_limit` (1 for a window of the account's main limit, 0 for one of a limit of its own, such as a single model's); NULL when not reported. Account history: purging a job keeps these rows. |
| `otel_events` | telemetry record | An agent's OpenTelemetry log record, metric data point or span (one row per record of an `otel` event): `signal`, `name` (the log record's event name, the metric's or the span's name), `node_at_ms` (the record's own time, else the event's node time), the allow-listed `attributes_json`, and `body_json` holding `{"value": ..., "body": ...}` with whichever the record has (NULL when neither). Attributed to an attempt by its per-attempt receiver endpoint; `job` is NULL for records that belong to none. The raw requests are the attempt's `otel` artifact. Attributes are the resource's and the record's that the runtime's allow-list names, filtered on the node; strings are cut to 4 KiB. Never stored, whatever the runtime: `user.email`, `user.id`, `user.account_id`, `user.account_uuid`, `organization.id`, `enduser.*` (the account appears as `sessions.account_hmac`). Codex's allow-list: `event.name`, `event.kind`, `event.timestamp`, `conversation.id`, `app.version`, `auth_mode`, `terminal.type`, `model`, `slug`, `provider_name`, `reasoning_effort`, `reasoning_summaries`, `context_window`, `max_output_tokens`, `auto_compact_token_limit`, `approval_policy`, `sandbox_policy`, `mcp_servers`, `active_profile`, `attempt`, `duration_ms`, `http.response.status_code`, `error.message`, the token counts `input_token_count`, `output_token_count`, `cached_token_count`, `reasoning_token_count`, `tool_token_count`, and `prompt_length`, `tool_name`, `call_id`, `decision`, `source`, `success` (not prompts, tool arguments or tool output). Claude Code's allow-list: `event.name`, `event.timestamp`, `event.sequence`, `session.id`, `prompt.id`, `model`, the token counts `input_tokens`, `output_tokens`, `cache_read_tokens`, `cache_creation_tokens`, `cache_creation_5m_tokens`, `cache_creation_1h_tokens`, and `cost_usd`, `cost_usd_micros`, `duration_ms`, `ttft_ms`, `request_id`, `request_status`, `tool_name`, `success`, `decision`, `decision_type`, `decision_source`, `error`, `error_type`, `status_code`, `attempt` (not `workspace.host_paths`, `vcs.*`, prompts, responses, tool parameters or API bodies). A log record's body is kept only where the runtime allows it (Codex, Claude Code: never). |

### 3.4 Evaluation and experiments

| Table | One row per | Meaning |
|---|---|---|
| `evaluations` | judgement | A judgement of a job (or one attempt) by a `human`, a `script` or an `llm_judge`, against a `rubric` and `rubric_version`: `verdict`, `score`, `label`, `notes`. Append-only; a correction is a new row that `supersedes` the old one. |
| `cases` | test case | A reusable prompt and workspace that experiments run, optionally with the expected verdict. |
| `experiments` | experiment | Created before anything runs: `hypothesis`, `primary_metric`, `guardrails_json`, `planned_sample_size`, `ordering` (`randomized` or `abba`), `seed`, whether it is an A/A run, `status`. |
| `experiment_arms` | variant | The agent (and optionally the snapshot and overrides) each arm runs. |
| `assignments` | planned run | Generated and persisted before dispatching: case, arm, `block` and `position` (variants of a case run on the same `node` in blocks), the `job` once dispatched, and `status`; `deviated` and `excluded` need a `deviation_reason`. `qarig exp check` tests these for sample-ratio mismatch. |
| `price_book` | price period | USD per million tokens for a `model` and `token_class`, valid from `valid_from_ms` to `valid_to_ms` (open-ended when null), with a `version` recorded alongside estimates. Periods of one model and class never overlap. Reasoning tokens are part of `output` and priced with it. Costs are client-side estimates; for subscription users the real cost is quota. |

### 3.5 Nodes and operations

These tables keep the hub running. They are documented so they can be inspected; analysis rarely needs them.

| Table | Meaning |
|---|---|
| `hub_meta` | Facts about this installation: its `instance_id`, and `state_lost_at_ms` when it last found it had lost state (a node reported more than it knew; [protocol §7.1](protocol.md#71-on-every-connection)), which also replaces the instance id. `reconcile_pending` holds the nodes the hub waits to reconcile with after a loss, those that showed it and the others it has not reconciled with since it started, as a JSON array of `{"node": ..., "sinceMs": ..., "running": [...], "highestLeaseEpoch": ...}` (`sinceMs` on the hub clock; `running` and `highestLeaseEpoch` as the node reported them in the `authenticate` that showed the loss, empty and 0 for a node that showed none, kept so that the jobs it reported end as `lost` should it go away before the reconciliation), in the order they were added; absent when there are none. While it is not empty the hub assigns no new work to any node. `restore_cutoff_job` (M2) is the highest job id in use when the hub started with a database restored from a backup, as a decimal number: jobs up to it may have run without this database knowing, so they are not run again ([ADR 0025](adr/0025-m2-multiple-machines.md)); absent when the database was never restored. `restore_may_have_run`, present only during the wait after a node showed the loss or `--after-restore`, names the nodes that may have run jobs since the backup: `{"all": false, "nodes": [...]}`; only queued jobs they could run end as `lost`. |
| `hub_counters` | The next job id and the next lease epoch (one counter for all jobs), raised above what nodes report after a restore. |
| `nodes` | Known nodes: name, whether it is the hub's own machine (`local`), the instance and boot last seen, whether it takes new work, the latest `node_info`, estimated clock skew, when it was last seen. Schema 4: `draining` (`node drain`: no new jobs, also after the hub restarted) and `forgotten_at_ms` (`node forget`: the token is revoked and the node gets no jobs; the row stays because its history refers to it). `created_at_ms` is when the node was registered, the last time if it was forgotten in between. |
| `node_tokens` | Which token id belongs to which node, when it was created and revoked. The derived key `K` is not here but in `secrets/node-keys` (§1). |
| `node_snapshots` | What a node offered (OS, runtimes with their versions and capabilities, resources, labels, policy including MCP commands, URLs and secret names and workspace roots) each time it changed. |
| `node_streams` | Per node event stream: the highest generation seen, the highest seq received and the cumulative ack (`acked_seq`). |
| `node_events` | Every event received from a node, unique by `(node, stream_id, seq)`, with its content hash, committed with the state it changes before the ack. Unknown kinds are kept with their body; events that could not be read or applied are kept unapplied with their body and `error`. |
| `node_stream_gaps` | Sequence numbers lost for good: the node had already deleted them after an acknowledgement this hub no longer has (for example after the hub was restored from a backup). |
| `leases` | Exclusive resources held by attempts, with epochs; at most one unreleased lease per `(node, resource)`. The node is authoritative and re-probes on `start_job`. |
| `events` | The hub's append-only log of state changes; its `id` is the board stream's event id. |
| `blobs` | Content-addressed blobs whose digest was verified (skill bundles, raw archives, transcripts), with their first uploader. `removed_at_ms` (schema 4) is when the file was removed to free space: the row stays because `artifacts` refer to it, counts against no budget and reads as missing until the content is uploaded again. `held_at_ms` is when a node was last told that the hub has the blob; its file stays for a day after that. Skill bundles have no `node` and are never removed. `from_client` (schema 7) marks what the dispatching machine sent, which has no `node` either: removed like the others, or a day after it came when no job was dispatched with it. |
| `blob_uploads` | Uploads in progress, per node and blob, with the attempt they belong to and how much has arrived. |
| `client_uploads` | The same for files on their way from the dispatching machine. |

## 4. Usage: one row per API request

`usage_requests` holds one row per API request and source, deduplicated by **`UNIQUE (source, request_id)`**, so a
record that arrives twice (resent events, `reprocess`) is stored once.

| `source` | `request_id` | Role |
|---|---|---|
| `codex_rollout` | `response_id` of a `token_usage_record` line in the Codex rollout file; `raw_usage_json` holds the line's `usage`, `turn_token_usage` and `thread_token_usage` objects | authoritative for Codex |
| `otel`, Claude Code | the `request_id` of a `claude_code.api_request` event; without one, an id the node derives from the session and the record's position (`<session id>:<n>`, `requestIdDerived`); `model_served` is the event's `model`, `raw_usage_json` its allow-listed attributes | authoritative ([ADR 0023](adr/0023-m1b-claude-code-telemetry-and-usage.md)); `auxiliary` when the id was derived. The cumulative total they must add up to is the `result` message's `modelUsage`, summed over models (subagents included) |
| `otel`, Codex | Codex telemetry has no request id; the node derives one from the conversation id and the record's position (`<conversation id>:<n>`) | `cross_check` once reconciliation matched it to a rollout record by conversation, order and token values (`matches` names that row; for latency and checking); `auxiliary` otherwise, for example spike S4's 2-token background request, and until both sources are complete |
| `claude_stream`, `claude_transcript` | the API `request_id` / `requestId` | defined, not written: Claude Code's transcripts are collected as artifacts, not parsed (ADR 0023) |
| `acp` | as reported by the agent | ACP agents (planned); ACP itself reports only context use, so per-request usage comes from the agent's own telemetry or transcripts where it has them |

Token classes are normalised so that vendors' different definitions of "input" add up the same way:

| Column | Meaning |
|---|---|
| `input_uncached` | input tokens not served from the prompt cache. For Codex, whose `input_tokens` include cached tokens: `input_tokens - cached_input_tokens`. For Claude Code, whose `input_tokens` (the Anthropic API's) exclude cache reads and writes: `input_tokens` of the `api_request` event, `inputTokens` of `modelUsage`. |
| `cache_read` | input tokens read from the cache (Claude Code: `cache_read_tokens`, `cacheReadInputTokens`) |
| `cache_write` | input tokens written to the cache (Claude Code: `cache_creation_tokens`, `cacheCreationInputTokens`) |
| `output` | output tokens, **including** reasoning |
| `reasoning` | reasoning tokens when reported (nullable, never more than `output`) |
| `model_requested`, `model_served` | the model asked for and the model that answered |
| `raw_usage_json` | the vendor's usage object exactly as received |

`role` says how a row counts. **Only `authoritative` rows are the usage of record**: sum them for a job's tokens and
costs. `cross_check` rows point to the authoritative row they matched (`matches`); `auxiliary` rows (for example a
2-token background request seen only in telemetry) are not billed to the job.

**Reconciliation** (measured in spike S4). The hub checks each attempt against the source of usage of record its
runtime needs: Codex `codex_rollout`, Claude Code `otel`. It recomputes the result from what is stored whenever the
attempt's `usage`, `usage_totals`, `usage_summary`, `job_finished` or a `dropped` marker of a `usage` event arrives,
so the order of arrival does not matter, and it never corrects anything.

- **When.** The attempt has ended, it has `usage_totals`, and the needed source is complete: it has a `usage_sources`
  row and as many `usage_requests` rows of the source as the row's `records`. The report overtakes the records
  (lifecycle events go first), and under backlog pressure the node replaces unsent `usage` events with `dropped`
  markers, also after it reported the source; markers beyond the reported `dropped` counts stand in for the missing
  rows, so a dropped record ends the wait. Until then `usage_reconciled` is NULL. It stays NULL when the needed source
  reported no record at all (Claude Code without telemetry, a rollout without usage lines): there is nothing per
  request to check, and the job's tokens are its totals.
- **Rule.** A record of the needed source that never became a row (dropped before or after the report) makes the
  attempt a mismatch. Otherwise, class by class (`input_uncached`, `cache_read`, `cache_write`, `output`), the sum of
  the attempt's `authoritative` rows must equal its latest `usage_totals` exactly. For Codex the rollout records must
  add up exactly to the last record's `thread_token_usage` (the rollout's own running total), and the protocol totals
  must equal either that sum or the sum of the first records in order: a turn that is stopped can leave the protocol
  totals one request behind the rollout without anything being lost, so such a lag is recorded, not a mismatch. The
  records' order is the rollout's, by their running totals, not the order their rows arrived in: a record dropped
  under backlog pressure and sent again after a reconnect arrives after the records that followed it.
  `thread_token_usage` counts the whole thread: an attempt that resumes an earlier attempt's thread (M3) must have the
  earlier attempts' records subtracted first.
- **Result.** `usage_reconciled` is 1 when the rule holds and 0 otherwise. `usage_mismatch_json` holds the details
  either way: `classes` (per class `authoritative`, `totals` and `difference`, authoritative minus totals), `sources`
  (per needed source the `records` and `dropped` the node reported and the `rows` that arrived), `missingSources`
  (needed sources without rows), `droppedRecords` (`usage` records dropped for the attempt, any source),
  `auxiliaryRows` (rows not counted); for Codex also `rolloutTotals` (the last record's `thread_token_usage`,
  normalised; `null` when it has none), `rolloutAddsUp` and `totalsLag` (how many records the protocol totals lag;
  `null` when they match no prefix), and, once matched, `telemetry` (`matched` and `unmatched` telemetry requests).
- **Codex telemetry.** Once `codex_rollout` and `otel` are both complete, each `otel` row of the attempt, in the order
  of its position, is matched to the next rollout record (in the rollout's order) of the same conversation with
  equal token values; matched rows become `cross_check`, the others stay `auxiliary`. A rollout record without a
  telemetry request is no mismatch: telemetry may be off.

A mismatch means a record was lost or double-counted and is reported, not corrected silently; filter on
`usage_reconciled = 1` to keep only attempts whose per-request rows are complete.

**M1a.** Codex attempts of M1a only had their raw archive collected, so they have only `usage_totals`; the API's
`JobView.tokens` falls back to them ([api §3.2](api.md#32-jobs-and-outcomes)). The node keeps `session.json`, which
names the rollout file, and from M1b the hub asks a node on every new connection (from M2 also every hour) for the
transcripts of its attempts that ended in the last 14 days (7 before M2), have a session and have none (the newest 100 per connection): the node uploads those rollouts and reads their `codex_rollout` rows,
and the attempts are reconciled then. Older attempts, and rollouts Codex has meanwhile compressed (`.jsonl.zst`, after
seven days; not read), keep only their totals until `qarig reprocess` adds their rows.

## 5. Querying with DuckDB

DuckDB reads the SQLite file directly; there is no export step.

```sql
INSTALL sqlite;
LOAD sqlite;
ATTACH 'C:\Users\me\AppData\Local\qarig\qarig.db' AS cc (TYPE sqlite, READ_ONLY);

-- Outcome, verdict, wall time and tokens per agent over the last 7 days. Usage is summed per job first, so that
-- each job counts once in the median.
WITH job_usage AS (
    SELECT job,
           sum(input_uncached + cache_read + cache_write) AS input_tokens,
           sum(output)                                    AS output_tokens
    FROM cc.usage_requests
    WHERE role = 'authoritative'
    GROUP BY job
)
SELECT j.agent,
       j.outcome,
       j.verdict,
       count(*)                                                      AS jobs,
       median(j.finished_at_ms - j.queued_at_ms) / 1000.0            AS median_wall_s,
       sum(u.input_tokens)                                           AS input_tokens,
       sum(u.output_tokens)                                          AS output_tokens
FROM cc.jobs AS j
LEFT JOIN job_usage AS u ON u.job = j.id
WHERE j.state = 'finished'
  AND epoch_ms(j.queued_at_ms) > now() - INTERVAL 7 DAY
GROUP BY ALL
ORDER BY jobs DESC;

-- Estimated cost per job with the price valid when each request was made.
SELECT u.job,
       sum(CASE p.token_class
               WHEN 'input_uncached' THEN u.input_uncached
               WHEN 'cache_read'     THEN u.cache_read
               WHEN 'cache_write'    THEN u.cache_write
               WHEN 'output'         THEN u.output
           END * p.usd_per_million / 1e6)                            AS est_usd,
       max(p.version)                                                AS price_book_version
FROM cc.usage_requests AS u
JOIN cc.price_book AS p
  ON p.model = coalesce(u.model_served, u.model_requested)
 AND u.node_at_ms >= p.valid_from_ms
 AND (p.valid_to_ms IS NULL OR u.node_at_ms < p.valid_to_ms)
WHERE u.role = 'authoritative'
GROUP BY u.job;
```

pandas and Polars can read the same file through `sqlite3` or `connectorx`.

## 6. The node database

Each node keeps its own `node.db` (WAL, `synchronous = FULL`), defined in
[`crates/qarig-node/migrations/`](../crates/qarig-node/migrations/), used only by the node program that holds
the data directory's lock (`node.lock`). It is internal to the node and not a public contract, but explains the
delivery and execution guarantees:

| Table | Meaning |
|---|---|
| `node_identity` | One row: the node's `instance_id`, its current `stream_id`, the `generation` (incremented on every start), the next sequence number, the hub's cumulative ack (reported as `ackedSeq`), and the highest lease epoch and job id seen (reported so that a restored hub does not reuse them). Schema 3: which registration these belong to, `token_id` (the id of the token last used, not a secret; NULL until this version ran once) and `hubs_own` (run by `qarig up`, whose token changes at every start), and `foreign_lease_epoch`, the highest epoch of earlier registrations ([protocol §3](protocol.md#3-tokens-and-keys)). |
| `outbox` | Events committed before they are sent, by `(stream_id, seq)`, with the `generation` they were committed in, their class as `priority` (0 lifecycle, 1 telemetry, 2 output), which orders sending and decides what is dropped first under backlog pressure, and their original position if they were moved from an earlier stream. Lifecycle events are never dropped. Acknowledged rows are deleted in chunks. |
| `launches` | The launch record of each attempt, keyed by its lease epoch: `launching` is committed together with `job_accepted` before the agent is spawned, the `pid` and `process_start_time` right after; `marker` is the attempt marker in the agent's environment. An attempt found unfinished after a crash is ended (its recorded process tree killed after checking the boot and the start time, or found by its marker when the pid was not recorded yet) and reported `lost`, never started again. `finished_json` keeps the committed `job_finished`, sent again with a new sequence number when a `start_job` for the ended attempt repeats. Never removed with the job directory: it is what keeps the attempt from running again. Schema 3: `job_key` (`start_job.jobKey`, reported with the attempt) and `foreign_attempt` (1 for an attempt of an earlier registration, about which nothing is reported any more). |
| `job_dirs` | The attempt directories (`jobs/<job>-<attempt>-<lease epoch>/`) and, per kind of file (`raw_output_state`, `transcript_state`, `otel_state`, `evidence_state`), whether it is `pending`, `uploaded` or there was `nothing` to upload. `removed_at_ms` is set when the directory was removed; a `collect` for it is then ignored. `raw_archive_bytes` and `raw_archive_sha256` are not written any more (schema 3). |
| `evidence` | The files agents showed for checks: digest, name and whether the hub has them. The copies lie in the job directory (`evidence/<sha256>`) |
| `messages` | The ids of the messages for agents the node took (schema 5): one that comes again is ignored |
| `worktrees` | The git worktrees the node created for `git_worktree` workspaces, by path: the repository's name, the lease epoch of the attempt it was created for, the commit, the git process working on it (pid, start time, boot), its `state`: `creating` (what is there after a crash is unfinished), `ready`, `removing`, and why it was kept when the node last looked (`checked_at_ms`, `kept_reason`). The row is written before the directory exists and deleted after it is gone; a directory without a row is not qarig's and is never removed. An attempt whose launch record has `accepted_at_ms` has used its worktree. |
