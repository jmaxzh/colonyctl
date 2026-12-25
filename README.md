# colonyctl

**Let your coding agent run Codex, Claude Code and other agents on all your machines — real devices are leased, never
shared, and every step and token is recorded.**

[简体中文](README.zh-CN.md)

> **Status: pre-release (M2).** Codex and Claude Code, on one or several machines. The quickstart was checked by hand
> with a real Codex on Windows and macOS for M1a; what several machines need (installation, tunnels, worktrees) is only
> tested with test doubles so far; Claude Code support is tested without the real CLI
> ([how](#claude-code-support-and-how-it-is-tested)). The architecture is written down in
> [docs/architecture.md](docs/architecture.md) and the [decision records](docs/adr/); see the roadmap below.

![Board design mock with fictional data](docs/assets/board-design-mock.png)

*Board design mock (fictional data). The board only shows and stops; orchestrator agents do the dispatching.*

## Who it is for

- You have several machines — Windows, macOS, Linux — and want one agent to hand out work across them.
- You run acceptance tests on real devices or real screens and cannot afford two jobs grabbing the same phone.
- You want to compare agents, models and prompts on cost, time and results with data you can query.

**When not to use it:** if you have one machine and just want a few agents in parallel, Orca, agent-orchestrator or your
agent's built-in sub-agents are simpler. If you need a hosted service or multi-user permissions, colonyctl is not that
(yet).

## What it does

- **Agents as definitions.** Name an agent once — which CLI (Codex, Claude Code, or any
  [ACP](https://agentclientprotocol.com) agent), model, effort, instructions, MCP servers, skills, permissions — and
  dispatch work to it by name, with per-job extras.
- **Scheduling that respects real devices.** Jobs declare what they need (`phone`, `screen`, `platform = "macos"`).
  The node that owns a device decides whether it is free; two jobs never share it, and machines in use by their owner
  are left alone.
- **No lost events, no double runs.** Nodes persist events before sending them and the hub acknowledges only after it
  has committed them. Each execution is attempted at most once; after a crash you see `lost`, never a silent rerun.
- **Data for analysis.** Per job: the raw output of the agent CLI, every step, one usage row per API request, quotas,
  the agent's own OpenTelemetry and its native transcript, the exact definition and environment it ran with — plus
  experiments with recorded assignments. Query it all with DuckDB, pandas or Polars.
- **Driven by agents, watched by people.** Orchestrators use the CLI or the MCP server. People get a quiet board: what
  is running, for how long, what is quiet, what the verdict was — and a stop button.

## What it is not

- Not an IDE or chat UI, and not a replacement for the interfaces of Codex or Claude Code.
- Not a hosted service. Everything runs on your machines and your data stays there; colonyctl collects no telemetry
  for itself.
- Not a login broker. colonyctl launches the agent CLIs you installed and logged in to; it never handles your
  credentials.

## Claude Code support and how it is tested

colonyctl drives the `claude` CLI you installed and logged in to, in headless stream-json mode (`claude -p`); it does
not use the Agent SDK ([ADR 0007](docs/adr/0007-launch-users-claude-cli.md)). Each job gets its own MCP servers
(`--mcp-config` with `--strict-mcp-config`), its skills as a plugin, a session id chosen up front, and permissions
narrowed to its definition. Claude Code's sandbox does not run on native Windows, so there `workspace-write` jobs can
edit files but get no shell tool. If your Claude Code settings would let a `workspace-write` job edit outside its
workspace, the node refuses such jobs and says which file and key to change. That is `permissions.additionalDirectories`;
an allow rule for `Edit` or `Write` without a path, or with an absolute path, `~` or `..`; and on macOS and Linux also
`sandbox.excludedCommands` and `sandbox.filesystem.allowWrite` paths outside the workspace. `colonyctl doctor` lists
them for your own settings and for the directories in `workspace_roots`, not for repositories below those. On Windows,
install the native build (`claude.exe`): npm's `claude.cmd` runs through `cmd.exe`, and `colonyctl doctor` warns
about it.

colonyctl's tests never run the real `claude` CLI
([ADR 0018](docs/adr/0018-claude-code-without-real-cli.md)). The runtime follows Claude Code's documentation and the
Agent SDK's published TypeScript types (the version and the date they were checked are in
[docs/validation.md](docs/validation.md#claude-code-documentation-check-2026-12-23) and in `colonyctl doctor`), and is
tested with hand-written stream-json fixtures and `fake-claude`, a test double that accepts only the CLI's documented
flags. Apart from an early spike that confirmed a few flags (S5), the real CLI has not been part of the project's
checks. If a job misbehaves, its raw output archive shows exactly what Claude Code sent.

## Quickstart (pre-release)

> **colonyctl is a pre-release.** Start with one machine; [more machines](#add-another-machine) come after. Its end-to-end tests drive the hub, the
> node and the runtimes with test doubles: `fake-codex`, which speaks Codex's `app-server` protocol, and
> `fake-claude`. With a real Codex (0.180.0-alpha.5, from the Codex app on Windows 11 and from ChatGPT.app on macOS)
> the quickstart was checked by hand for M1a: read-only and writing jobs, the sandbox, stopping a job and recovery
> after `up` was killed. What M1b added for Codex (skills, telemetry, per-request usage) was checked with
> the same version: on macOS with a real model, on Windows with a stand-in for the model API
> ([validation log](docs/validation.md)). Nothing has been checked with a real Codex on Linux. Expect rough edges, and keep the data directory separate from anything you care about.

You need [Rust](https://rustup.rs) (stable), [Node.js](https://nodejs.org) 22 or later with
[pnpm](https://pnpm.io) 10 (for the board), and the [Codex CLI](https://github.com/openai/codex), installed and logged
in (`codex login`); to run Claude Code jobs, also [Claude Code](https://code.claude.com/docs), installed and logged in
([below](#run-claude-code-jobs)). Windows comes first below; macOS and Linux differ only where noted.

**1. Build and install from source.** The board is embedded at build time, so build it first:

```powershell
git clone https://github.com/jmaxzh/colonyctl
cd colonyctl
cd web; pnpm install --frozen-lockfile; pnpm build; cd ..
cargo install --path crates/colonyctl --locked
```

`cargo install` puts `colonyctl` into `~/.cargo/bin`, which rustup adds to `PATH`. (macOS and Linux: the same
commands, with `&&` instead of `;` if you like.)

**2. Write the starting configuration.** Pass the directories jobs may work in:

```powershell
colonyctl init --workspace-root C:\src
```

This writes `colonyctl.toml` (the hub, with one agent named `coder`) and `node\node.toml` (what this machine allows)
in colonyctl's data directory: `%LOCALAPPDATA%\colonyctl` on Windows, `~/Library/Application Support/colonyctl` on
macOS, `~/.local/share/colonyctl` on Linux (`COLONYCTL_HOME` overrides it).

**3. Check `node.toml`.** Open `node\node.toml` in the data directory:

- `workspace_roots` lists the directories jobs may run in (absolute paths; empty allows none). Add more there.
- Run `colonyctl doctor`. If it does not find Codex (on Windows the Codex app keeps `codex.exe` inside its app
  package, which colonyctl looks for; an npm or other install must be on `PATH`), name the executable:

  ```toml
  [runtimes.codex]
  executable = 'C:\path\to\codex.exe'
  ```

**4. Start the hub and its local node.** On Windows, run it in your desktop session (not over SSH): Codex's sandbox
does not work outside it, and a node started over SSH refuses `read-only` and `workspace-write` jobs.

```powershell
colonyctl up
```

It prints a one-time board link, `http://127.0.0.1:7600/board/login?code=...`, valid for 10 minutes; open it in a
browser. If the link expired or was used, `colonyctl board` prints a new one while `up` keeps running. Ctrl+C stops
the hub and the node; jobs still running then end with the node and are reported `lost` when it starts again, never
rerun.

**5. Dispatch a first job and wait for it.** In another terminal:

```powershell
colonyctl dispatch --agent coder --workspace C:\src\my-repo --prompt "List the TODO comments in this repository."
colonyctl wait 1
colonyctl status 1
colonyctl logs 1 --tail 20
```

`dispatch` prints the job id (`#1` for the first job); `wait` returns when it has finished; `status --json` and the
other commands print the API's JSON. `colonyctl stop 1` stops a job.

To give jobs a checkout of their own, register the repository in `node.toml` and name it instead of a path:

```toml
[repos.my-repo]
path = 'C:\src\my-repo'
```

```powershell
colonyctl dispatch --agent coder --repo my-repo --ref feature/login --prompt "Fix the failing login test."
```

The node fetches the branch (or tag, or commit; without `--ref` the remote's default branch) from `origin` and runs the
job in a new git worktree, on no branch, so your own checkout stays as it is. A week after the last job in it ended the
node removes the worktree, unless it holds changed or untracked files or commits that no branch or remote has;
`colonyctl doctor` lists those it keeps. `--no-worktree` runs the job in your checkout itself.

**6. Let an orchestrator agent dispatch.** `colonyctl mcp` serves the MCP tools (`dispatch_job`, `wait_jobs`,
`get_job`, `get_job_steps`, `stop_job`, ...; [docs/api.md §7](docs/api.md#7-mcp-tools)) to the hub of this machine.

- Claude Code:

  ```powershell
  claude mcp add --scope user colonyctl -- colonyctl mcp
  ```

- Codex: add to `~/.codex/config.toml` (`%USERPROFILE%\.codex\config.toml` on Windows):

  ```toml
  [mcp_servers.colonyctl]
  command = "colonyctl"
  args = ["mcp"]
  ```

  Codex asks you to approve each call of these tools. Where no one can approve, as in `codex exec`, the calls fail
  unless the server's tools are approved in advance: add `default_tools_approval_mode = "approve"` to the table.
  Codex starts MCP servers with only a few of its own environment variables: if you set `COLONYCTL_HOME`, add it to
  the table as well, for example `env = { COLONYCTL_HOME = 'D:\colonyctl' }`.

Jobs are grouped on the board under the Codex thread or Claude Code session that dispatched them. The CLI and the MCP server refuse to
dispatch from inside a job that colonyctl runs, so an agent does not start jobs by accident.

### Run Claude Code jobs

Allow the runtime in `node.toml` (next to the ones already listed), and add an agent to `colonyctl.toml`; then restart
`colonyctl up`:

```toml
# node.toml
[policy]
allowed_runtimes = ["codex", "claude-code"]
```

```toml
# colonyctl.toml
[agents.claude-coder]
runtime = "claude-code"
permissions = "workspace-write"
```

`colonyctl doctor` shows which `claude` is used, whether it is logged in and how it is billed, and settings of yours
that would make the node refuse a job ([above](#claude-code-support-and-how-it-is-tested)). If `ANTHROPIC_API_KEY` is set, Claude Code bills jobs to that key rather than to your
subscription.

### Skills and MCP servers

Put a skill in `skills/<name>/` in the data directory (with its `SKILL.md`) and name it in the agent's `skills`. A
job loads only the MCP servers its agent names, not your own. The node's owner decides what those may be, in
`node.toml`: `mcp_commands` (a command, or a command with the arguments it must start with), `mcp_urls` and
`mcp_secrets`. All three allow nothing until you fill them; `colonyctl doctor` names the entry each server needs
([docs/development.md §4](docs/development.md#4-data-directory)).

### Start at login

`colonyctl up` ends with its terminal. On Windows and macOS,

```powershell
colonyctl up --install
```

copies colonyctl into the data directory, runs the hub and its local node in the background, without a window, and
starts them whenever you log in. `colonyctl board` prints a login link for the board, `colonyctl doctor` shows whether
they run, and `logs/` in the data directory holds their logs. `colonyctl down` stops them and removes the start at login.
On Windows it needs `colonyctl-background.exe` next to `colonyctl.exe`: `cargo install --path crates/colonyctl-background
--locked`. Linux: run `colonyctl up` from a systemd user service of your own.

### Add another machine

You need SSH access from the hub's machine with a key (no password prompt), and an account that is logged in to the
desktop of the other machine: agents run in that session.

1. On the hub, register the node, and tell the hub how to reach it. Restart the hub after changing `colonyctl.toml`.

   ```powershell
   colonyctl node add mac-mini --token-file mac-mini.token
   ```

   ```toml
   # colonyctl.toml
   [nodes.mac-mini]
   ssh = "me@mac-mini"       # what you would type after `ssh`
   ```

   Connect once by hand (`ssh me@mac-mini`), so that the host key is known. The hub then keeps an SSH tunnel to it,
   through which the node connects; no port is opened to the network on either machine. The hub refuses a destination for
   which your `~/.ssh/config` forwards other ports (`LocalForward` and the like): give it a `Host` of its own. For a
   machine behind a jump host (`ProxyJump`), set `BatchMode yes` for the jump host there, so that its `ssh` never waits for
   an answer.

2. Copy colonyctl (on Windows also `colonyctl-background.exe`) and the token file to the machine. Both programs can be
   built there, or taken from a CI run's artifacts (`chmod +x colonyctl` on macOS).

3. On the machine, write the configuration, edit it as in step 3 of the quickstart, and install the node:

   ```sh
   ./colonyctl init --workspace-root ~/src
   ./colonyctl node install --token-file mac-mini.token
   ```

   Then delete both copies of the token file. The node starts whenever you log in. Set `COLONYCTL_HOME` for these commands if the data
   directory should be elsewhere; the installed node keeps using it.

4. Add two lines to the machine's sshd configuration (`/etc/ssh/sshd_config`, on Windows
   `C:\ProgramData\ssh\sshd_config`), above the first `Match` line, and restart sshd. Without them a dropped network
   connection can block the tunnel for hours. colonyctl never changes this file; `colonyctl doctor` on the machine checks it.

   ```text
   ClientAliveInterval 15
   ClientAliveCountMax 3
   ```

`colonyctl status --nodes` and the board show each node and what is wrong with its tunnel.

**Upgrade a node** with the new version's files on the machine: `colonyctl node drain mac-mini --wait` on the hub,
`./colonyctl node install` there, `colonyctl node resume mac-mini` on the hub. If the new version does not start, the old
one is put back with its database, and the command says why. If the command itself was interrupted, by a dropped
connection for example, run it again: it first puts the old version back. macOS may ask again for permissions such as screen recording,
which it grants to one version of a program. `colonyctl up --install` upgrades the hub in the same way.

**Remove a node**: `colonyctl node uninstall` there (its data stays), `colonyctl node forget mac-mini` on the hub.

### Back up and restore

Stop the hub and copy the data directory without `node/` (that is this machine's node, which keeps its own records). To
copy only the database while the hub runs, use SQLite's backup (`sqlite3 colonyctl.db ".backup copy.db"`), not a plain
copy. The directory holds credentials (`api-token`, `secrets/`): keep copies as private as the original.

To restore, stop the hub, put the files back (delete `colonyctl.db-wal` and `colonyctl.db-shm` next to an older
`colonyctl.db`), and start it **once** with the command below. An installed hub is stopped with `colonyctl down`; run
`colonyctl up --install` again once it has settled.

```powershell
colonyctl up --after-restore
```

The restored records do not know what ran since the backup. So the hub first waits until every node has reported (or
stayed offline for `lost_after_s`, 15 minutes), takes over the jobs that still run, and ends every other unfinished job
from before the restore as `lost`; dispatch those again if you need them. New jobs wait meanwhile and get ids 100,000
higher.

The restore also brings back how the nodes were managed at the time of the backup. Add nodes again that were added since,
and repeat every `colonyctl node forget` and `colonyctl node drain` from since then: a forgotten node is registered
again, and its old token works again.

## How it works

```text
 orchestrator (Claude / Codex session)              you
        │ CLI / MCP                                  │ browser: view and stop
        ▼                                            ▼
┌──────────────── hub (API on 127.0.0.1, restart any time) ────────────────┐
│ scheduling · device leases · agent definitions · SQLite · board · MCP     │
└────────────────────────────────▲─────────────────────────────────────────┘
                                 │ node protocol (separate port, mutual auth,
                                 │ SSH reverse tunnel or LAN)
┌────────────────────────────────┴─────────────────────────────────────────┐
│ node program — one per machine, in the logged-in user's session           │
│ Codex (app-server) · Claude Code (stream-json) · ACP agents               │
│ raw output archive · OpenTelemetry receiver · transcripts · local outbox  │
└──────────────────────────────────────────────────────────────────────────┘
```

One Rust binary contains the hub, the node program, the CLI and the MCP server; the board is a React app embedded in
it. Details: [docs/architecture.md](docs/architecture.md).

## How it compares

Checked on 2026-12-22 against each project's documentation.

| | colonyctl | [Orca](https://github.com/stablyai/orca) | [agent-orchestrator](https://github.com/OrchestratorInc/agent-orchestrator) | Self-hosted CI runners |
|---|---|---|---|---|
| Who drives it | an orchestrator agent; people watch | people in a desktop app; an experimental coordinator agent can dispatch workers | people and agents (MCP-first) | pipelines written by people |
| What runs on each machine | a node program | the desktop app or Orca's server | the desktop app | a runner |
| Unattended on Windows | yes, autostart in the user's desktop session | server mode "not available on Windows yet"; works while the desktop app is open | desktop app yes; remote hosts not on Windows | yes, but in a service session |
| Exclusive devices across machines | yes | no | per-session emulator/device leases on the local machine | labels, not device occupancy |
| Data for analysis | raw output, per-request usage, OTel, transcripts, experiments | usage view | logs | logs |

## Roadmap

| Milestone | Scope |
|---|---|
| Spikes | Validate the riskiest assumptions first (Codex per-job MCP and skills, slow-disk throughput, Windows autostart, telemetry egress, Claude flags, tunnels) |
| M1a | One machine, Codex: hub, node, reliable delivery, CLI, MCP, live board |
| M1b | Claude Code (tested with fixtures and a test double, not the real CLI), telemetry and transcripts, usage reconciliation, per-job MCP and skills; stricter rules for taking back running jobs after a hub restore, clients that verify the hub before sending the token ([ADR 0024](docs/adr/0024-m1b-hub-hardening.md)) |
| M2 | Multiple machines: autostart on Windows and macOS, SSH tunnels, repositories by name with a git worktree per job, choosing the node, quotas, draining and upgrades, removing old files ([ADR 0025](docs/adr/0025-m2-multiple-machines.md)) |
| M3 | ACP agents, experiments, evaluations, metrics catalogue |
| v0.1.0 | Docs site, release pipeline, quickstart verified on Windows, macOS and Linux |

## Contributing and security

Design discussion happens in issues; significant decisions are recorded as [ADRs](docs/adr/). How the code is
organised, built and tested: [docs/development.md](docs/development.md). Please report security issues privately as
described in [SECURITY.md](SECURITY.md).

## Acknowledgements

colonyctl learned from these projects; files adapted from them will be listed in `THIRD-PARTY-NOTICES`:

- [vibe-kanban](https://github.com/BloopAI/vibe-kanban) (Apache-2.0) — how to drive Codex, Claude Code and ACP agents.
- [Paperclip](https://github.com/paperclipai/paperclip) (MIT) — delivery semantics and recovery test scenarios.
- [Orca](https://github.com/stablyai/orca) (MIT) — transcript and usage parsing.
- [agent-orchestrator](https://github.com/OrchestratorInc/agent-orchestrator) (Apache-2.0) — persistent device leases.
- [Agent Client Protocol](https://agentclientprotocol.com), [Model Context Protocol](https://modelcontextprotocol.io),
  [OpenTelemetry](https://opentelemetry.io), [Semi Design](https://semi.design).

colonyctl is an independent project and is not affiliated with OpenAI, Anthropic, Zed, JetBrains or the projects above.

## License

[MIT](LICENSE). Adapted third-party code keeps its original license.
