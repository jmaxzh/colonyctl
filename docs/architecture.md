# Architecture

> Status: frozen for v0.1 (M0). Decisions and their reasons live in [adr/](adr/). This document describes *what* we are
> building; when it changes, the change comes with a new ADR.

## 1. Goals and non-goals

**Goals**

- One orchestrator agent can dispatch work to many agents on many machines, wait for results and stop jobs.
- Each job can use a different agent configuration: CLI, model, effort, instructions, MCP servers, skills, permissions.
- Exclusive devices (an attached phone, a screen used for GUI automation) are never used by two jobs at once, and
  machines busy with their owner's own work are left alone.
- A person can see at a glance what every job did, how long it took, whether it is stuck and what the verdict was.
- Capture enough data, consistently linked, for session analysis, cost analysis and A/B experiments.
- Nothing is lost when the hub, a node or the network restarts.
- Windows, macOS and Linux are first-class. On Windows, agents run in the logged-in user's interactive desktop session
  (Session 0 breaks Codex's sandbox and GUI automation).

**Non-goals**

- An IDE or a chat UI. The board only shows and stops; analysis happens on exported data.
- Multi-tenant access control (v0.1 targets one person or a small team and their own machines).
- Installing agents or handling agent logins. colonyctl launches the CLIs the user installed and logged in to.

## 2. Concepts

| Concept | Meaning | Example |
|---|---|---|
| Hub | The central program: scheduling, leases, storage, API, MCP, board | `colonyctl up` on a workstation |
| Node | A machine running the node program | `win-laptop`, `mac-mini` |
| Node program | Long-running program on each node that launches agents and collects data | `colonyctl node run`, started at login |
| Runtime | An agent CLI plus the adapter that drives it | Codex, Claude Code, any ACP agent |
| Agent | A named agent definition: runtime + model + effort + instructions + MCP + skills + permissions + requirements | `android-tester` |
| Resource | Something only one job may use at a time, attached to a node | `phone` on `win-laptop`, `screen` |
| Task | One unit of work of an orchestrator; groups jobs. Defaults to one per orchestrator session | "Checkout flow regression on Android" |
| Job | One dispatch of one agent on one node | "run the regression suite with `android-tester`" |
| Step | One record inside a job: thinking, tool call, tool result, file change, message, usage | `git fetch` and its output |

## 3. Overview

```text
 orchestrator (Claude / Codex session)                 person
        │ CLI / MCP                                     │ browser: view and stop
        ▼                                               ▼
┌──────────────────────────── hub ────────────────────────────┐
│ scheduler · leases · agent definitions · storage · HTTP API  │
│ · MCP · board (embedded)            restart at any time       │
└────────────────────────────▲────────────────────────────────┘
                             │ WebSocket, node dials the hub
                             │ (loopback over an SSH reverse tunnel, or LAN with TLS + token)
┌────────────────────────────┴────────────────────────────────┐
│ node program (one per machine, in the user's login session) │
│ · runtimes: Codex app-server, Claude Code stream-json, ACP  │
│ · per-job agent materialisation · OTLP receiver             │
│ · native transcript collection · local outbox               │
└─────────────────────────────────────────────────────────────┘
```

- **Two programs, one binary.** `colonyctl` contains the hub, the node program, the CLI and the MCP server as
  subcommands. The board (React) is embedded.
- **Reliable delivery instead of a gateway.** Both sides persist outgoing frames before sending and delete them only
  after a cumulative acknowledgement; commands are idempotent. Restarting the hub therefore loses nothing and no extra
  "always-on" relay process is needed ([ADR 0003](adr/0003-own-node-program.md)).
- **Nodes dial in.** Nodes open no ports. The hub listens on `127.0.0.1:7600` by default; remote nodes reach it through
  an SSH reverse tunnel, or the hub is explicitly exposed on the LAN with TLS and per-node tokens.
- **The event log is the source of truth.** Current state in SQLite can always be rebuilt from it.

## 4. Agent definitions

Defined in `colonyctl.toml` on the hub ([ADR 0010](adr/0010-toml-configuration.md)):

```toml
[agents.android-tester]
runtime = "codex"                         # or "claude-code", or "acp:gemini"
model = "gpt-6.2-sol"
effort = "medium"
instructions = "prompts/android-tester.md" # appended to the system/developer prompt
skills = ["api-test-kit"]                  # folders from the skill library (SKILL.md format)
mcp = ["mobile"]                           # entries from the MCP library
permissions = "workspace-write"            # mapped to each runtime's own permission settings
requires = { resources = ["phone"] }

[mcp.mobile]
command = "npx"
args = ["-y", "some-mobile-mcp"]
env = { TOKEN = "${node:MOBILE_TOKEN}" }   # resolved on the node; secrets never pass through the hub
```

- Codex and Claude Code share the `SKILL.md` skill format, so one skill library serves both.
- A dispatch can add skills, MCP servers or prompt text, or define an agent inline.
- Every dispatch stores an immutable snapshot (full prompt text, content hashes of skills and MCP config). Analysis
  always knows exactly which configuration a job used.

How a definition is applied per job:

| | Codex (`codex app-server`) | Claude Code (user's `claude -p`) | ACP agents |
|---|---|---|---|
| Model, effort | `thread/start.model`, `turn/start.effort` | `--model`, `--effort` | `session/set_config_option` (`model`, `thought_level`) |
| Instructions | `thread/start.developerInstructions` | `--append-system-prompt-file` | `session/new.systemPrompt` (if supported) |
| MCP | `-c mcp_servers.<name>…` at process start | `--mcp-config <job file> --strict-mcp-config` | `session/new.mcpServers` |
| Skills | `skills/extraRoots/set` with the job's skill dir | job skills packaged as a plugin dir, `--plugin-dir` | placed where the agent looks in the working dir |
| Permissions | `approvalPolicy`, `sandbox` | `--permission-mode`, `--allowedTools` | answer `session/request_permission` per definition |
| Working dir | `cwd` (optionally a fresh git worktree) | process cwd (optionally a fresh git worktree) | `session/new.cwd` |

Each job gets its own directory with its skills, MCP config and prompt files. Codex runs one app-server process per
job so MCP servers and telemetry attributes are per job. Codex keeps the machine's normal login; jobs are isolated by
working directory and parameters, not by separate Codex homes.

## 5. Scheduling

Jobs state requirements instead of naming machines (naming a node is still allowed):

```toml
requires = { resources = ["phone"] }   # only nodes that have a phone
requires = { platform = "macos" }
node = "win-desktop"
```

On every change (new job, job finished, node status) and every 5 s the scheduler:

1. takes queued jobs in creation order;
2. filters nodes: online; runtime installed and logged in; platform and labels match; required resources exist, are
   not leased and probe as free; under the node's concurrency limit; agent quota not exhausted;
3. picks the highest-priority node (the hub's own machine defaults to lowest), ties broken by fewest running jobs;
4. persists the resource lease, then sends `start_job`. Jobs that cannot be placed stay queued; past the dispatcher's
   maximum wait they fail with an explicit reason.

**Leases** (resource + node + job + time) are stored in SQLite and survive restarts; they are released when the job
ends or the node reports the job gone. **Probes** are per-resource commands on the node that report whether the owner
is using the resource. A job running longer than 10 minutes without a new step is marked *quiet* (configurable).

```text
queued ─► assigned ─► running ─► finishing ─► done | failed
   └──────────┴──────────┴─► stopping ─► stopped
running + node offline > 2 min ⇒ shown as "node offline"; events are replayed on reconnect
```

## 6. Hub ⇄ node protocol

- WebSocket at `/v1/node`. First frame `hello` carries the node token and resume positions; both sides negotiate the
  highest common protocol version and refuse incompatible peers with a clear message.
- Frames are JSON objects: `hello`, `cmd` (hub → node), `evt` (node → hub), `ack`, `ping`/`pong`.
- Each direction has its own sequence. `ack` is cumulative. Senders persist before sending and replay everything after
  the peer's last ack on reconnect. Commands carry a `cmd_id`; nodes ignore duplicates (but still ack).
- Large payloads (outputs over 64 KB, transcripts) travel as chunked, acknowledged attachments referenced from events.

| Commands (hub → node) | Events (node → hub) |
|---|---|
| `start_job`, `stop_job`, `collect`, `probe`, `config` | `node_info`, `heartbeat` (15 s), `job_accepted`, `job_started`, `step`, `usage`, `rate_limit`, `otel`, `artifact`, `job_finished` |

All message types are defined in `colonyctl-protocol`, which generates the public JSON Schemas in `schemas/`. The
delivery implementation is adapted from Paperclip's runner ([ADR 0006](adr/0006-vendor-paperclip-delivery.md)).

## 7. Runtimes

| Runtime | Driven through | End of turn | Interrupt | Data |
|---|---|---|---|---|
| Codex | `codex app-server` JSON-RPC, official `codex-app-server-protocol` crate pinned to a Codex release tag | `turn/completed` (`interrupted` when stopped) | `turn/interrupt`, then kill the process tree | per-response tokens, rate limits, transcript |
| Claude Code | the user's own `claude -p --input-format stream-json --output-format stream-json --verbose` | `type: "result"`; success from `is_error` | interrupt the turn, then kill the process tree | per-turn usage, estimated cost, transcript |
| ACP agents | official ACP Rust SDK, stable v1 | `session/prompt` → `stopReason` | `session/cancel` | steps; usage limited to what ACP v1 offers |

The runtime layer is forked from vibe-kanban's `executors` crate ([ADR 0005](adr/0005-fork-vibe-kanban-executors.md)) and
exposes one trait:

```rust
#[async_trait]
pub trait Runtime: Send + Sync {
    fn id(&self) -> &'static str;
    async fn detect(&self) -> RuntimeInfo;                       // installed? version? logged in?
    async fn prepare(&self, job: &Job, agent: &AgentDef, dir: &JobDir) -> Result<LaunchPlan>;
    async fn start(&self, plan: LaunchPlan, events: EventSink) -> Result<Box<dyn AgentSession>>;
    async fn collect(&self, session: &SessionRef) -> Result<Vec<Artifact>>; // transcripts, quotas
    fn telemetry(&self, job: &Job) -> TelemetrySetup;            // how to point the agent's OTel at the node
}
```

Steps use one event type whose categories follow ACP's `SessionUpdate`, extended with usage, rate limits and exit
codes, so Codex and Claude Code can move to ACP later without changing consumers.

**Adding agents without Rust**: any ACP agent works by configuring its launch command. Others can implement the
*external adapter protocol* (newline-delimited JSON over stdio, specified in `docs/` with JSON Schemas) in any language.

## 8. Data capture

| Source | Contents | How |
|---|---|---|
| Job records | dispatcher, agent snapshot, node, OS, agent version, timings, verdict, all steps, experiment labels | written by the hub |
| Runtime protocol events | steps; usage per turn / model call; Codex rate-limit changes | node, from app-server / stream-json / ACP |
| Agents' OpenTelemetry | per-request tokens, latency, estimated cost; tool decisions and results; errors | node starts each agent with OTel pointed at its local OTLP receiver |
| Native transcripts | the full conversation including tool output | node collects and archives them after the job (`~/.codex/sessions/`, `~/.claude/projects/`) |

- **Linking IDs**: job ID, agent session ID (Codex thread id, Claude Code `session_id`, ACP `sessionId`), node, agent
  definition hash.
- **Scope**: by default only jobs dispatched by colonyctl. Per node, an opt-in setting collects *all* agent sessions on
  that machine (needed for real quota analysis; off by default because it includes personal sessions).
- **Raw archive**: everything as received, under `<data>/raw/<job>/` — re-parseable when formats change.
- **SQLite** (`rusqlite_migration`): `tasks`, `jobs`, `agent_defs`, `sessions`, `steps`, `usage`, `rate_limits`,
  `otel_events`, `nodes`, `leases`. The same usage may arrive from three sources; all are kept with their source and a
  reconciliation check reports large mismatches. Accounts are stored as hashes only. The schema is versioned and
  documented in `docs/data-model.md` as a public contract.
- **Export**: `colonyctl export` writes one Parquet file per table using the Apache `arrow`/`parquet` crates
  ([ADR 0008](adr/0008-data-capture-and-storage.md)); analyse with DuckDB, pandas or Polars.
- **A/B**: jobs carry `experiment` and `variant`; `dispatch --matrix` sends the same task with several variants to
  equivalent nodes.
- **Privacy**: data stays on the user's machines. Codex's telemetry would by default send metrics to the vendor and
  include the account e-mail; the node configures Codex to export only to its local receiver and strips identity
  fields before storage. Prompt text is not in telemetry by default (both vendors); transcripts contain it and stay local.
- Reported costs are client-side estimates, not bills.

## 9. Cross-platform

| | Windows | macOS | Linux |
|---|---|---|---|
| Start at login | Task Scheduler, logon trigger, `InteractiveToken` | LaunchAgent | systemd user service |
| Process tree | Job Object (`windows` crate) | process group | process group |
| Interrupt a turn | protocol for Codex/ACP; Claude Code to be verified on real machines, falls back to killing the tree | SIGINT | SIGINT |

`colonyctl doctor` checks, among others, that the node runs in an interactive session on Windows, whether Git for
Windows is present for Claude Code, Codex's Windows sandbox readiness, and whether `ANTHROPIC_API_KEY` would silently
switch Claude Code to API billing. Data lives in the platform data directory (overridable with `COLONYCTL_HOME`).

## 10. Interfaces

- **CLI**: `up`, `down`, `node install|run`, `dispatch`, `wait`, `stop`, `status`, `logs`, `export`, `doctor`, `init`, `mcp`.
- **HTTP API** (`/api/v1`): dispatch jobs (including A/B matrices), job details, paged steps, long-poll `wait`
  (≤ 10 min), stop, tasks, nodes, and a server-sent-events stream for the board.
- **MCP** (stdio, official `rmcp`): `list_agents`, `list_nodes`, `dispatch_job`, `get_job`, `wait_job`, `stop_job`, `list_jobs`.
- **Board**: Vite + React + TypeScript + Semi Design, embedded in the binary; view and stop only
  ([ADR 0009](adr/0009-semi-design-board.md)). TypeScript types are generated from Rust with `ts-rs`.

## 11. Workspace layout

```text
crates/
  colonyctl-protocol   wire types, JSON Schemas
  colonyctl-core       domain types, configuration
  colonyctl-delivery   persisted outbox, acks, replay
  colonyctl-platform   autostart, process trees, paths
  colonyctl-runtimes   codex / claude-code / acp
  colonyctl-node       node program
  colonyctl-hub        hub
  colonyctl-mcp        MCP server
  colonyctl            the binary
web/                   board
schemas/  docs/
```

Dependencies only point downwards: `colonyctl` → `hub` / `node` / `mcp` → `runtimes` / `delivery` / `platform` →
`core` → `protocol`.

## 12. Testing

- Unit tests per crate (`cargo nextest`).
- Contract tests: recorded, scrubbed real outputs of Codex, Claude Code and an ACP agent replayed through each runtime;
  snapshots (`insta`) of the resulting steps, usage and end-of-turn decisions.
- Delivery tests: kill the hub mid-stream, drop the network, restart the node; both sides must agree on every event and
  no command may run twice.
- End-to-end tests on Windows, macOS and Linux in CI with fake agents that replay recordings.
- Board screenshot tests (Playwright).
- Before each release, smoke tests with real agents on real Windows, macOS and Linux machines.

## 13. Risks

| Risk | Mitigation |
|---|---|
| Codex app-server is marked experimental | pin the protocol crate to a Codex release tag, check the installed version, update contract tests with each upgrade |
| Claude Code transcripts use an internal format | archive raw files, never fail a job on parse errors, contract tests |
| Vendor login policies | launch only the user's own CLIs; never handle credentials; document it |
| The forked runtime layer's upstream is community-maintained | keep only three runtimes; track the upstream commit in `UPSTREAM.md` |
| Interrupting Claude Code on Windows is unverified | test on real Windows machines in M1; fall back to killing the process tree |
