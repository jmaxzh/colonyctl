# 0023. M1b: Claude Code runtime, telemetry receiver and usage of record

- Status: Accepted
- Date: 2026-12-23
- Amends: [0016](0016-data-model.md), [0018](0018-claude-code-without-real-cli.md)

## Context

M1b adds the Claude Code runtime, telemetry and transcripts, and usage reconciliation (architecture §15). The design
assumed that Claude Code would be handled like Codex: its native transcript would be the authoritative per-request
usage source, and its runtime would follow the CLI reference and the Agent SDK types without running the real CLI
(ADR 0018). Checking Claude Code's documentation (CLI reference, environment variables, monitoring, sessions,
permission modes, settings, sandboxing, Agent SDK TypeScript reference; checked on 2026-12-23) found:

- The sessions page states that the transcript's entry format is internal to Claude Code and changes between versions,
  and recommends stream-json or the SDK for structured data. Without documentation, fixtures for a transcript parser
  could only be guessed, and ADR 0018 rules out recording them from the real CLI.
- The monitoring page documents a `claude_code.api_request` event per API request, with `request_id`, the model and
  every token class.
- The `result` message documents `modelUsage`, which includes subagents (`usage` covers the main loop only).
- Claude Code's sandbox supports macOS, Linux and WSL2, not native Windows, and the documentation says it is not a
  security boundary.
- A settings file's `env` replaces variables inherited from the shell; settings passed with `--settings` rank above
  user, project and local settings and below managed settings.
- `DISABLE_TELEMETRY` also turns off feature-flag fetching; `DISABLE_AUTOUPDATER` and `DISABLE_ERROR_REPORTING` only
  do what they say.
- `CLAUDE_CODE_SESSION_ID` is set for Bash and PowerShell tool processes, hook processes and stdio MCP server
  processes.

## Decision

**Usage of record for Claude Code (amends 0016).**

- The authoritative per-request rows of a Claude Code attempt are its `claude_code.api_request` telemetry events
  (`usage_requests.source = 'otel'`, `role = 'authoritative'`, keyed by `request_id`). An event without a request id
  gets an id derived from the session and its position and is `auxiliary`.
- The cumulative total is the `result` message's `modelUsage`, summed over models (`usage_totals`).
- Claude Code transcripts (`<session>.jsonl` and the subagent transcripts next to it) are collected and uploaded as
  artifacts, not parsed. The `claude_stream` and `claude_transcript` sources stay defined and unused.
- Codex is unchanged: rollout `token_usage_record` rows are authoritative, protocol totals are the cumulative total,
  telemetry requests are `cross_check` when matched and `auxiliary` otherwise.
- The hub reconciles an attempt once it has ended and every source it needs reported completion (`usage_summary`,
  protocol 1.1): authoritative rows must equal the cumulative total exactly, class by class. For Codex the cumulative
  total is the rollout's own running total on its last record (`thread_token_usage`); the protocol's totals must equal
  it or the sum of the records up to some point in order, because a turn stopped right after a request leaves them one
  request behind (seen in rollouts of the real Codex 0.180), which is recorded as a lag, not a mismatch. A mismatch is
  recorded (`usage_reconciled = 0`, `usage_mismatch_json`), never corrected. Without telemetry, `JobView.tokens` falls
  back to the cumulative total, as for M1a's Codex jobs.

**Telemetry receiver.** The node serves OTLP over HTTP on `127.0.0.1`, protobuf first and JSON tolerated, with one
random path per attempt (`/otlp/<token>`), so records are attributed by endpoint. Raw requests are archived per attempt
and uploaded as an `otel` artifact; records leave the node only as allow-listed attributes; account ids become HMACs on
the node. Claude Code gets its OTel variables both in its environment and in the `env` of a per-job `--settings` file,
because a user's settings file would otherwise override them; inherited `OTEL_*` variables are removed first.

**Permissions for Claude Code.** Requests the runtime cannot honour are refused or narrowed, never approximated:

| colonyctl | macOS, Linux | Native Windows |
|---|---|---|
| `read-only` | `--permission-mode dontAsk`; `--tools` limited to reading, searching, planning and subagent tools: no shell, no file edits, no network tools | the same |
| `workspace-write` | `--permission-mode acceptEdits`; file-edit tools and Bash; Claude Code's sandbox on (`sandbox.enabled`, `autoAllowBashIfSandboxed`, `allowUnsandboxedCommands = false`) with no network domains; no network tools | the same without shell tools (Bash, PowerShell): there is no sandbox to keep commands inside the workspace |
| `full-access` | `--permission-mode bypassPermissions`, only on nodes whose `max_permissions` allow it | the same |

The job's own MCP servers are pre-approved with `--allowedTools mcp__<server>__*`. The runtime checks the
`system/init` message: a permission mode other than the one requested, or an active MCP server that is not the job's,
ends the attempt as `infra_error`.

**Job environment for Claude Code.** `DISABLE_AUTOUPDATER=1` (the CLI must not change during a job) and
`DISABLE_ERROR_REPORTING=1`. Claude Code's own telemetry (`DISABLE_TELEMETRY`) is left as the user configured it,
because turning it off also turns off feature flags and would make jobs behave differently from the user's own runs.

**Session information (protocol 1.1).** A lifecycle event `session_info` carries the session's CLI version, served
model, billing mode, account HMAC, environment fingerprint and active MCP servers. It may be sent more than once; later
non-null fields win. It replaces the plan to add fingerprint fields to `job_started` (protocol §8.4): Claude Code's
`system/init` may arrive only after the first prompt and its account id only with telemetry, while `job_started` is
sent when the process starts. `job_started` and `job_finished` carry the quota snapshots; the hub computes concurrent
jobs on the same account itself, since one account can be used on several nodes.

## Consequences

- Claude Code usage depends on telemetry reaching the node. Managed settings can turn it off; then a job has only its
  cumulative total and is shown as such. `doctor` warns about OTel variables in
  managed settings, and about those in other settings that a job's own settings do not replace.
- The Claude Code reconciliation rule follows the documentation and cannot be confirmed against the real CLI
  (ADR 0018); a mismatch is visible, and the raw stream, the transcripts and the raw OTLP requests are archived so the
  usage can be rebuilt later.
- On native Windows, `workspace-write` Claude Code jobs cannot run commands. The README and `doctor` say so.
- The protocol gains `session_info` and `usage_summary`, and the data model documents that `otel` rows are
  authoritative for Claude Code.

## Alternatives considered

- Parsing Claude Code transcripts as the authoritative source, as for Codex: the format is undocumented and internal,
  so the parser could not be tested without the real CLI.
- Per-message usage in stream-json `assistant` messages: documented as a type, but not as one record per API request
  with a request id.
- Refusing `workspace-write` Claude Code jobs on native Windows: keeps the same promise but runs nothing; edits-only
  jobs are still useful.
- Allowing an unsandboxed shell on Windows and documenting it: approximates the permission level, which the node
  policy forbids.
- Turning off Claude Code's own telemetry like Codex's analytics: it also turns off feature flags.
