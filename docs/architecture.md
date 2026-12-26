# Architecture

> Status: v3, revised after a multi-angle review (reliability, security, architecture, data, product, delivery) on
> 2026-12-22, and amended after the review of the M1a interfaces ([ADR 0019](adr/0019-m1a-interface-review.md)) and
> by the M1a integration contract ([ADR 0020](adr/0020-m1a-integration-contract.md)). What is marked M2 is decided in
> [ADR 0025](adr/0025-m2-multiple-machines.md); it is built and tested with test doubles, and not yet checked on several
> real machines ([validation.md](validation.md)).
> Decisions and their reasons live in [adr/](adr/). When this document changes, the change comes with an ADR.

## 1. Goals and non-goals

**Goals**

- An agent on one machine has other agents try its changes on real Windows and Mac machines, waits for their verdicts
  and stops jobs ([ADR 0026](adr/0026-qarig-real-device-acceptance.md)). The core stays general: any work can be dispatched.
- Each job can use a different agent configuration: CLI, model, effort, instructions, MCP servers, skills, permissions.
- Exclusive devices (an attached phone, a screen used for GUI automation) are never used by two jobs at once; a node's
  owner can have a command report that a device is in use.
- A person sees at a glance what every job did, how long it took, whether it is quiet (possibly stuck) and the verdict.
- Enough data, consistently keyed, for session analysis, cost analysis and A/B experiments.
- No data loss and no double execution when the hub, a node or the network fails or restarts.
- Windows, macOS and Linux are first-class. On Windows, agents run in the logged-in user's interactive desktop session.

**Non-goals**

- An IDE or chat UI. The board shows and stops; analysis happens by querying the database.
- Multi-user access control (v0.1).
- Installing agents or handling agent logins.

## 2. Concepts

| Concept | Meaning |
|---|---|
| Hub | Central program: scheduling, leases, storage, API, MCP backend, board |
| Node | A machine running the node program |
| Runtime | An agent CLI plus the code that drives it: Codex, Claude Code, any ACP agent |
| Agent | A named agent definition (runtime, model, effort, instructions, MCP, skills, permissions, requirements) |
| Resource | Something only one job may use at a time, attached to a node (`phone`, `screen`) |
| Task | One unit of an orchestrator's work; groups jobs. Defaults to the orchestrator session, can be set explicitly |
| Job | One dispatch of one agent |
| Attempt | One execution of a job on a node; a retry is a new attempt |
| Outcome | Decided by the hub: `completed`, `agent_error`, `infra_error`, `quota_exhausted`, `timeout`, `stopped`, `lost` |
| Verdict | The agent's judgement of the thing under test: `passed`, `failed`, `blocked` — reported in a structured way |
| Step | One record inside an attempt: thinking, tool call, tool result, file change, message, usage |

A failed test is `outcome = completed, verdict = failed`. A crashed agent is `outcome = agent_error` with no verdict.

## 3. Overview

```text
 orchestrator (Claude / Codex session)                person
   │ CLI / MCP (token)                                 │ browser: view and stop
   ▼                                                   ▼
┌──────────── hub: 127.0.0.1:7600 (API, board, MCP backend) ────────────┐
│ scheduler · leases · agent definitions · SQLite (state, events,        │
│ inbound progress in one transaction) · SSH tunnels                      │
└──────────────────────────────▲────────────────────────────────────────┘
                               │ node protocol on a separate port, 7601 —
                               │ the only port forwarded over SSH or exposed on a LAN
┌──────────────────────────────┴────────────────────────────────────────┐
│ node program (one per machine, in the user's login session)            │
│ runtimes: Codex · Claude Code · ACP · raw agent output archive          │
│ OTLP receiver · native transcript collection · local SQLite outbox      │
└───────────────────────────────────────────────────────────────────────┘
```

- **Two programs, one binary.** `qarig` contains hub, node, CLI and MCP server. The board is embedded.
- **Two ports.** 7600 serves the API, board and MCP backend on loopback only and requires a token. 7601 serves the node
  protocol with mutual authentication; it is the only port forwarded through SSH reverse tunnels. A process on a node
  that reaches 7601 can only speak the node protocol and cannot dispatch jobs ([ADR 0014](adr/0014-security-boundary.md)).
- **The hub keeps tunnels up**: `ssh -N -R 127.0.0.1:7601:127.0.0.1:<node port> <destination>` with keep-alives and
  without prompts. LAN mode with TLS comes after v0.1. After a *silent* network drop the node's sshd keeps the stale session
  and its listener on 7601 (spike S6) until its own keep-alive ends the session, so a node's sshd needs
  `ClientAliveInterval 15` / `ClientAliveCountMax 3`. The machine's owner sets them; qarig changes no sshd
  configuration and ends no sshd process. The hub runs the system's `ssh` for each registered node with
  `[nodes.<name>] ssh`, starts it again after 2 to 60 seconds when it ends, and shows the tunnel's state apart from the
  node's. It logs and shows no more of `ssh`'s output than the last error line. `ssh` would also open the ports that the
  user's own configuration forwards for the destination, so the hub asks `ssh -G` first and refuses a destination that has
  any (`ClearAllForwardings` would drop the tunnel's own too). Its processes are recorded in `tunnels.json`; on Unix, where
  they outlive a hub that was killed, the next start and `down` end them.
- **One SQLite database on the hub** holds job state, events, leases and inbound progress, committed in one transaction
  before anything is acknowledged. The raw archive is written alongside and is not a source of truth for state.

## 4. Agent definitions

```toml
[agents.android-tester]
runtime = "codex"                          # or "claude-code", or "acp:gemini"
# model = "gpt-6.2-sol"                    # left out: the newest suitable one (ADR 0031)
effort = "medium"
instructions = "prompts/android-tester.md"
skills = ["api-test-kit"]
mcp = ["mobile"]
permissions = "workspace-write"
requires = { resources = ["phone"] }
verdict = "structured"                     # the agent must report its verdict in a fixed format

[mcp.mobile]
command = "npx"
args = ["-y", "some-mobile-mcp"]
env = { TOKEN = "${node:MOBILE_TOKEN}" }   # resolved on the node from its secrets.toml
```

How a definition is applied per job (items marked *spike* are verified before implementation, see §15):

| | Codex (`codex app-server`) | Claude Code (user's `claude -p`) | ACP agents |
|---|---|---|---|
| Model, effort | `thread/start.model`, `turn/start.effort`; without a model in the definition or the dispatch the newest Sol in `model/list` | `--model`, `--effort`; without a model `sonnet` | `session/set_config_option`, if the agent offers the option |
| Instructions | `developerInstructions` | `--append-system-prompt-file` | `session/new.systemPrompt` if the agent advertises it, otherwise prepended to the first prompt |
| MCP | `-c mcp_servers.<name>…` with `default_tools_approval_mode="approve"` (otherwise MCP calls are rejected under the `never` approval policy); servers of Codex's effective configuration that are not part of the job get `enabled=false` (`config/read` from the job's working directory, so user, system, managed and trusted project layers count as Codex loads them) (bare TOML keys — quoting the name creates a new, invalid entry); ChatGPT apps and plugins are switched off (`features.apps/plugins/computer_use=false`, `apps._default.enabled=false`, `plugins._default.enabled=false`) | always `--mcp-config <job file> --strict-mcp-config` (an empty table without servers), so the user's, the project's and plugins' servers stay off; secrets as `${QARIG_MCP_<SERVER>_<VAR>}` references that Claude Code expands from its environment, and every other `env` or `headers` value holding `$` passed the same way as literal text, so that Claude Code's `${VAR}` expansion never reads the node's environment (a `${` in `command`, `args` or `url` is refused); the job's servers pre-approved with `--allowedTools mcp__<server>__*` | `session/new.mcpServers` |
| Skills | `skills/extraRoots/set` plus a `skill` input item | copied into a plugin directory `plugin/` of the job (`qarig-job`), `--plugin-dir` (skills are named `qarig-job:<skill>`) | placed where the agent looks in the working dir |
| Session id | from `thread/start` | chosen up front with `--session-id` (UUID v5 of the node instance and the lease epoch) | `sessionId` |
| Verdict | `turn/start.outputSchema` | `--json-schema` (`structured_output` in the result message) | last message in a fixed format |
| Usage | per request: the rollout's `token_usage_record` lines (read after the job); total: the protocol's token totals; telemetry for cross-checking | per request: the `claude_code.api_request` telemetry events, keyed by `request_id`; total: the `result` message's `modelUsage`; transcripts are uploaded, not parsed ([ADR 0023](adr/0023-m1b-claude-code-telemetry-and-usage.md)) | `usage_update` (context only); per request from the agent's own telemetry where it has it |
| Permissions | `approvalPolicy`, `sandbox`; `-c sandbox_workspace_write.writable_roots=[]` and `.network_access=false`, so the user's or a project's configuration cannot widen `workspace-write`; the sandbox `thread/start` reports is checked | `--permission-mode` and an allow-list of built-in tools (`--tools`), [ADR 0023](adr/0023-m1b-claude-code-telemetry-and-usage.md): `dontAsk` with reading, planning and subagent tools; `acceptEdits` adds file edits, and Bash in Claude Code's sandbox on macOS and Linux (none on native Windows, which has no sandbox); `bypassPermissions` for `full-access`; no network tools below it; `system/init` is checked; a `workspace-write` job is refused (`policy_denied`) when settings Claude Code knows (managed, user, the workspace's project and local) list `permissions.additionalDirectories` or allow file edits outside the workspace | permission requests answered per definition |

- Each job gets its own directory. Codex runs one app-server process per job and keeps the machine's normal login.
- Skills reach the node as bundles (blobs the hub packs from `skills/<name>/` in its data directory). The node fetches
  them while preparing the attempt, caches them by digest and unpacks each into the job directory's
  `skills/<name>/`, refusing links, paths that leave the directory, names that mean another file on Windows (device
  names such as `CON`, a trailing dot or space, `:`) on every platform, more than 64 MiB or 4096 files, a missing
  `SKILL.md` and, on Windows, paths too long for programs (development §4); the runtime takes them from there.
- **Workspaces.** A job runs in a directory the dispatch names, or (M2) in a repository the nodes register under a name
  (`[repos.<name>]`): by default in a new git worktree at the branch, tag or commit the dispatch asks for, on request in
  the registered checkout itself. Dispatchers need not know where a machine keeps the repository. The node asks the
  remote which refs it has and fetches only the one it needs, never prompts for a login (git, credential helpers and ssh),
  and runs no hooks, neither of the repository nor of the configuration (`hook.<name>.command`). The owner's
  `remote.origin.fetch` is not applied, since it may write into their own branches. The owner's checkout gets objects, the fetched remote-tracking branch or tag, git's record of
  the worktree and, for code that was sent along with a job, refs below `refs/qarig/local/` that go with the worktree, nothing else. Fetching and creating run one at a time per repository and may take 15 minutes. A
  worktree of a job whose agent never started is removed at once; a later job can run in any other one by its path
  while it is there. When worktrees go is in §9.7.
- After start, the node checks `mcpServerStatus/list` and refuses to run the job if any MCP server other than the job's
  own is active. Without the switches above, a ChatGPT-logged-in Codex loads its apps connector (about 300 tools,
  including payment and deployment tools) into every job. Codex 0.180 also lists switched-off servers (the desktop
  app's `node_repl`, for example), so a listed server counts as active unless its `runtimeStatus` is `disabled` or
  `config/read` in the job's Codex says `enabled = false`.
- An agent with `user_plugins = true` is the exception: it runs with the plugins and MCP servers of the node's own
  Codex configuration, for example Codex's computer use, which tests of graphical programs need. ChatGPT apps stay
  switched off. It needs Codex and `full-access`, and only nodes with `[policy] allow_user_plugins` run it. The switch
  is all or nothing, because Codex loads plugins that no configuration names and that cannot be switched off one by one.
  The check after start then accepts the user's servers, records them with the session (`session_info.activeMcp`), and
  still fails the job when the server of ChatGPT apps (`codex_apps`) is active.
- Prompts are always passed on stdin: Claude Code's variadic flags (`--allowedTools`, `--mcp-config`) swallow a
  trailing positional prompt.
- The Claude Code column follows the CLI reference and the TypeScript declarations of Anthropic's Agent SDK
  (`@anthropic-ai/claude-agent-sdk` 0.3.357, which bundles Claude Code 2.1.357), checked on 2026-12-23
  ([validation.md](validation.md#claude-code-documentation-check-2026-12-23)); spike S5 confirmed `--session-id`,
  `--mcp-config` with `--strict-mcp-config`, `--plugin-dir` loading, prompts on stdin and `is_error` against the real
  CLI. The project's spikes and tests do not run the `claude` CLI ([ADR 0018](adr/0018-claude-code-without-real-cli.md)).
- A Claude Code job gets a settings file of its own (`--settings`, which ranks above user, project and local settings
  and below managed ones) whose `env` sets `DISABLE_AUTOUPDATER=1`, `DISABLE_ERROR_REPORTING=1` and the job's
  telemetry variables, including every signal's own endpoint, protocol and headers (settings merge `env` by key, and a
  per-signal variable in the user's settings would otherwise win over the generic one and send the job's telemetry
  elsewhere; Claude Code ignores these variables in project and local settings); the same variables are set in its process, where inherited `OTEL_*` variables (compared
  without regard to case) are removed. For
  `workspace-write` on macOS and Linux it also switches on the sandbox (`enabled`, `autoAllowBashIfSandboxed`,
  `allowUnsandboxedCommands = false`, `failIfUnavailable`) without network domains.
- A `read-only` or `workspace-write` job loads no settings of the repository it works in (`--setting-sources user`;
  [ADR 0030](adr/0030-review-findings.md)). `claude -p` runs a project's hooks, `apiKeyHelper` and plugins also in a
  directory nobody trusted, and not in the sandbox, and a job works on whatever commit it is given. With the settings go
  the project's skills, commands, subagents and `CLAUDE.md`; the job's instructions tell the agent to read `CLAUDE.md`, `.claude/CLAUDE.md` and
  `.claude/rules/` itself. The user's own and managed settings load as before. A `full-access` job, which could run all of
  that itself, loads everything.
- In `acceptEdits` mode Claude Code approves edits in the working directory and in `permissions.additionalDirectories`
  by itself, and allow rules from every settings layer apply. So while preparing a `workspace-write` job the runtime
  reads the settings files Claude Code knows (the project's too, although the job should not load them: whether the real
  CLI leaves them out has not been checked, ADR 0018): the platform's managed settings, `settings.json` in the
  configuration directory, the workspace's `.claude/settings.json` and `.claude/settings.local.json`, on macOS and
  Linux also the repository root's; never credential files. It refuses the job with `policy_denied`, naming the file
  and the key, when one lists additional directories or an allow rule for `Edit`, `Write`, `NotebookEdit` or
  `MultiEdit` that names no path, an absolute path (`//path`, a drive or UNC path), the home directory (`~`), a `..`
  component, or, in user or managed settings, a `/path` (which starts at the configuration directory there, not at the
  workspace). On macOS and Linux, where its Bash runs in Claude Code's sandbox, it is also refused when a layer lists
  `sandbox.excludedCommands` (those commands run outside the sandbox), a `sandbox.filesystem.allowWrite` entry outside
  the workspace (absolute, `~`, a `..` component, or, in user or managed settings, a relative path, which starts at the
  configuration directory there), or, in user or managed settings, `sandbox.filesystem.disabled`. A settings file
  that cannot be read as JSON refuses it too. Rules relative to the workspace are fine;
  `read-only` (`dontAsk` without edit tools) and `full-access` jobs are not checked. Managed settings delivered by
  other means (MDM, the registry, the server) are not read. `doctor` reports the same findings for the local node's
  workspace roots.
- Claude Code reports its session in `system/init`, which may come after the first prompt; the runtime reports it
  (`session_info`, §8) and checks it whenever it arrives: a permission mode other than the one asked for (managed
  settings can force one), or an active MCP server that is not the job's, interrupts the turn and ends the attempt as
  `infra_error`.
- The ACP column follows the specification (checked 2026-12-22); spike S7 exercises it with a real agent before
  the runtime is written.
- Every dispatch stores an immutable snapshot (full prompt, definition, content hashes of skills and MCP config) and an
  environment fingerprint (§9.6).
- Unattended approval requests are answered automatically from the definition; anything beyond it is denied and recorded
  as a step. Nothing waits for a human.

## 5. Scheduling

- Filter nodes: the node the dispatch names, if it names one; online; runtime installed and logged in; the runtime runs
  skills (`capabilities`, §8) if the agent has any; platform and labels match; resources present; the registered
  repository the workspace names; a node that allows the user's plugins if the agent uses them; not draining; quota left;
  under the concurrency limit. Order by quota (nodes that only have credits left come last), then by priority (the hub's
  own machine is lowest), then by fewest running jobs. The named node is compared with the name from the node's token, not
  with a label, which nodes choose themselves.
- Requirements that no node can ever satisfy fail at dispatch time with a list of nodes that have the resource.
- **The node is authoritative for resources.** The hub's lease is intent; on `start_job` the node probes again and replies
  `job_rejected` if the resource is busy, and the hub requeues. Commands carry a lease epoch; nodes reject stale epochs.
- **Rejections are handled by reason** (protocol §7.3): temporary ones (busy, capacity, draining, disk, a repository
  that cannot be fetched now) wait for that node's next heartbeat, and when the node rejects the job again also for a
  wait of 15 s that doubles with each further rejection in a row, up to 10 minutes; lasting ones (missing resource or
  runtime, policy, workspace, invalid request) keep that node away from the job, and a job no node is left for ends as
  `infra_error`, so one machine does not reject the same job at every heartbeat.
- **Quota.** Nodes report the quota of their agent accounts in heartbeats and, while a job runs, as events. They ask Codex
  for it before they connect (for at most 15 s), after every job and every 10 minutes while idle, which starts no turn;
  Codex's updates during a job say only what changed and are merged into what is known. Claude Code cannot be asked, so
  its limits come from its last job. Only windows of
  the account's main limit count, and only until they reset, or for 30 minutes when no reset time is known. A node whose
  window is used up gets no new jobs of the runtime until it resets, unless the account has credits, when the node is
  ranked last; one at its spending limit gets none, credits or not. A waiting job says so, with the reset time
  (`waitingFor.reason = quota`). Not knowing the quota keeps no node away. A hub that just started uses the last quota it
  stored until the node's first heartbeat.
- **Draining and forgetting nodes.** `node drain` keeps new jobs off a node until `node resume`; it is stored apart from the
  connection's pause. `node forget` revokes the token, ends the node's attempts as `lost`, and ends the queued jobs that
  no other node can run, with the reason.

## 6. Node protocol

The node protocol is the adaptation point for "how we reach agents" ([ADR 0017](adr/0017-adapter-points.md)). It is
specified in `docs/protocol.md` with JSON Schemas and a conformance test suite; future bridges (for example to
cc-connect or Orca) speak this protocol.

- **Connection and authentication.** Nodes dial the hub over WebSocket on 7601. Hub and node authenticate each other
  with HMAC challenges over the node token; neither side changes state before both are authenticated. Node identity
  comes from the token, never from a self-reported name; events must refer to attempts assigned to that node (job,
  attempt and lease epoch). The hub stores derived keys only, in a user-only file outside its database. `node install`
  reads the token from a file or stdin, never from the command line. Both sides send instance IDs; a changed instance
  (new data directory) triggers reconciliation before new work is assigned. A hub restored from a backup cannot rely on
  its instance id (it is restored too): nodes report their acknowledgement position, highest lease epoch and highest job
  id, and a hub that sees values beyond its records records the lost events, raises its counters, takes a new instance
  id and reconciles, assigning no new work to any node until it has reconciled with every node (or they are lost). Then it
  ends the jobs from before the restore that are still queued as `lost` instead of running them, since nodes forget jobs
  they have reported (§7, "Backup and restore"). Lease epochs come from one
  hub-wide counter, so an epoch identifies an attempt on a node even when a restored hub hands out a job id again.
- **Node → hub: outbox.** Events go into a local SQLite (WAL, `synchronous=FULL`) outbox committed in batches (every 128
  events or 100 ms); acknowledged rows are deleted in chunks of at most 1,000 to keep write locks short on slow disks.
  Each event carries `(stream_id, generation, seq)`. The hub inserts with `UNIQUE(node, stream_id, seq)` and sends a
  cumulative ack after commit. Lifecycle events have priority over telemetry and large output; backlog limits drop
  telemetry first, then large output bodies (keeping summaries), never lifecycle events. Every event has a size limit
  (free text in lifecycle events is cut), and an event the hub cannot read or apply is stored unapplied and
  acknowledged: no single event stops the stream. Heartbeats, probes and node info are not queued — only the latest is
  sent.
- **Hub → node: state reconciliation, not command replay.** Nodes report their attempts, from the moment they receive
  `start_job`, in the handshake and in every heartbeat; on a new connection the hub compares with its desired state
  and re-sends what is missing. A repeated `start_job` changes nothing on the node. Commands carry the attempt number
  and lease epoch; nodes reject stale ones, so a node that reconnects after hours never starts a job that has since
  timed out or been reassigned.
- **Large payloads** (skill bundles, raw output, transcripts) go through a separate resumable HTTP endpoint,
  content-addressed; the message stream carries references only. Frames, attachments, jobs and nodes have byte limits.
- **Versions.** Incompatible nodes may still upload their backlog but receive no new work. Unknown event kinds are
  archived, not rejected.

| Hub → node | Node → hub |
|---|---|
| `start_job` (attempt, lease epoch, definition snapshot, bundle refs), `stop_job`, `collect` (raw output, transcript, telemetry archive), `probe`, `config` | `job_accepted`, `job_rejected` (reason), `job_started` (session id, process info, quota at start), `session_info` (CLI version, served model, billing mode, account HMAC, environment fingerprint, active MCP servers), `step`, `usage`, `usage_totals`, `usage_summary` (a usage source is complete), `rate_limit`, `otel`, `artifact`, `job_finished` (outcome, verdict, quota at end) |

## 7. Execution semantics

See [ADR 0015](adr/0015-execution-semantics.md).

- **At most once per attempt.** The node prepares an attempt (bundles, working directory, launch plan, secrets) before
  it accepts it; only then does it commit `launching(job, attempt, lease_epoch)` together with `job_accepted`, and
  after spawning it records the process id and creation time. After a node crash, an attempt with `launching` but no
  end is indeterminate: the node confirms the process tree is gone and reports `lost`. Nothing is retried
  automatically; the orchestrator decides.
- **One program per data directory.** The hub and the node program each hold an operating system file lock on their
  data directory, so a second node program cannot share the outbox and mistake the first one's agents for crash
  leftovers; the hub keeps one connection per node.
- **Process trees die with the node.** On Windows, every agent runs in a Job Object with kill-on-close (`process-wrap`);
  on macOS and Linux the node records the process group and, after a restart, kills it after checking the boot and the
  creation time. Every agent process carries an attempt marker in its environment: on Unix it finds the processes of
  an attempt whose pid was not recorded yet, and a process group whose leader is gone is only killed when its members
  carry the marker. Codex runs every command in a process group or session of its own (`setpgid`, `setsid`), so on
  Unix the node also ends and watches a tree by its marker, which qarig forces into the commands' environment
  (`shell_environment_policy.set`); a process that drops its environment is not tracked (cgroups on Linux are a
  later option). A tree the node cannot end by its deadline is reported with `treeGone: false`; its resources stay busy.
- **Who is authoritative.** The hub owns intent and history (assignment, stop requests, leases). The node owns execution
  facts (running or not, resource occupancy, how it ended). On disagreement, execution facts win, until the hub has
  decided a job's end: a job ended as `lost` (node offline beyond the threshold) keeps that outcome once waiters were
  woken, and a later report from the node is recorded on the attempt.
- **States.**

```text
queued ─► assigned ─► running ─► completed | agent_error | infra_error | quota_exhausted | timeout
   │         │  └ rejected ─► queued (infra_error when no node is left)
   │         │                               └ node offline beyond threshold ─► lost
   └─────────┴── stop ──► stopping ──► stopped (also when the node, connected, reports it never accepted it)
                                    └► lost (the node had accepted it and never reported an end, or stayed
                                             offline beyond the threshold, so whether it accepted is unknown)
```

- `job_finished` (process tree confirmed gone) releases the lease and wakes waiters; transcript collection continues
  independently. Events arriving after the end are stored but do not change state. When a stop and a finish race, the
  node's report of how it ended wins and the stop request is recorded separately.
- **Time.** Events carry node time and node boot id; the hub records receive time and estimates clock skew from
  heartbeats. Durations use node time; "quiet for N minutes" only counts while the node is online.
- **Backup and restore.** A backup is a copy of the data directory without `node/`, made while the hub is stopped (or
  of the database with SQLite's own backup). After putting it back, the hub is started once with `up --after-restore`.
  It then waits for every node (at most `lost_after_s`), takes over the attempts nodes still run, and ends every job from
  before the restore that is still queued as `lost`: whether it ran since the backup cannot be known, and running it a
  second time is worse than asking the dispatcher. Jobs dispatched after the restore wait and then run. A hub started
  without the option does the same as soon as a node shows that records are missing, but until then it can run such a
  job again (protocol §7.1).
- **Idempotent dispatch** via `client_request_id`. **Upgrades** (M2) via `node drain --wait` and `node install` of the new
  binary, later `self-update` (v0.1.0): the old program is stopped, the node's database backed up, the old files renamed,
  the new ones put in place and started; if the new program does not become ready, program and database go back together.

## 8. Runtimes

See [ADR 0012](adr/0012-write-runtimes-directly.md).

```rust
#[async_trait]
pub trait Runtime: Send + Sync {
    fn id(&self) -> RuntimeId;                                   // may carry a parameter, e.g. acp:gemini
    fn capabilities(&self) -> RuntimeCapabilities;               // skills, telemetry, structured verdict; default none
    async fn detect(&self) -> RuntimeInfo;                       // installed, version, login, billing mode
    async fn quota(&self) -> Option<QuotaSnapshot>;
    async fn prepare(&self, job: &JobSpec, dir: &JobDir) -> Result<LaunchPlan>;
    async fn start(&self, plan: LaunchPlan, io: SessionIo) -> Result<Box<dyn AgentSession>>;
    async fn resume(&self, plan: LaunchPlan, previous: &SessionRef, io: SessionIo)
        -> Result<Box<dyn AgentSession>>;                         // a new attempt continuing a session (M3)
    async fn collect(&self, session: &SessionRef) -> Result<Vec<Artifact>>;
    fn transcript_usage(&self, session: &SessionRef, artifact: &Artifact, bytes: &[u8])
        -> Option<TranscriptUsage> { None }                       // per-request usage in a collected file (§9.2)
    fn telemetry(&self) -> Option<Arc<dyn TelemetryMapper>> { None } // reads the agent's OTel (§9.1)
    fn fingerprint_inputs(&self, job: &JobSpec) -> Vec<FingerprintInput> { vec![] } // hashed files (§9.6)
}

#[async_trait]
pub trait AgentSession: Send {
    fn session_id(&self) -> &str;
    async fn send(&mut self, prompt: &str) -> Result<()>;
    async fn interrupt(&mut self) -> Result<()>;
    async fn on_request(&mut self, req: AgentRequest) -> Result<Decision>; // approvals and questions, answered per definition
    async fn dispose(self: Box<Self>) -> Result<()>;                       // ends the whole process tree
}
```

`capabilities` says what the node can do with the runtime; the node reports it per runtime in `node_info` (protocol
§8.1), and the hub offers a job whose agent has skills only to a node whose runtime reports skills (§5). Codex reports
skills and a structured verdict.

Once a session knows its details, it sends `SessionEvent::SessionInfo`: the CLI version, the model that serves it, the
billing mode, the account id (which the node turns into an HMAC and never sends) and a report of what the agent says it
loaded. Codex sends it after `mcpServerStatus/list` while starting: every listed MCP server with its status and tool
names, and a digest of the effective configuration `config/read` returned while preparing, secrets masked. Claude
Code sends one as soon as it started (the CLI version and the billing mode detection found: `claude auth status` and
the API key variables), and another when its `system/init` message arrives: the version, the model, the MCP servers
that are not switched off, and a report of its tools, MCP servers with status, plugins, skills and subagents (names
only, sorted), model, permission mode, output style and API key source. Its account id comes with its telemetry. `fingerprint_inputs` names the agent's configuration files
for the environment fingerprint (§9.6), each with a label instead of its path and the format it is masked in: for
Codex `CODEX_HOME`'s `config.toml` (without its `projects` table, which lists every folder the user trusts; its
effect on the job is in the effective configuration), `AGENTS.md` and `skills/`; for Claude Code its configuration directory's
`settings.json`, `CLAUDE.md`, `rules/`, `skills/` and `agents/`, the platform's managed settings
(`managed-settings.json`, `managed-settings.d/`, `managed-mcp.json`) and the workspace's `.claude/settings.json`,
`.claude/settings.local.json`, `CLAUDE.md` and `.mcp.json`. Never credential files.

Every runtime does two things:

1. **Archive the agent's raw output** byte for byte (`protocol.ndjson`, with node receive time) and upload it as an
   attachment. This is what makes re-parsing possible when vendor formats change.
2. **Parse leniently into steps.** Known fields are parsed, unknown ones kept; a parse failure is recorded and never
   fails the job.

| | End of turn | Interrupt | Versions |
|---|---|---|---|
| Codex | `turn/completed` (`interrupted` when stopped) | `turn/interrupt`, then close stdin and wait for exit (killing loses the final telemetry flush); end the tree only after a grace period | Types written from the JSON Schema published in openai/codex, only the fields we need; `doctor` compares with the installed CLI's `generate-json-schema`; unknown versions warn, never refuse. The node must find the Codex the user actually runs (on Windows inside the Codex app package, not on `PATH`; on macOS bundled with the ChatGPT app, possibly next to a stale copy in `~/.local/bin`); older versions sharing `~/.codex` with newer ones fail, so the newest is used and `doctor` warns about duplicates |
| Claude Code | `type: "result"`; success from `is_error` (`subtype` can be `success` while it is `true`); a rejected `rate_limit_event` in the turn makes it `quota_exhausted`; usage totals from `modelUsage` summed over models | stream-json control request `interrupt` (`{"type":"control_request","request_id":…,"request":{"subtype":"interrupt"}}`, from the SDK declarations; streaming input mode only, which is the mode used); the turn ends with `error_during_execution`; if it has not ended after a grace period, the node closes stdin and ends the process tree | the `claude` the user installed: on `PATH` (on Windows `claude.exe` before `claude.cmd`), in `~/.local/bin` or in npm's global directory, the newest wins and duplicates warn, never the desktop app's own copy; `--version` (older than the followed CLI version warns) and `claude auth status` (cached for a minute); `doctor` shows the Agent SDK type version followed; warn when `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN` switches to API billing |
| ACP | `stopReason` of `session/prompt` (`end_turn`, `max_tokens`, `max_turn_requests`, `refusal`, `cancelled`) | `session/cancel` notification; the turn ends with `cancelled`, or the process tree is ended after a grace period | official Rust SDK, current major version |

The crates.io packages named `codex-app-server-protocol` and `codex-protocol` are published by a third party and are
not used. Agents other than Codex and Claude Code are added by speaking ACP; there is no separate adapter protocol.

## 9. Data

See [ADR 0016](adr/0016-data-model.md).

### 9.1 Sources and keys

| Source | How |
|---|---|
| Job records | written by the hub |
| Raw agent output (`protocol.ndjson`) | archived by the node, uploaded as an attachment |
| Agent OpenTelemetry | enabled per job; one receiver endpoint per job, so data is attributed by endpoint |
| Native transcripts | collected by the node; read incrementally by file offset because resumed sessions append |

Keys: job, attempt, agent session id (chosen up front for Claude), node, definition hash, environment fingerprint hash.
Claude telemetry gets the resource attributes `qarig.job_id` and `qarig.attempt` through
`OTEL_RESOURCE_ATTRIBUTES`, set in its environment and in the `env` of its per-job settings file
([ADR 0023](adr/0023-m1b-claude-code-telemetry-and-usage.md)). Codex gets both through the same environment variable
(Codex 0.179 rejects `otel.resource_attributes` via `-c`). Its exporters are set per job:
`-c otel.exporter={otlp-http={endpoint="<endpoint>/v1/logs",protocol="binary"}}`, the same for
`otel.metrics_exporter` with `/v1/metrics`, `otel.trace_exporter="none"` and `otel.log_user_prompt=false`; analytics
stay off. Spike S1 verified this shape with `protocol="json"`; `binary` (protobuf) is to be confirmed with a real
Codex at the end of M1b. Without an endpoint (`[node] telemetry = false`, or a receiver that could not start) all
three Codex exporters are `none`, while a Claude Code job gets no OpenTelemetry variables of qarig's own: its
telemetry follows the user's own Claude Code settings, which qarig leaves as configured
([ADR 0023](adr/0023-m1b-claude-code-telemetry-and-usage.md)). Either way the `OTEL_*` variables the node inherited
are removed from the agent's environment, so that a per-signal endpoint from the user's environment cannot send the
job's data elsewhere.

**Telemetry receiver.** The node serves OTLP over HTTP on `127.0.0.1` (any free port), unless `[node] telemetry =
false` in `node.toml`. While it prepares an attempt it opens an endpoint for it, `http://127.0.0.1:<port>/otlp/<token>`
with a random 32-byte token (`JobSpec.telemetry`), and the runtime points the agent's exporters there; they add
`/v1/logs`, `/v1/metrics` and `/v1/traces`. Records belong to the attempt whose endpoint they arrive on, whatever they
say. The receiver takes protobuf (JSON-encoded metrics from a single short turn reached 845 KB) and tolerates JSON,
decompresses `Content-Encoding: gzip`, refuses bodies above 4 MiB (also once decompressed) and answers an unknown
token with 404; otherwise it answers like a collector, with an empty `Export*ServiceResponse`. There is no gRPC. Each
request is

1. appended to the attempt's `otel/otlp.bin`, decompressed, with the values of personal attributes and known secrets
   masked (format in [data model §3.2](data-model.md#32-what-happened-inside-an-attempt)), up to 256 MiB per attempt;
   beyond, requests are no longer archived (one notice) but still read;
2. sent as `otel` events with the attributes the runtime allows (§9.7, [protocol §8.3](protocol.md#83-events-event_batch-envelopes-tagged-by-kind));
3. read by the runtime (`Runtime::telemetry`): API requests become `usage` records of source `otel`, and an account id
   becomes `session_info.accountHmac`, sent when the endpoint closes; when the attempt's records name different account
   ids, none is sent, but a `telemetry_accounts_differ` notice (§10). Codex: `codex.sse_event` records of completed
   responses, with ids derived from `conversation.id` and the position, and `user.account_id`. Claude Code:
   `claude_code.api_request` events keyed by their `request_id` (derived from `session.id` and the position when
   missing), and `user.account_uuid`.

The endpoint is closed 10 seconds after the attempt ended, so that the agent's last export still arrives (Codex sends
its last metrics only when it exits gracefully). Then the node reports the source complete (`usage_summary`) and
`collect {otel}` uploads the archive as an `otel` artifact.

### 9.2 Usage: one row per API request

Deduplicated by `(source, request_id)`. The usage of record is, for Codex, the rollout's `token_usage_record` lines,
keyed by `response_id`, which the node reads after it uploaded the rollout (`Runtime::transcript_usage`); for Claude
Code, its `claude_code.api_request` telemetry events, keyed by `request_id`
([ADR 0023](adr/0023-m1b-claude-code-telemetry-and-usage.md)). Codex telemetry has no request id and is matched to
rollout records by conversation id, order and token values, for cross-checking and latency only. Normalised columns:
`input_uncached`, `cache_read`, `cache_write`, `output`, `reasoning` (nullable, part of output), `model_requested`,
`model_served`, `raw_usage_json` — this is where vendors' different definitions of "input" are reconciled. Cumulative
totals (Codex protocol totals, Claude Code's `modelUsage`) are stored separately for reconciliation only. Codex
`input_tokens` include cached tokens, so `input_uncached = input - cached`; the Anthropic API's `input_tokens` exclude
cache reads and writes, so for Claude Code `input_uncached = input_tokens`, `cache_read = cache_read_tokens` and
`cache_write = cache_creation_tokens`.

Reconciliation (measured in spike S4; [data model §4](data-model.md#4-usage-one-row-per-api-request)) is a pure
function of what the hub stored for an attempt, recomputed whenever its usage, totals, source reports
(`usage_summary`), end or dropped usage markers arrive, so arrival order does not matter. Once the attempt ended and
its source of record is complete, the authoritative rows must equal the cumulative totals exactly, class by class.
For Codex, the rollout records must add up to the rollout's own running total (the last record's
`thread_token_usage`), and the protocol totals must equal that sum or lag it by whole records, as a stopped turn
leaves them. A dropped record is a mismatch. Matched telemetry requests become `cross_check`; unmatched ones, such as
the small background request S4 found, stay auxiliary and are not billed to the job. A mismatch is recorded on the
attempt (`usage_reconciled = 0` with the details), never corrected. ACP itself reports only `usage_update` (context used and size, optionally cost);
per-request usage for an ACP agent comes from its own telemetry or transcripts where it has them.

### 9.3 Tables

`tasks`, `jobs`, `attempts` (outcome, self-reported verdict, environment fingerprint, quota snapshots at start and end,
concurrent jobs on the same account), `agent_defs` (append-only), `sessions` (CLI version, billing mode, account HMAC),
`turns`, `steps` (node time, receive time, parser version, source offset), `usage_requests`, `rate_limits`,
`otel_events` (allow-listed attributes), `evaluations` (append-only: human / script / LLM judge, versioned rubric),
`cases`, `experiments`, `assignments`, `price_book` (valid-from/valid-to), `node_snapshots`, plus operational tables.
The schema is versioned and documented in `docs/data-model.md` as a public contract. `qarig reprocess`, which
rebuilds derived tables from the raw archive, is planned for later.

### 9.4 Experiments

Experiments are created first (hypothesis, primary metric, guardrails, planned sample size); the hub generates and
persists assignments before dispatching. Variants of the same case run on the same node in blocks, in randomised or
ABBA order, spread over time; deviations are recorded with reasons. `qarig exp check` tests for sample-ratio
mismatch and reports A/A runs.

### 9.5 Metrics catalogue

`docs/metrics.sql` (versioned views): outcome and verdict metrics, five token classes and estimated cost with price-book
version, quota deltas (only valid without concurrency), queue/wall/API/tool/approval-wait times, time to first token,
API retries, turns, requests, tool calls and errors by kind, compactions, peak context, files changed, and experiment
health (planned vs valid per arm, deviation rate, error rate).

### 9.6 Confounders

Each attempt records an environment fingerprint ([ADR 0023](adr/0023-m1b-claude-code-telemetry-and-usage.md)): a JSON
object of labels, digests, sizes, counts and names, never file contents or the user's paths, and its SHA-256 digest
under the domain `qarig env fingerprint v1` ([protocol §1.1](protocol.md#11-canonical-json)). The node gathers it
while the agent starts and sends it in `session_info` once the session reported what it loaded (§8):

| Part | Content |
|---|---|
| `qarig`, `os`, `runtime` | qarig's version, the platform and architecture, the runtime |
| `cli` | the CLI version and `executablePathHmac`, `HMAC-SHA256(welcome.accountHmacKey, the executable's path)`, computed like an account's HMAC: the same on every node of the installation, and not reversible by trying user names as a plain digest of a path such as `C:\Users\<name>\...\claude.exe` would be; left out when the node has no key (a hub of protocol 1.0) |
| `git` | the workspace's commit and branch, read from its git directory without running git (`HEAD`, loose refs, `packed-refs`, a worktree's `.git` file and `commondir`; left out for refs in the reftable format), and the numbers of changed and untracked files (`git status --porcelain=v2`, 10 s timeout, left out when `git` fails or does not answer); the part is left out when the workspace is not in a repository. `git status` runs with the repository's configuration, as the node's user and outside the agent's sandbox, also for `read-only` jobs. Which repository that is, is settled before the agent runs, in a worktree of the node's always the registered one (§10); it runs with `core.fsmonitor` and the untracked cache switched off and without optional locks (§10) |
| `inputs` | the runtime's `fingerprint_inputs` (§8): a file as `{label, sha256, size}`; a directory as `{label, sha256, files, entries}`, its files' relative names with digests and sizes (sorted, at most 200 listed, the digest covers all; links are named, never followed); `missing`, or an `error` (`unparsable`, `unreadable`, `too_large` above 8 MiB) without a digest |
| `report` | what the agent says it loaded (§8) |

Secrets are masked before anything is hashed, so that changing a secret does not change the fingerprint and no digest
of a secret leaves the node: TOML and JSON files are parsed, every value under a key named `env`, `headers` or
`http_headers`, or a key containing `token`, `key`, `secret` or `password` (without regard to case), becomes
`<masked>`, known secret values are masked, and the canonical JSON is hashed. A file that does not parse gets no
digest. Plain text is hashed with known secret values masked. Credential files (`auth.json`, `.credentials.json`) and
`.env` files are never read. Experiment mode disables Codex cross-session memory and records that it did.

### 9.7 Scope and privacy

- By default only jobs dispatched by qarig are captured. Per node, two opt-in switches collect *all* agent sessions:
  metadata and usage, and full text. Non-dispatched sessions are stored separately with their origin. Only session
  directories are read; credential files (`~/.claude/.credentials.json`, `~/.codex/auth.json`) never are.
- Telemetry attributes are allow-listed per runtime ([data model §3.3](data-model.md#33-usage-quota-and-telemetry)), and
  log record bodies leave the node only where the runtime allows. Attributes that identify people (`user.email`,
  `user.id`, `user.account_id`, `user.account_uuid`, `organization.id`, `enduser.*`) never leave it, whatever a runtime
  allows; in the uploaded telemetry archive their values are masked. Accounts are stored as HMACs with a
  per-installation key, computed on the node. Known secret values are replaced before data leaves the node. Files
  are removed by age: the hub's copies of raw output, transcripts and telemetry after `[hub] keep_files_days` (30), job
  directories on the nodes after `[node] keep_job_dirs_days` (7) once the hub has their files, or after two weeks
  without, with a notice on the job. Database rows stay until `qarig purge` (planned) deletes them by age or job.
- **Worktrees** are removed `[node] keep_worktrees_days` (7) after the last job in them ended, and only when nothing in
  them would be lost:
  - no file is untracked, apart from those the `.gitignore` files in it ignore, such as build output, which go with it;
    what only the user's ignore file or `.git/info/exclude` hides keeps the worktree;
  - `git status` shows no change, and neither does a comparison of every file's content with the commit, which also finds
    an edit that restored size and time;
  - every commit in the reflog of its `HEAD` can be reached from a branch, tag or remote-tracking branch, or was sent along with a job;
  - there are no submodules, no repository, worktree or mounted disk inside, no lock and no unfinished git operation;
  - it still belongs to the repository registered under its name. That is checked before any command that reads files,
    because an agent can rewrite the worktree's `.git` file and so choose the filters git runs;
  - no job uses it, and the node could end the processes of every job that did. Otherwise it stays until the machine
    restarts, because on no system can the node tell for certain that none is left.

  Whatever cannot be checked keeps a worktree, and `doctor` lists those that stay with the reason. The node marks and
  renames the worktree first (on Windows that fails while a program uses it), deletes it without following links, and then
  removes git's record of this one worktree; it never runs `git worktree prune`, which would also drop the owner's
  worktrees on a disk that is not there. Only directories recorded in `node.db` are touched. A file
  `.qarig-worktrees` marks the worktree root: without it the node takes the root's disk to be away, forgets nothing
  and creates nothing there.
- **Ages.** The node looks when it starts and every hour, the hub every hour. Something is old only when two looks an hour
  apart both find it old, so a system clock that jumps ahead for a moment removes nothing. The first look after a start
  removes nothing for its age.
- **Room on the hub.** The hub refuses files that would leave its disk less than 1 GiB or exceed 64 GiB per node or 16 GiB
  per job, counting only what it still stores. It asks nodes for missing files again every hour for two weeks, while it
  has room, and says on the board and in `doctor` when it has not.
- Reported costs are client-side estimates; for subscription users the real cost is quota.

### 9.8 Analysis

v0.1 has no export step: DuckDB reads the SQLite database directly (`ATTACH 'qarig.db' (TYPE sqlite)`), as do pandas
and Polars.

## 10. Security

See [ADR 0014](adr/0014-security-boundary.md).

| Threat | Mitigation |
|---|---|
| Processes on a remote node (including prompt-injected agents) calling the API | API on loopback 7600 only, never tunnelled; token required (file readable only by the user) |
| Agents on the hub's machine calling the API | not prevented: they run as the user who can read the API token (`QARIG_JOB_ID` only prevents accidental recursion). Documented; recommended: no `full-access` agents on the hub's machine, or the hub under a separate system user |
| Agents reading their node's token | not prevented: an agent can impersonate its own node (forge events for its node's attempts, report false resources). The hub only accepts events for attempts assigned to that node; documented. A heartbeat alone does not make the hub adopt an attempt of a queued job: it adopts an attempt it does not know only with a sign that it lost state (at that connection, or at an earlier one while it still waits to reconcile with the node), when the node meets the job's lasting requirements and when the epoch is not above the highest the node reported then (protocol §7.2, [ADR 0024](adr/0024-m1b-hub-hardening.md)). An agent that connects with the token can still report values that make the hub find it lost state (recorded in `hub_meta` and logged) and then take over a queued job that its node could run anyway |
| Another system user listening on the API port while the hub is down, receiving the token from the CLI or the MCP server | before every request that carries the token, the CLI, the MCP server and `doctor` send a fresh challenge to the health endpoint and send the token only when the answer is the HMAC that only a holder of the token can compute; otherwise they fail with `hub_unverified` (api §2, [ADR 0024](adr/0024-m1b-hub-hardening.md)). Such a program can still answer requests that need no token (the health check) and make commands fail. After a suspected leak (for example to a client of M1a, which did not check) delete `api-token`, which the next start replaces |
| Another system user's server on `127.0.0.1` or `localhost` receiving the board's cookie (browsers do not separate cookies by port) | not prevented: such a server can read jobs and stop or cancel them until the session ends (24 hours after login, or when the hub restarts, since sessions are kept in memory). Documented (api §2); the `HttpOnly; SameSite=Strict` cookie is kept ([ADR 0022](adr/0022-m1a-review-decisions.md)) |
| Cross-site requests, DNS rebinding | Host allow-list and Origin checks; the board exchanges a one-time link printed by `up` for a `SameSite=Strict` cookie |
| Impersonating the hub or a node | mutual HMAC authentication; identity from the token |
| Worker output steering the orchestrator | MCP dispatches only named agents (inline definitions need an explicit CLI flag); agent text returned in a separate field marked untrusted; `qarig mcp` refuses to dispatch from inside a job; global and per-task limits on unfinished jobs |
| Codex inheriting the user's global MCP servers, ChatGPT apps and plugins | disabled at launch (§4); the node verifies the active MCP servers before the first turn. An agent with `user_plugins` (M2) gets the servers and plugins, never the apps, and only where the node's owner allows it |
| A node asked to do what its owner does not allow | `node.toml` declares allowed runtimes, maximum permissions, allowed workspace roots (default: none; never the node's data directory or agent configuration), MCP allow-lists (`mcp_commands`: a command with any arguments, or a command with the argument prefix it must start with; `mcp_urls`: URL prefixes of HTTP servers, compared after parsing; `mcp_secrets`: the `${node:NAME}` names definitions may use; URLs and secrets empty by default), whether inline definitions are accepted; requests the runtime cannot honour are refused, not approximated; file-change approvals resolve links and junctions. Allowing an MCP launcher such as `npx` with any arguments allows any code (MCP servers run outside the agent's sandbox); an argument prefix such as `["npx", "-y", "some-mcp"]` narrows it to one package. `qarig init` writes the URL and secret lists empty, with a comment; `qarig doctor` lists every agent MCP server the local node would refuse and the entry that would allow it; Claude Code settings that would let a `workspace-write` job edit outside its workspace refuse the job (§4) |
| Port 7601 reached by web pages or floods | requests with an `Origin` header are refused; unauthenticated connections and handshakes are limited; a `rejected` before authentication changes nothing on the node |
| Data exfiltration through the board | `react-markdown`; images rendered as links; CSP `default-src 'self'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'` and `X-Frame-Options: DENY` (no framing, against clickjacking); board sessions expire after 24 hours |
| Agent telemetry carrying personal data off the node | one endpoint per attempt on `127.0.0.1` with a random 32-byte path; attributes allow-listed per runtime, personal attributes never forwarded and masked in the uploaded archive, accounts sent as HMACs (§9.7); inherited `OTEL_*` variables removed from the agent's environment, so the job's telemetry goes only to its endpoint; a Claude Code job's settings set every signal's own endpoint, protocol and headers too, so that user settings cannot send its telemetry elsewhere (Claude Code ignores these variables in a repository's settings; managed settings can, `doctor` warns) |
| Other system users sending telemetry to an attempt's endpoint | not prevented: Codex gets the endpoint, token included, on its command line, which other users can read (`ps` on Unix); any local process that has it can send records there, which the node attributes to the attempt (`otel` events; `usage` records, for Claude Code the usage of record, so forged ones show as a reconciliation mismatch). The damage is bounded: requests are limited to 4 MiB, the attempt's archive to 256 MiB (then it stops growing, with a notice), events by the node's backlog limits, and when the records name different account ids no account HMAC is sent, but a notice, so another user cannot attribute the attempt to an account of their choice once the agent reports its own |
| Secrets leaking | kept in user-only files (the node's token, `secrets.toml`); passed to MCP servers via environment only, kept out of the agent's own tools where the runtime allows (Codex); masked by structure in every event before data leaves the node; the hub's database holds no credentials (node keys and the account HMAC key are user-only files); values of a Claude Code job's MCP configuration that Claude Code would expand (`${VAR}`) reach it only through variables of their own, as literal text, so a definition cannot read the node's environment |
| A workspace's repository naming commands for git to run | the node runs `git status` in the workspace for the environment fingerprint (§9.6), with the repository's configuration, as the node's user and outside any sandbox, also for `read-only` jobs. It switches `core.fsmonitor` and the untracked cache off and takes no optional locks, so no file system monitor starts and nothing is written; commit and branch are read from the git directory without running git. Other configured commands, such as a clean filter for a file whose timestamps changed, can still run, so the agent must not choose the repository: in a worktree the node made, git is given the registered repository's git directory, whatever the worktree's `.git` file says by now. In a directory the owner lists (`workspace_roots`, a registered checkout) git runs for the fingerprint while the agent starts, and after that only for `full-access` jobs, which could run the commands themselves; other jobs report the commit without `changedFiles`. git never looks into submodules. What remains: a confined agent that could write a `.git` into such a directory would be believed by the next job there. The agents' sandboxes are what keeps it from that. Creating and removing a worktree runs no hooks and no file system monitor, but the filters the owner configured (Git LFS), and only those of the registered repository |
| Jobs on the same node reading each other's data | documented: jobs on one node are not isolated from each other |
| Supply chain | lock files (`--locked`, `--frozen-lockfile`) and read-only CI permissions. Not there yet: dependency audits (`cargo-deny`) and actions pinned by SHA; both come before the first release |
| Disk exhaustion | byte limits per frame, event, attachment, job and node (blob uploads name their attempt and are counted per job and node); backlog limit and disk watermark on the node |

## 11. Cross-platform

| | Windows | macOS | Linux |
|---|---|---|---|
| Start at login | Task Scheduler: logon trigger, interactive token, `ExecutionTimeLimit=PT0S` (the default stops tasks after 72 h), `MultipleInstancesPolicy=IgnoreNew`, battery conditions off; it runs `qarig-background.exe`, which starts qarig without a console window, in a job object, and starts it again when it exits unexpectedly | LaunchAgent in the user's graphical session, which launchd starts again when it exits unexpectedly | not installed by qarig: run `qarig node run` yourself, for example from a systemd user service |
| Process tree | Job Object with kill-on-close (`process-wrap`) | process group | process group |

`doctor` checks which programs run and whether they are ready (from their status files, [development.md §4.4](development.md#44-in-the-background)),
the session the node runs in (session id ≠ 0), whether the start at login is registered, the hub's tunnels, on a machine
that only runs a node sshd's keep-alives (§3) and `GatewayPorts` (with `yes` the tunnel's port is open to the network)
and nothing about a hub, on the hub destinations whose `ssh` configuration forwards other ports, Git (2.31 or later, when
repositories are registered), Codex's
Windows sandbox readiness, Claude Code (its executable, version and `auth status`, an `ANTHROPIC_API_KEY` or
`ANTHROPIC_AUTH_TOKEN` that switches billing, the Agent SDK type version followed, the sandbox, and settings files that
matter for jobs: managed settings that set telemetry variables, user, project or local settings (of the local node's
workspace roots) that set telemetry variables a job's settings do not replace and Claude Code takes from them, and
sandbox network domains), free disk space and data-directory location. Claude Code's sandbox runs on macOS, Linux and
WSL2, not on native Windows, where `workspace-write` Claude Code jobs edit files but get no shell tool. On Windows the
node prefers the native `claude.exe` to npm's `claude.cmd`: a batch file runs through `cmd.exe`, which parses its
command line again, and whether the verdict's JSON Schema (`--json-schema`) reaches Claude Code intact cannot be checked
without the real CLI. When the `claude` the node runs is a batch file, its detection and `doctor` warn and suggest the
native installer; a start the standard library refuses because an argument cannot be passed to a batch file safely (for
example a line break) ends the attempt as `infra_error` with that explanation. A node outside the interactive session
(session 0, for example started over SSH or as a service) rejects Codex jobs that need Codex's sandbox (`read-only`,
`workspace-write`), whose commands time out there (S1), with `runtime_unavailable` and a detail that says why; its Codex
runtime reports a warning (`node_info`, `doctor`). `full-access` jobs run without the sandbox and are not refused for
this, but only a node whose `max_permissions` allows them gets them; `qarig init` writes `workspace-write`, and
`full-access` agents on the hub's machine are advised against (§10), so such a node with the `node.toml` that `init`
writes runs no Codex job. `qarig up` runs in the foreground with a built-in local node; `up --install` and
`node install` copy the program into the data directory's `bin/`, register the start at login on Windows and macOS and log
to `logs/`. `QARIG_HOME` overrides the
data directory; qarig makes it private (user-only), so it must be new, empty or already qarig's: an existing
directory of other files is refused rather than having their permissions changed.

## 12. Interfaces

- **CLI**: `up [--install]`, `down`, `node add|install|uninstall|run|drain|resume|forget`, `dispatch`, `wait`, `stop`,
  `cancel`, `status`, `logs`, `label`, `exp create|check`, `reprocess`, `purge`, `doctor`, `init`, `mcp`, `self-update`;
  the ones a later milestone adds (§15) say so and exit with an error. Every command has `--json` output (the API's
  types) and fixed exit codes (`docs/api.md` §8, which maps commands to MCP tools and routes).
- **MCP** (`rmcp`, stdio): `list_agents`, `list_nodes`, `list_jobs`, `get_job`, `get_job_steps`, `dispatch_job` (named
  agents only; `task`, `client_request_id`; unsatisfiable requirements fail immediately), `wait_jobs` (ids or task, any
  or all, `timeout_s` ≤ 280 because Codex's default MCP tool timeout is 300 s; returns finished, pending and a retry
  hint), `stop_job`, `cancel_job`. For hour-long waits, run `qarig wait --any` in the background. The dispatching
  session is identified from `CLAUDE_CODE_SESSION_ID`, which Claude Code sets for the commands it runs (CLI dispatch),
  and from `_meta.x-codex-turn-metadata.thread_id`, which Codex attaches to every MCP tool call. Claude Code also sets
  `CLAUDE_CODE_SESSION_ID` for the stdio MCP servers it starts
  ([environment variables](https://code.claude.com/docs/en/env-vars.md)), but a server keeps the id it was started
  with, so after `/clear` or `--continue` it may name an earlier session (api.md §6). When unsure (for example after
  `/clear`), or without an id, the orchestrator passes `task`.
- **Board** (approved look; browsing rules added): each task shows unfinished jobs plus the latest three finished ones;
  tasks idle for 6 h collapse; older than 3 days move to "Earlier"; tasks with quiet or failed jobs sort first; top-bar
  counts jump to the matching row; queued jobs can be cancelled; the status column shows the outcome and a separate
  column shows the verdict; `?task=`/`?s=` and `?job=` deep links.

## 13. Workspace layout

```text
qarig            CLI, MCP server, wiring
├─ qarig-hub     scheduler, leases, storage, API, board, tunnels
├─ qarig-node    node program, OTLP receiver, transcript collection, outbox
│  └─ qarig-runtimes   codex / claude-code / acp
├─ qarig-protocol      node protocol, API and domain types, JSON Schemas
└─ qarig-platform      autostart, process trees, paths (depends on nothing)

qarig-background Windows only: starts qarig in the background, without a console window

qarig-testkit    test-only (publish = false): hub and node in-process or in processes of their own,
                     the fake-codex and fake-claude test doubles, end-to-end tests; may depend on every
                     crate, nothing depends on it
```

Entry points, the data directory layout and the test setup: [development.md](development.md) and
[ADR 0020](adr/0020-m1a-integration-contract.md).

## 14. Testing

- Unit tests (`cargo nextest`).
- Runtime contract tests, replayed with `insta` snapshots of steps, usage and end-of-turn decisions. Codex and ACP
  agents: raw output recorded from the real CLIs in a clean HOME against a fictional repository, scanned before
  commit. Claude Code: hand-written stream-json fixtures (`crates/qarig-runtimes/tests/fixtures/claude/`), each
  naming the documentation page and Agent SDK type version it follows (text, thinking, tools and subagents, results
  with and without `structured_output`, `subtype: success` with `is_error: true`, `error_max_turns`,
  `error_max_structured_output_retries`, an interrupt, a rejected rate limit, retries and compaction, denials,
  unknown messages and non-JSON lines, a crash without result) ([ADR 0018](adr/0018-claude-code-without-real-cli.md)).
- `fake-claude`, a scripted test double that accepts only the CLI reference's flags, refuses a prompt on the command
  line, checks what the runtime passes (including the prompt on stdin), emits stream-json, writes a transcript, sends
  OTLP telemetry, answers the interrupt control request and can also hang or ignore it
  ([development.md](development.md) §5.2). CI runs it on all three platforms. No spike or test runs the real
  `claude` CLI.
- Node-protocol conformance suite, reused by any future bridge.
- Delivery and execution tests: kill the hub, drop the network, kill the node, swap the data directory, restore the hub
  from backup, restart the hub while lifecycle events overtook output, start a second node program — events agree, no
  attempt runs twice, no lease leaks.
- End-to-end tests on Windows, macOS and Linux with fake agents replaying recordings; board screenshot tests.
- Real-agent smoke tests with Codex on real Windows (Pro and Home), macOS and Linux before each release.

## 15. Plan

Six spikes run before milestone code (results in [validation.md](validation.md)): Codex per-job MCP, skills and telemetry across installed versions (S1); SQLite
outbox throughput on a slow Windows disk (S2); autostart in the interactive session on Windows Home, Job Object
containment, in-place upgrade (S3); telemetry egress and three-source token deltas (S4); Claude Code flags
(S5, stopped short of the real CLI by decision, see [ADR 0018](adr/0018-claude-code-without-real-cli.md)); tunnel
coexistence and recovery (S6). An ACP spike (S7) runs before the ACP runtime is written.

| Milestone | Scope |
|---|---|
| M1a | One machine, Codex only: hub, node, outbox, execution semantics, raw archive, CLI and MCP, read-only live board |
| M1b | Claude Code (tested with fixtures and a test double), telemetry and transcripts, three-source usage reconciliation, per-job MCP and skills, fingerprints; before more machines: preconditions for adopting unknown attempts, lost state pauses every node, API clients check the hub ([ADR 0022](adr/0022-m1a-review-decisions.md)) |
| M2 | Several machines ([ADR 0025](adr/0025-m2-multiple-machines.md)): start at login on Windows and macOS, SSH tunnels, repositories by name and a git worktree per job, choosing the node, the user's own Codex plugins where both sides allow them, quotas, draining and upgrades, no second run after a restore, removing old files from nodes and the hub |
| M3 | A complete acceptance run: a result per check with its evidence, questions from and messages to a running job, continuing a finished job, code and files that are not pushed |
| M4 | Fewer blocked runs: another agent when the quota is used up, dispatching from other machines, preparing the environment and keeping services running, noticing the owner at the screen |
| Later | ACP runtime (after spike S7), phones by model, pushing a job's commits to a branch, attempts that survive a restart of the node, `purge`; experiments, evaluations, metrics catalogue, analysis guide, `label`, `exp`, `reprocess` |
| v0.1.0 | `self-update`, docs site, third-party notices, release pipeline, quickstart verified on Windows, macOS and Linux |

## 16. Risks

| Risk | Mitigation |
|---|---|
| Codex app-server is experimental and changes quickly | only the fields we need, unknown fields kept, unknown versions warn; raw output archived and re-processable |
| Claude Code transcripts use an internal format | collected and uploaded as they are, not parsed ([ADR 0023](adr/0023-m1b-claude-code-telemetry-and-usage.md)); usage comes from telemetry and the result's `modelUsage` |
| The project does not run the real `claude` CLI | flags confirmed in S5 are used as tested; the rest follows the CLI reference and SDK types, with the version and date recorded (validation.md); unknown messages are kept; raw output is archived so reports can be reproduced with `reprocess`; an interrupt that does not take effect falls back to ending the process tree; the README states how Claude Code support is tested |
| Claude Code behaviour the documentation leaves open: whether `system/init` precedes the first prompt, whether `--mcp-config` files expand `${VAR}` (remote servers' headers read credential variables as empty), whether `--settings` can set OTel variables, whether subagents inherit `--tools`, the unit of `rate_limit_event`'s `resetsAt` and `utilization` | each fails visibly or safely: `init` is checked whenever it arrives; an unexpanded secret fails the MCP server's authentication without leaking; OTel variables are also set in the process; subagents' tool calls are recorded with their parent; `resetsAt` is read as seconds or milliseconds by size, `utilization` is kept in the raw archive only |
| Claude Code's sandbox merges array settings across scopes | network domains allowed in the user's or managed settings also apply to `workspace-write` jobs; `doctor` warns about them |
| A spike fails | each spike has a documented fallback |
| Slow disks | spike S2 first; batched commits; backlog limits and disk watermarks |
| Vendor login terms | only the user's own unmodified CLIs; credentials are never handled; documented in the README |
| Agents run as the same user as the hub and the node | documented (§10); separate system user recommended for the hub; checking the peer process of API connections is not built, since a `full-access` agent can start processes outside its tree |
| Claude Code's Bash tool sees the MCP servers' secret variables | documented; Codex excludes them from its tools' environment; a node-side launcher for MCP servers is a later option |
| Unix descendants that leave the process group | found by the attempt marker; one that drops its environment is not tracked, cgroups on Linux are a later option |
