# Validation log

> The project was called colonyctl until 2026-12-24 ([ADR 0026](adr/0026-qarig-real-device-acceptance.md)). Entries from
> before then were made with programs of that name; this log uses the new one throughout.

Spikes that test the design's load-bearing assumptions on real machines before milestone code is written. Each entry
records what was tested, on what, and what changed in the design as a result.

Machines: a Mac mini (macOS 26), a Windows 11 Home laptop and a Windows 11 Pro desktop, all running Codex 0.179.0;
the hub's own Windows 11 Pro workstation runs Claude Code 2.1.312.

## S1 — Codex: per-job MCP, skills, telemetry (2026-12-22): passed

A minimal Node.js client drove `codex app-server` on macOS (Codex 0.179.0 and 0.144.5) and on Windows over SSH
(Codex 0.179.0, session 0).

| Check | Result |
|---|---|
| Protocol | `initialize`, `thread/start`, `turn/start`, `turn/interrupt`, `skills/extraRoots/set`, `mcpServerStatus/list`, `account/rateLimits/read` exist with the same parameters in 0.144.5 and 0.179.0 |
| Per-job MCP server | works with `default_tools_approval_mode="approve"`; without it the `never` approval policy rejects every MCP call |
| Disabling global MCP servers | works with bare TOML keys; a quoted name creates a new empty entry and Codex refuses to start |
| Isolation from ChatGPT apps and plugins | needed: otherwise the apps connector (about 300 tools, including payments) and the computer-use plugin load into the job |
| Skills | `skills/extraRoots/set` plus a `skill` input item works |
| Structured verdict | `outputSchema` makes the final message JSON |
| Telemetry redirect | logs and metrics reach a local receiver; `OTEL_RESOURCE_ATTRIBUTES` tags them with the job id; records contain `user.email`, `user.account_id` and `user.id` (must be filtered); JSON encoding is large (845 KB for one metrics batch), use protobuf; the last metrics batch is only sent on graceful exit |
| Transcript location | `thread/start` returns the rollout file path |
| Orchestrator identity | MCP tool calls carry `_meta.x-codex-turn-metadata` with `thread_id` and `turn_id` |
| Version spread | 0.144.5 speaks the same protocol but fails turns when it shares `~/.codex` with 0.179.0 (models cache format) |
| Session 0 on Windows | Codex's sandboxed command execution times out after 15 s; agents must run in the interactive session (see S3) |

## S5 — Claude Code headless flags (2026-12-22): partly passed, not continued

| Check | Result |
|---|---|
| `--session-id` | the init message and transcript file use the given id |
| `--mcp-config` + `--strict-mcp-config` | only the given server is loaded |
| `--plugin-dir` | plugin and its skill are loaded; the skill is named `<plugin>:<skill>` |
| Success detection | `subtype` can be `success` while `is_error` is `true`; use `is_error` |
| Prompt passing | variadic flags swallow a trailing positional prompt; always pass the prompt on stdin |
| Skill invocation, `--json-schema`, interrupt control request | not run: the project's spikes and tests do not run the `claude` CLI ([ADR 0018](adr/0018-claude-code-without-real-cli.md)) |

Claude Code support stays in the product. The open items are handled without the real CLI (field names checked against
the CLI reference and the Agent SDK TypeScript reference on 2026-12-22):

- Skills: plugin skills are known to load; whether a model uses a given skill depends on the model and the prompt, and
  was never something qarig could guarantee.
- `--json-schema` (print mode only): the verdict is read from `structured_output` in the result message; if it is
  missing, the verdict stays empty and the outcome is decided as usual.
- Interrupt: the control request works in streaming input mode only, which is the mode the runtime uses; a turn that
  has not ended after a grace period is ended together with its process tree (see S3).
- Tests: hand-written fixtures and the `fake-claude` test double ([architecture §14](architecture.md#14-testing)).

## Claude Code documentation check (2026-12-23)

The Claude Code runtime is built from Claude Code's documentation and the Agent SDK's published TypeScript
declarations, never from runs of the real CLI ([ADR 0018](adr/0018-claude-code-without-real-cli.md)). Every flag,
field and value it uses was checked against these sources on 2026-12-23. The code records the SDK type version
(`qarig_runtimes::claude::SDK_TYPES_VERSION`, shown by `qarig doctor`): `@anthropic-ai/claude-agent-sdk`
0.3.357, whose `claudeCodeVersion` is 2.1.357 (the SDK's version tracks the CLI it bundles). Older CLIs get a warning.
Pages are under `https://code.claude.com/docs/en/`.

| What the runtime uses | Source |
|---|---|
| `-p`, `--input-format stream-json`, `--output-format stream-json`, `--verbose`; `--session-id` (a valid UUID); `--model`; `--effort` (`low`, `medium`, `high`, `xhigh`, `max`, `ultracode`); `--append-system-prompt-file`; `--mcp-config` (JSON files or strings) with `--strict-mcp-config`; `--plugin-dir` (one path per flag); `--json-schema` (inline JSON); `--permission-mode` (`default`, `acceptEdits`, `plan`, `auto`, `dontAsk`, `bypassPermissions`); `--tools` (comma-separated built-in tools; MCP tools are not affected); `--allowedTools`; `--settings` (a regular file of at most 2 MiB) | `cli-reference` |
| `--setting-sources` (`user`, `project`, `local`; a run with `user` reads no project settings, which hold hooks, skills, commands, subagents and `CLAUDE.md`; recommended for repositories one does not trust); `-p` runs a project's hooks in a folder nobody trusted (checked 2026-12-25; that `--settings` still applies with it is not stated and was not tried) | `cli-reference`, `permissions`, `headless`, `agent-sdk/claude-code-features` |
| `claude --version`; `claude auth status`: JSON, exit code 0 when logged in and 1 when not, `authMethod` one of `none`, `claude.ai`, `oauth_token`, `api_key`, `api_key_helper`, `third_party` | `cli-reference` |
| `system/init` is the first event unless startup events come first; `is_error` can be `true` with `subtype: success`; denials as `permission_denied` messages and the result's `permission_denials`; `-p` shows no trust dialog and runs project hooks | `headless` |
| what `dontAsk`, `acceptEdits` (edits inside the working directory) and `bypassPermissions` allow | `permission-modes` |
| the built-in tools in the allow-lists: `Read`, `Glob`, `Grep`, `TodoWrite`, `TaskCreate`, `TaskGet`, `TaskList`, `TaskUpdate`, `Agent`, `TaskStop`, `Skill`, `ToolSearch`, `ListMcpResourcesTool`, `ReadMcpResourceTool`, `Edit`, `Write`, `NotebookEdit`, `Bash`; the network tools left out: `WebFetch`, `WebSearch` | `tools-reference` |
| settings precedence (managed, `--settings`, local, project, user); a settings file's `env` replaces inherited variables; array settings merge across scopes; `sandbox.enabled`, `sandbox.autoAllowBashIfSandboxed`, `sandbox.allowUnsandboxedCommands` (`false` from `--settings` makes Claude Code ignore `dangerouslyDisableSandbox`), `sandbox.failIfUnavailable`; managed settings file locations | `settings`, `settings-reference` |
| the sandbox runs on macOS, Linux and WSL2, not native Windows; it is not a security boundary | `sandboxing` |
| `CLAUDE_CONFIG_DIR`; `DISABLE_AUTOUPDATER`, `DISABLE_ERROR_REPORTING`; `DISABLE_TELEMETRY` also turns off feature flags (so jobs do not set it); `CLAUDECODE` is set for the processes Claude Code starts | `env-vars` |
| with `-p`, `ANTHROPIC_API_KEY` is always used when present; `ANTHROPIC_AUTH_TOKEN` | `authentication` |
| `CLAUDE_CODE_ENABLE_TELEMETRY`, `OTEL_LOGS_EXPORTER`, `OTEL_METRICS_EXPORTER`, `OTEL_EXPORTER_OTLP_PROTOCOL` (`http/protobuf`), `OTEL_EXPORTER_OTLP_ENDPOINT`, `OTEL_RESOURCE_ATTRIBUTES`, `OTEL_LOGS_EXPORT_INTERVAL`, `OTEL_METRIC_EXPORT_INTERVAL`; the `claude_code.api_request` event and its attributes (`model`, `input_tokens`, `output_tokens`, `cache_read_tokens`, `cache_creation_tokens`, `cost_usd`, `request_id` when the response carries a request id); standard attributes such as `session.id`, `user.account_uuid`, `user.email` | `monitoring-usage` |
| transcripts at `projects/<project>/<session id>.jsonl` (long directory names are cut and hashed), subagents' under `projects/<project>/<session id>/subagents/`; the entry format is internal | `sessions`, `claude-directory` |
| the MCP configuration format (`mcpServers`, stdio `command`/`args`/`env`, HTTP `type`/`url`/`headers`); `${VAR}` expansion in those fields | `mcp` |
| `mcp__<server>__*` permission rules | `permissions` |
| a plugin is `.claude-plugin/plugin.json` with a `name` and `skills/<name>/SKILL.md`; skills are named `<plugin>:<skill>` | `plugins/create` |
| messages: `SDKUserMessage` (what the runtime writes); `SDKSystemMessage` (`init`: `permissionMode`, `mcp_servers`, `model`, `claude_code_version`, `apiKeySource`); `SDKAssistantMessage` (`parent_tool_use_id`, `error`); `SDKResultMessage` (`subtype`, `is_error`, `result`, `errors`, `usage`, `modelUsage` with `inputTokens`, `outputTokens`, `cacheReadInputTokens`, `cacheCreationInputTokens`, `thinkingTokens`, `total_cost_usd`, `permission_denials`, `structured_output`); `SDKRateLimitEvent` (`status` `allowed`, `allowed_warning`, `rejected`; `rateLimitType`; `resetsAt`); `system` subtypes `compact_boundary`, `status`, `api_retry`, `task_*`, `permission_denied`; tool inputs (`sdk-tools.d.ts`) | Agent SDK declarations 0.3.357 |
| the interrupt: `SDKControlRequest` `{"type":"control_request","request_id":…,"request":{"subtype":"interrupt"}}`, answered by `SDKControlResponse`; the interrupted turn ends with `error_during_execution` | Agent SDK declarations 0.3.357, `agent-sdk/typescript` |
| the `claude_code.api_request` event's `event.name` (`api_request`), `event.timestamp`, `event.sequence`, `model`, `cost_usd`, `cost_usd_micros`, `duration_ms`, `ttft_ms`, `input_tokens`, `output_tokens`, `cache_read_tokens`, `cache_creation_tokens` (and its `cache_creation_5m_tokens`, `cache_creation_1h_tokens` split), `request_id` (from the `request-id` response header, absent without one), `request_status`; other events' `tool_name`, `success`, `decision`, `decision_type`, `decision_source`, `error`, `error_type`, `status_code`, `attempt`; the standard attributes `session.id`, `prompt.id` (events only), `user.account_uuid`, `user.account_id`, `user.id`, `user.email`, `organization.id`, and `workspace.host_paths` and `vcs.*`, which hold paths and repository URLs (checked 2026-12-23, step 7d) | `monitoring-usage` |
| permission rule paths: `//path` is absolute, `~/path` is in the home directory, `/path` starts at the settings source (the working directory for project and local settings, `~/.claude` for user settings, the file's directory for `--settings`; managed settings are not listed), other paths at the working directory; Windows paths are matched in POSIX form (`/c/...`); a bare tool name (and, before 2.1.317, `(*)`) allows a file tool on every path; `Edit` rules cover every built-in file-editing tool; `permissions.additionalDirectories` adds working directories, where `acceptEdits` approves edits; rules of every settings layer merge; project allow rules and additional directories apply only once the folder was trusted (never in a `-p` run of a folder that was not); `.claude/settings.json` loads from the working directory only, `.claude/settings.local.json` from the repository root except on Windows (checked 2026-12-23, step 7d) | `permissions`, `settings` |
| sandbox settings: `sandbox.excludedCommands` (those commands run outside the sandbox; in `acceptEdits` some skip approval), `sandbox.filesystem.allowWrite` (adds writable paths; `/` and `//` are absolute, `~/` the home directory, other paths start at the project root in project settings and at `~/.claude` in user settings), `sandbox.filesystem.disabled` (turns filesystem isolation off; user or managed settings only); `Edit` allow rules and additional directories also widen sandboxed writes; arrays merge across scopes (checked 2026-12-23, step 7d) | `settings-reference`, `sandbox-reference`, `sandbox-admin-config` |
| project and local settings cannot set the telemetry variables that switch telemetry on, choose where it goes or what it captures (`CLAUDE_CODE_ENABLE_TELEMETRY`, the exporter selectors, `OTEL_LOG_*` content variables, `OTEL_EXPORTER_OTLP_*` endpoints, headers, protocols and certificates, and others): Claude Code drops them, apart from values that turn something off, which a `--settings` file overrides (checked 2026-12-23, step 7d) | `settings-reference` ("Variables Claude Code ignores in `env`") |

From these, the runtime (step 7d) maps `api_request` events to usage, forwards only an allow-list of these attributes
(never the account, the organisation, paths or the repository), and refuses `workspace-write` jobs whose settings list
additional directories or allow file edits outside the workspace; it also reads the project layer, although a `-p`
run applies its allow rules only in a folder trusted earlier, since qarig cannot see that trust (Claude Code keeps
it in its own state, which qarig does not read). Two
things come from elsewhere: the OpenTelemetry exporters prefer a signal's own endpoint, protocol and headers
(`OTEL_EXPORTER_OTLP_LOGS_ENDPOINT` and the like) to the generic ones, as the OpenTelemetry specification says, so a
job's settings set all of them; and since Rust 1.77.2 the standard library refuses arguments it cannot pass to a batch
file safely (a test sees it refuse a line break for a `.cmd`), which is why a `claude.cmd` gets a warning and such a
refusal an explanation.

Not documented, and handled so that a wrong guess fails visibly or safely: whether `system/init` precedes the first
prompt (checked whenever it arrives), whether `--mcp-config` files expand `${VAR}` (an unexpanded secret fails the
server's authentication, nothing leaks), whether `--settings` may set OTel variables (also set in the process), whether
subagents inherit `--tools` (their tool calls are recorded with their parent), the values of `apiKeySource` (kept as
reported), and the units of `rate_limit_event`'s `resetsAt` (read as seconds or milliseconds by size) and
`utilization` (kept in the raw archive only), where a `/path` rule of managed settings starts (treated as outside the
workspace), and whether Claude Code expands `${VAR}` once (values with `$` reach it through a variable of their own;
were it expanded again, the text would come from qarig's own variables, never from a secret it did not list).

## M1b with a real Codex (2026-12-23): passed on macOS and Windows, Linux open

Codex 0.180.0-alpha.5, a demo repository, `qarig up` with a data directory of its own. On macOS (ChatGPT.app's
Codex) five small jobs used a real model. On Windows 11 (the Codex app's Codex, `up` started in the desktop session) four
jobs used a stand-in for the model API that answered from a script, through a `CODEX_HOME` of its own: Codex, its
sandbox, telemetry and rollout files were real, the model was not.

| Check | macOS | Windows |
|---|---|---|
| Skill bundle | the model read the skill and its asset and wrote the file they describe | Codex put the skill into the model's input |
| Telemetry (`protocol = "binary"`) | logs and metrics arrive at the attempt's endpoint; every request's token counts are read | the same |
| Usage | the rollout's records equal the protocol's totals in every class for all five jobs (2, 4, 5, 1 and 1 requests), and each request is matched by one telemetry request | the same (2, 4, 4 and 4 requests) |
| Quota snapshots | at the end of every job; at the start only once the node holds one from an earlier job | none: the stand-in has no account |
| Jobs on the same account at once | counted once each job's telemetry had named the account | not applicable |
| Sandbox | not repeated (M1a) | a write in the workspace works, one outside it is refused |
| Connections (sampled during the jobs) | qarig: loopback only; Codex: loopback and one address of `chatgpt.com` | both loopback only |
| The same job at two efforts | low: 4 requests, 57,364 tokens, 16 s; medium: 5 requests, 73,326 tokens, 25 s; the same report | not run |

What it found:

- **Fixed: the account's e-mail address was in the raw archive.** A session asks Codex for the account to learn the
  billing mode, and Codex's answer, which names the address, was archived as it came and uploaded to the hub. It is
  masked now; a job run with the fix confirmed it. Neither the telemetry nor the rollout files contained the address.
- With `analytics.enabled = false`, Codex still posts `analytics/codex/turn-costs` to its model provider. The one
  request looked at held a turn id and nothing else.
- On Windows, a workspace that the desktop user does not own (created by an administrator over SSH) cannot be written
  to in Codex's unelevated sandbox. Commands fail with "access denied"; the job itself does not.

## S4 — Telemetry egress and token reconciliation (2026-12-22): passed, one limitation

| Check | Result |
|---|---|
| Egress | With the Windows DNS client log filtered to the Codex process we started, Codex queried only `chatgpt.com` (the model API) — both with our telemetry settings and with Codex defaults. `ab.chatgpt.com` seen in a packet capture came from the Codex desktop app running on the same machine. **Limitation:** DNS shows hosts, not paths on the same host; we still set `analytics.enabled=false` and local exporters explicitly. |
| Reconciliation | Protocol cumulative totals (input 27,192, cached 13,432, output 137) equal the sum of the two transcript `token_usage_record` entries exactly; telemetry matches both per request and adds one 2-token auxiliary request. Transcript records carry `response_id`; telemetry carries no request id. |

## S2 — SQLite outbox on slow Windows disks (2026-12-22): passed for the default data directory

Real event samples (4,390 events, median 644 bytes, max 6.9 KB) replayed with `synchronous=FULL`, batches of 128 events
or 100 ms, no acknowledgements until the backlog reached 50 MB.

| Location | Batch commit p50 / p99 / max | At 50 MB backlog | Deleting 37k acknowledged rows |
|---|---|---|---|
| Laptop, C: (default data directory) | 1.6 / 18.5 / 22.5 ms | unchanged | 240 ms |
| Desktop, C: (default data directory) | 5.0 / 34 / 400 ms (one outlier) | unchanged | 271 ms |
| Desktop, slow secondary disk | 24.7 / 119 / 200 ms | unchanged | 1.3 s |
| Same slow disk, `synchronous=NORMAL` | 0.3 / 190 / 256 ms | — | 1.3 s |

- Commit time does not grow with the backlog.
- 100 random hard kills of the writer on each machine: zero acknowledged events lost, no gaps or duplicates, integrity
  check always `ok`.
- Consequences: keep `synchronous=FULL`; keep the data directory on the system disk by default; delete acknowledged rows
  in small chunks; `doctor` measures write latency of the data directory's disk.

## S3 — Windows Home: autostart session, process trees, in-place upgrade (2026-12-22): passed

On a Windows 11 Home laptop:

- A scheduled task registered over SSH from XML (logon trigger, interactive token, `ExecutionTimeLimit=PT0S`,
  `IgnoreNew`, battery conditions off, restart on failure) kept all settings; when started it ran in session 1 (the
  desktop). The logon trigger itself was not exercised (that would log the owner out); existing tasks with the same
  trigger on that machine work.
- Codex started inside a Job Object (`process-wrap`) with a 90-second command running in its sandbox: the whole tree
  (client, `codex.exe`, MCP server, code-mode host, command runner, the PowerShell running the command) stayed inside
  the tree and in session 1, where the sandbox works (it times out in session 0). **Ten seconds after hard-killing the
  owner, none of the ten processes were alive.**
- A running executable cannot be deleted or overwritten but can be renamed; renaming to `.old`, placing the new binary
  and starting it works, and `.old` is deletable once the old process exits. `self-update` uses this.

## S6 — Reverse tunnels (2026-12-22): partly passed, design amended

| Scenario | Result |
|---|---|
| A second forward (7601) next to the existing one, on all three nodes | works |
| Tunnel process killed (connection closed cleanly) | reachable again after 2.6–3.8 s |
| Silent drop (local ssh suspended, so the node never sees the connection close) | **fails**: the node's sshd keeps the stale session and its listener; a new tunnel is accepted but requests go to the stale listener and hang. None of the nodes set `ClientAlive*`, so a real silent drop can last hours. |

Design change: the node's sshd needs keep-alives, which the machine's owner sets (architecture §3); sshd then ends the
stale session by itself. To be re-tested in M2.

## M2 installation and tunnels: to be verified for M2

The automatic tests register nothing, start no scheduled task or LaunchAgent and open no SSH connection (development.md
§5). These steps need real machines. Nothing here has been done yet.

**Installing on Windows**, with the user logged in to the desktop:

1. `node install --token-file <file>` in an ordinary terminal, in an elevated one, over SSH, and with an account that is
   not an administrator. The task is accepted each time, no window appears, and `doctor` says that the node runs in the
   desktop session.
2. The same with a data directory whose path has spaces, `&` and non-ASCII characters. One with `%NAME%` is refused before
   anything changes.
3. Restart the machine and log in: the node comes online by itself.
4. End `qarig.exe`: it runs again after about 2 seconds. `schtasks /End` during a job: launcher, node and agent are all
   gone. `schtasks /Run` right after `/End` (which is what an upgrade does) starts it.
5. Install while nobody is logged in: it fails after 30 seconds, says why, and leaves nothing registered.

**Installing on macOS**, over SSH, with the user logged in to the desktop:

6. `launchctl print gui/<uid>/io.github.jmaxzh.qarig.node-<hash>` shows the agent; the node finds Codex and git.
7. `kill -9` the node: it runs again. Log out and in: it starts.
8. `node uninstall --force` during a job leaves no agent process behind, also when the node was killed hard just before.

**Upgrading**, on both:

9. During a job it refuses and the job goes on, also while the job is still being prepared. After `drain --wait` it
   upgrades, and `resume` brings the node back.
10. A new file that cannot start: the old version and its database come back, and the node runs.
11. Drop the SSH session during an install, before and after the program was stopped. Running the command again repairs it.
12. A nearly full disk, so that the new version fails while it migrates: the old version runs again.
13. On macOS, whether permissions such as screen recording have to be granted again.

**Tunnels:**

14. With `[nodes.<name>] ssh` the tunnel is shown as `up`: this confirms what the real `ssh` prints.
15. End that `ssh`: another runs within 10 seconds.
16. With the two sshd lines set, cut the network for more than a minute: the tunnel is back within 2 minutes. Without
    them, `doctor` on the node warns.
17. Kill the hub hard while a tunnel is up, on macOS too: the next start ends the old `ssh` and the tunnel comes up.
18. A destination with a `LocalForward` in `~/.ssh/config` is refused, and `doctor` names it. One behind a `ProxyJump`
    whose jump host has `BatchMode yes` and would ask for a password ends with an error instead of waiting.

**Hub:** 19. `up --install`, `qarig board`, `down`; `down` refuses while a job runs on the hub's machine and not for one
on another node.

**CI:** 20. The binaries job builds both artifacts, and each starts on a machine without a Rust toolchain.

## Summary

| Spike | Result | Design changes |
|---|---|---|
| S1 Codex per-job configuration | passed | approve per-job MCP tools; bare TOML keys; disable apps and plugins; verify active MCP servers; tag telemetry via environment, protobuf, graceful exit; locate the Codex actually in use; orchestrator thread id from MCP `_meta` |
| S2 outbox on slow disks | passed (default data directory) | `synchronous=FULL`; data directory on the system disk; chunked deletes; `doctor` disk check |
| S3 Windows Home | passed (logon trigger not exercised) | rename-to-`.old` upgrades |
| S4 egress and reconciliation | passed (DNS-level) | transcript records are authoritative for Codex usage; reconciliation rules |
| S5 Claude Code flags | partly passed, not continued | prompt on stdin; `is_error`; the rest is built from the CLI reference and SDK types and tested with fixtures and a test double (ADR 0018) |
| S6 tunnels | partly passed | sshd keep-alives on nodes |

Still open: the logon trigger (S3) and silent drops (S6) are re-tested when nodes are installed in M2, and an ACP spike
(S7) runs before the ACP runtime is written. The questions that had to be answered before writing M1 code are answered.
