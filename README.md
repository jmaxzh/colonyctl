# qarig

**Your coding agent changes the code here. Codex or Claude Code tries it on your real Windows and Mac machines.** Two
jobs never get the same screen or phone, and you use the subscriptions you already have.

[简体中文](README.zh-CN.md)

> **Status: pre-release.** Everything below is implemented and tested automatically with stand-ins for the agents. Much of it
> has not been tried with a real agent on a real machine yet:
>
> | | Tried with a real Codex |
> |---|---|
> | One machine: dispatch, sandbox, stop, recovery | yes, by hand, on Windows and macOS (M1a) |
> | Skills, telemetry, usage | yes, on macOS; on Windows with a stand-in for the model |
> | Several machines: installation, tunnels, worktrees | **not yet** |
> | Checks with evidence, questions, messages, `continue`, `--local`, `--file` | **not yet** |
> | Claude Code | **not yet** with the real CLI ([why](#claude-code-support-and-how-it-is-tested)) |
> | Linux | **not yet** |
>
> What was checked since M1b: [validation log](docs/validation.md). What is planned but not there is under [Roadmap](#roadmap).
> The project was called colonyctl until 2026-12-24 ([ADR 0026](docs/adr/0026-qarig-real-device-acceptance.md)).

![The board with fictional data](docs/assets/board-design-mock.png)

*The board, with fictional data. It only shows and stops jobs; your agent does the dispatching.*

## Who it is for

- You build something that has to work on real Windows and Mac desktops, and unit tests do not tell you whether it
  does.
- You have the machines (a test PC, a Mac mini, a phone on a cable) and want your agent to use them, not a cloud's.
- Several agents work for you at once, and two of them must not fight over one screen.

**When not to use it:** if you have one machine and just want a few agents in parallel, Orca, agent-orchestrator or your
agent's built-in sub-agents are simpler. If you need a hosted service or multi-user permissions, qarig is not that.

## What it does today

- **Runs where the change has to work.** A small program on each machine starts Codex or Claude Code in the desktop
  session of the logged-in user, so the agent can operate real windows with the tools you allow it: Playwright, an MCP
  server, Codex's computer use.
- **Tests the branch you name.** `--repo my-app --ref feature/login` fetches the branch on the other machine and gives
  the job a git worktree of its own. Your checkout there stays as it is.
- **Or what you have not pushed.** `--local` tests your working directory as it is now, commits that are not pushed and changes that
  are not committed included, and changes nothing in it. `--file setup.exe --file scripts/` sends along what the agent needs. The
  result says which commit it is based on and which files were not committed. Untracked files go along unless git ignores them:
  mind a `.env`.
- **Never two jobs on one screen.** Jobs say what they need (`screen`, `phone`, `platform = "macos"`), and qarig queues
  them until it is free. A command of yours can tell the node that a device is in use by you
  ([how](#screens-and-phones)).
- **One result per check, with evidence you can open.** List what has to hold (`--check "A1=Reopen the tab: still signed
  in"`). The agent reports each result while it works, with screenshots and logs, and says whether the old version fails
  too. They come to your machine: look at them on the board, or `qarig report 57 --out report/`. The verdict follows
  from the results, so "everything passed" with two checks left out does not count as passed.
- **It asks before it gives up.** An agent that lacks an account or a decision asks you or the agent that dispatched it, and
  goes on with the answer (`qarig answer 57 "Use the test account"`). You can tell it something while it works (`qarig message`).
- **A command without an agent.** `qarig run --node mac-mini --repo my-app -- git log -1` runs it there and brings back the output and
  the exit code, without using any quota, also while an agent works on that machine. The machine's owner has to allow it.
- **The newest suitable model by itself.** Without a model in the agent's definition, every job takes the newest GPT Sol its
  machine has when it starts (for Claude Code, Sonnet), not Codex's own default, which is its most expensive one. A dispatch can set
  `--effort high` or name a `--model`.
- **Fix, then check again.** `qarig continue 57 --ref fix/login --only unfinished --prompt "The cookie is kept now"` runs on the same
  machine, in the same directory, with an agent that remembers the last round, for just the checks that had not passed.
- **No lost events, no double runs.** Nodes store events before they send them, and the hub acknowledges only what it
  has committed. Each execution is attempted at most once; after a crash you see `lost`, never a silent rerun.
- **Keeps the record.** For every job: the agent's raw output, every step, usage per API request, its own telemetry
  and transcript, and the exact definition it ran with. It stays on your machine, in files and a SQLite database. That
  includes secrets the agent printed: qarig masks only those it knows (`secrets.toml`). Files go after 30 days, the steps in the database stay.

## What it is not

- Not an IDE or chat UI, and not a replacement for the interfaces of Codex or Claude Code.
- Not a hosted service. qarig runs on your machines, keeps its records there and collects no telemetry for itself. The
  agents still send prompts, code and what they see, screenshots included, to their providers, as they do without qarig.
- Not a login broker. qarig launches the agent CLIs you installed and logged in to; it never handles your
  credentials.

## Claude Code support and how it is tested

qarig drives the `claude` CLI you installed and logged in to, in headless stream-json mode (`claude -p`); it does
not use the Agent SDK ([ADR 0007](docs/adr/0007-launch-users-claude-cli.md)). Each job gets its own MCP servers
(`--mcp-config` with `--strict-mcp-config`), its skills as a plugin, a session id chosen up front, and permissions
narrowed to its definition. `read-only` and `workspace-write` jobs load your own Claude Code settings but none of the
repository's, whose hooks would run whatever the job may do ([ADR 0030](docs/adr/0030-review-findings.md)); the agent is told to read
the project's `CLAUDE.md` itself. Claude Code's sandbox does not run on native Windows, so there `workspace-write` jobs can
edit files but get no shell tool. If your Claude Code settings would let a `workspace-write` job edit outside its
workspace, the node refuses such jobs and says which file and key to change. That is `permissions.additionalDirectories`;
an allow rule for `Edit` or `Write` without a path, or with an absolute path, `~` or `..`; and on macOS and Linux also
`sandbox.excludedCommands` and `sandbox.filesystem.allowWrite` paths outside the workspace. `qarig doctor` lists
them for your own settings and for the directories in `workspace_roots`, not for repositories below those. On Windows,
install the native build (`claude.exe`): npm's `claude.cmd` runs through `cmd.exe`, and `qarig doctor` warns
about it.

qarig's tests never run the real `claude` CLI
([ADR 0018](docs/adr/0018-claude-code-without-real-cli.md)). The runtime follows Claude Code's documentation and the
Agent SDK's published TypeScript types (the version and the date they were checked are in
[docs/validation.md](docs/validation.md#claude-code-documentation-check-2026-12-23) and in `qarig doctor`), and is
tested with hand-written stream-json fixtures and `fake-claude`, a test double that accepts only the CLI's documented
flags. Apart from an early spike that confirmed a few flags (S5), the real CLI has not been part of the project's
checks. If a job misbehaves, its raw output archive shows exactly what Claude Code sent.

## Quickstart (pre-release)

> **qarig is a pre-release.** Start with one machine; [more machines](#add-another-machine) come after. Its end-to-end tests drive the hub, the
> node and the runtimes with test doubles: `fake-codex`, which speaks Codex's `app-server` protocol, and
> `fake-claude`. With a real Codex (0.180.0-alpha.5, from the Codex app on Windows 11 and from ChatGPT.app on macOS)
> the quickstart was checked by hand for M1a: read-only and writing jobs, the sandbox, stopping a job and recovery
> after `up` was killed. What M1b added for Codex (skills, telemetry, per-request usage) was checked with
> the same version: on macOS with a real model, on Windows with a stand-in for the model API
> ([validation log](docs/validation.md)). Nothing has been checked with a real Codex on Linux. Expect rough edges, and keep the data directory separate from anything you care about.

You need [Rust](https://rustup.rs) (stable; on Windows with the Visual C++ build tools, which rustup offers to install), git, [Node.js](https://nodejs.org) 22 or later with
[pnpm](https://pnpm.io) 10 (for the board), and the [Codex CLI](https://github.com/openai/codex), installed and logged
in (`codex login`); to run Claude Code jobs, also [Claude Code](https://code.claude.com/docs), installed and logged in
([below](#run-claude-code-jobs)). Windows comes first below; macOS and Linux differ only where noted.

**1. Build and install from source.** The board is embedded at build time, so build it first:

```powershell
git clone https://github.com/jmaxzh/qarig
cd qarig
cd web; pnpm install --frozen-lockfile; pnpm build; cd ..
cargo install --path crates/qarig --locked
```

`cargo install` puts `qarig` into `~/.cargo/bin`, which rustup adds to `PATH`. (macOS and Linux: the same
commands, with `&&` instead of `;` if you like.)

**2. Write the starting configuration.** Pass the directories jobs may work in:

```powershell
qarig init --workspace-root C:\src
```

This writes `qarig.toml` (the hub, with one agent named `coder`) and `node\node.toml` (what this machine allows)
in qarig's data directory: `%LOCALAPPDATA%\qarig` on Windows, `~/Library/Application Support/qarig` on
macOS, `~/.local/share/qarig` on Linux (`QARIG_HOME` overrides it).

**3. Check `node.toml`.** Open `node\node.toml` in the data directory:

- `workspace_roots` lists the directories jobs may run in (absolute paths; empty allows none). Add more there.
- Run `qarig doctor`. If it does not find Codex (on Windows the Codex app keeps `codex.exe` inside its app
  package, which qarig looks for; an npm or other install must be on `PATH`), name the executable:

  ```toml
  [runtimes.codex]
  executable = 'C:\path\to\codex.exe'
  ```

**4. Start the hub and its local node.** On Windows, run it in your desktop session (not over SSH): Codex's sandbox
does not work outside it, and a node started over SSH refuses `read-only` and `workspace-write` jobs.

```powershell
qarig up
```

It prints a one-time board link, `http://127.0.0.1:7600/board/login?code=...`, valid for 10 minutes; open it in a
browser. If the link expired or was used, `qarig board` prints a new one while `up` keeps running. Ctrl+C stops
the hub and the node; jobs still running then end with the node and are reported `lost` when it starts again, never
rerun.

**5. Dispatch a first job and wait for it.** In another terminal:

```powershell
qarig dispatch --agent coder --workspace C:\src\my-repo --prompt "List the TODO comments in this repository."
qarig wait 1
qarig status 1
qarig logs 1 --tail 20
```

`dispatch` prints the job id (`#1` for the first job); `wait` returns when it has finished; `status --json` and the
other commands print the API's JSON. `qarig stop 1` stops a job.

To give jobs a checkout of their own, register the repository in `node.toml` and name it instead of a path:

```toml
[repos.my-repo]
path = 'C:\src\my-repo'
```

```powershell
qarig dispatch --agent coder --repo my-repo --ref feature/login --prompt "Fix the failing login test."
```

The node fetches the branch (or tag, or commit; without `--ref` the remote's default branch) from `origin` and runs the
job in a new git worktree, on no branch, so your own checkout stays as it is. A week after the last job in it ended the
node removes the worktree, unless it holds changed or untracked files or commits that no branch or remote has;
`qarig doctor` lists those it keeps. `--no-worktree` runs the job in your checkout itself.

**6. Let an orchestrator agent dispatch.** `qarig mcp` serves the MCP tools (`dispatch_job`, `wait_jobs`,
`get_job`, `get_job_steps`, `stop_job`, ...; [docs/api.md §7](docs/api.md#7-mcp-tools)) to the hub of this machine.

- Claude Code:

  ```powershell
  claude mcp add --scope user qarig -- qarig mcp
  ```

- Codex: add to `~/.codex/config.toml` (`%USERPROFILE%\.codex\config.toml` on Windows):

  ```toml
  [mcp_servers.qarig]
  command = "qarig"
  args = ["mcp"]
  ```

  Codex asks you to approve each call of these tools. Where no one can approve, as in `codex exec`, the calls fail
  unless the server's tools are approved in advance: add `default_tools_approval_mode = "approve"` to the table.
  Codex starts MCP servers with only a few of its own environment variables: if you set `QARIG_HOME`, add it to
  the table as well, for example `env = { QARIG_HOME = 'D:\qarig' }`.

Jobs are grouped on the board under the Codex thread or Claude Code session that dispatched them. The CLI and the MCP server refuse to
dispatch from inside a job that qarig runs, so an agent does not start jobs by accident.

### Run Claude Code jobs

Allow the runtime in `node.toml` (next to the ones already listed), and add an agent to `qarig.toml`; then restart
`qarig up`:

```toml
# node.toml
[policy]
allowed_runtimes = ["codex", "claude-code"]
```

```toml
# qarig.toml
[agents.claude-coder]
runtime = "claude-code"
permissions = "workspace-write"
```

`qarig doctor` shows which `claude` is used, whether it is logged in and how it is billed, and settings of yours
that would make the node refuse a job ([above](#claude-code-support-and-how-it-is-tested)). If `ANTHROPIC_API_KEY` is set, Claude Code bills jobs to that key rather than to your
subscription.

### Screens and phones

A machine offers a device by naming it in its `node.toml`; one job at a time gets it:

```toml
# node.toml
[resources.screen]
description = "The desktop"

[resources.phone]
description = "Android test phone"
probe = ["adb", "get-state"]
```

`probe` is a command of yours that says whether the device can be used now: exit code 0 means yes, 1 means it is in use
by someone else, anything else that it is missing. Without a `probe` the node takes the device for free.

The resource named `screen` is the machine's desktop. While its screen is locked, jobs that need it wait, no agent is started,
and they start by themselves once somebody unlocks it; whoever waits for the job is told. While a job has it, the screen stays on.
 An agent asks
for what it needs in its definition:

```toml
# qarig.toml
[agents.accept-gui]
runtime = "codex"
permissions = "full-access"          # the node must allow it: [policy] max_permissions
requires = { resources = ["screen"] }
verdict = "structured"
```

```powershell
qarig dispatch --agent accept-gui --platform windows --repo my-app --ref feature/login --prompt-file accept.md --check "A1=Reopen the tab: still signed in"
```

`qarig report <job> --out report/` then writes the results and their evidence to a directory. To use the Codex plugins of that
machine, computer use among them, the agent needs `user_plugins = true` and the node `allow_user_plugins = true` under `[policy]`.

An agent with `full-access` can do on that machine what you can. Offer it only on machines you would let it use.

### Skills and MCP servers

Put a skill in `skills/<name>/` in the data directory (with its `SKILL.md`) and name it in the agent's `skills`. A
job loads only the MCP servers its agent names, not your own. The node's owner decides what those may be, in
`node.toml`: `mcp_commands` (a command, or a command with the arguments it must start with), `mcp_urls` and
`mcp_secrets`. All three allow nothing until you fill them; `qarig doctor` names the entry each server needs
([docs/development.md §4](docs/development.md#4-data-directory)).

### Start at login

`qarig up` ends with its terminal. On Windows and macOS,

```powershell
qarig up --install
```

copies qarig into the data directory, runs the hub and its local node in the background, without a window, and
starts them whenever you log in. `qarig board` prints a login link for the board, `qarig doctor` shows whether
they run, and `logs/` in the data directory holds their logs. `qarig down` stops them and removes the start at login.
On Windows it needs `qarig-background.exe` next to `qarig.exe`: `cargo install --path crates/qarig-background
--locked`. Linux: run `qarig up` from a systemd user service of your own.

### Add another machine

You need SSH access from the hub's machine with a key (no password prompt), and an account that is logged in to the
desktop of the other machine: agents run in that session.

1. On the hub, register the node, and tell the hub how to reach it. Restart the hub after changing `qarig.toml`.

   ```powershell
   qarig node add mac-mini --token-file mac-mini.token
   ```

   ```toml
   # qarig.toml
   [nodes.mac-mini]
   ssh = "me@mac-mini"       # what you would type after `ssh`
   ```

   Connect once by hand (`ssh me@mac-mini`), so that the host key is known. The hub then keeps an SSH tunnel to it,
   through which the node connects; no port is opened to the network on either machine. The hub refuses a destination for
   which your `~/.ssh/config` forwards other ports (`LocalForward` and the like): give it a `Host` of its own. For a
   machine behind a jump host (`ProxyJump`), set `BatchMode yes` for the jump host there, so that its `ssh` never waits for
   an answer.

2. Copy qarig (on Windows also `qarig-background.exe`) and the token file to the machine. Both programs can be
   built there, or taken from a CI run's artifacts (kept for 7 days, not signed; `chmod +x qarig` on macOS).

3. On the machine, write the configuration, edit it as in step 3 of the quickstart, and install the node:

   ```sh
   ./qarig init --workspace-root ~/src
   ./qarig node install --token-file mac-mini.token
   ```

   Then delete both copies of the token file. The node starts whenever you log in. Set `QARIG_HOME` for these commands if the data
   directory should be elsewhere; the installed node keeps using it.

4. Add two lines to the machine's sshd configuration (`/etc/ssh/sshd_config`, on Windows
   `C:\ProgramData\ssh\sshd_config`), above the first `Match` line, and restart sshd. Without them a dropped network
   connection can block the tunnel for hours. qarig never changes this file; `qarig doctor` on the machine checks it.

   ```text
   ClientAliveInterval 15
   ClientAliveCountMax 3
   ```

`qarig status --nodes` and the board show each node and what is wrong with its tunnel.

**Upgrade a node** with the new version's files on the machine: `qarig node drain mac-mini --wait` on the hub,
`./qarig node install` there, `qarig node resume mac-mini` on the hub. If the new version does not start, the old
one is put back with its database, and the command says why. If the command itself was interrupted, by a dropped
connection for example, run it again: it first puts the old version back. macOS may ask again for permissions such as screen recording,
which it grants to one version of a program. `qarig up --install` upgrades the hub in the same way.

**Remove a node**: `qarig node uninstall` there (its data stays), `qarig node forget mac-mini` on the hub.

### Back up and restore

Stop the hub and copy the data directory without `node/` (that is this machine's node, which keeps its own records). To
copy only the database while the hub runs, use SQLite's backup (`sqlite3 qarig.db ".backup copy.db"`), not a plain
copy. The directory holds credentials (`api-token`, `secrets/`): keep copies as private as the original.

To restore, stop the hub, put the files back (delete `qarig.db-wal` and `qarig.db-shm` next to an older
`qarig.db`), and start it **once** with the command below. An installed hub is stopped with `qarig down`; run
`qarig up --install` again once it has settled.

```powershell
qarig up --after-restore
```

The restored records do not know what ran since the backup. So the hub first waits until every node has reported (or
stayed offline for `lost_after_s`, 15 minutes), takes over the jobs that still run, and ends every other unfinished job
from before the restore as `lost`; dispatch those again if you need them. New jobs wait meanwhile and get ids 100,000
higher.

The restore also brings back how the nodes were managed at the time of the backup. Add nodes again that were added since,
and repeat every `qarig node forget` and `qarig node drain` from since then: a forgotten node is registered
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
                                 │ SSH reverse tunnel)
┌────────────────────────────────┴─────────────────────────────────────────┐
│ node program — one per machine, in the logged-in user's session           │
│ Codex (app-server) · Claude Code (stream-json)                            │
│ raw output archive · OpenTelemetry receiver · transcripts · local outbox  │
└──────────────────────────────────────────────────────────────────────────┘
```

One Rust binary contains the hub, the node program, the CLI and the MCP server; the board is a React app embedded in
it. Details: [docs/architecture.md](docs/architecture.md).

## How it compares

From each project's documentation on 2026-12-24 and 25; we have not run them.

| Project | What it does | The difference |
|---|---|---|
| [Devin Outposts](https://docs.devin.ai/cloud/outposts/overview), [Cursor on your own machines](https://docs.grok.com/build/agents-window/cloud-agent/self-hosted/computer-use) | operate the desktop of your own Windows and Mac machines | their agent runs in their cloud and sends commands to your machine; qarig runs the Codex or Claude Code you installed there and keeps the records with you |
| [GOAT](https://github.com/goat-si/goat) | runs Codex, Claude Code and others on your own machines from one desktop or mobile app; operates desktop apps and physical phones | the closest one, and broader: a place to work with agents. Its README names no queue for a screen and no result per check |
| [ChatGPT remote connections](https://learn.chatgpt.com/docs/remote-connections) | work with Codex on another Mac or Windows PC of yours, with its computer use | you steer chats; no jobs an agent dispatches and no queue for the screen in its documentation |
| [Orca](https://github.com/stablyai/orca), [agent-orchestrator](https://github.com/OrchestratorInc/agent-orchestrator) | many agents in parallel, with an app to watch and steer them; Orca also on remote machines and with desktop control (beta) | made for writing code side by side; qarig is made for trying the result on other machines, and has no chat interface |
| [lobehub/acceptance](https://github.com/lobehub/acceptance) | skills that turn requirements into checks and a report | works on the machine the agent runs on; no other machines, no queue for devices |
| [agent-device](https://github.com/callstack/agent-device) | lets an agent operate phones, simulators, web pages and macOS and Linux desktop apps | a tool for the agent, not a dispatcher; a job in qarig can use it |
| [Simlock](https://github.com/callstackincubator/simlock) | leases phones and simulators across machines | no desktop screens and no agent jobs |
| Self-hosted CI runners | run scripts on your machines | you write the script; on Windows they usually run as a service, without a desktop |

## Roadmap

Done: one machine (M1a, M1b) and several machines (M2). Next, in this order:

1. **A complete acceptance run.** Done: a result per check, with the evidence on your machine; questions, messages, and going on
   where the last round ended; changes you have not pushed. Next: a real merge request, start to end.
2. **Fewer blocked runs.** Another agent when the first is out of quota; dispatching from any of your machines; preparing
   the environment; noticing that you are using the screen.
3. **For more people.** More agents through [ACP](https://agentclientprotocol.com), phones by model, prebuilt binaries,
   a docs site and v0.1.0.

Not planned for now: a team version, several hubs, a tool of our own to operate user interfaces.

## Contributing and security

Design discussion happens in issues; significant decisions are recorded as [ADRs](docs/adr/). How the code is
organised, built and tested: [docs/development.md](docs/development.md). Please report security issues privately as
described in [SECURITY.md](SECURITY.md).

## Acknowledgements

qarig learned from these projects; files adapted from them will be listed in `THIRD-PARTY-NOTICES`:

- [vibe-kanban](https://github.com/BloopAI/vibe-kanban) (Apache-2.0) — how to drive Codex, Claude Code and ACP agents.
- [Paperclip](https://github.com/paperclipai/paperclip) (MIT) — delivery semantics and recovery test scenarios.
- [Orca](https://github.com/stablyai/orca) (MIT) — transcript and usage parsing.
- [agent-orchestrator](https://github.com/OrchestratorInc/agent-orchestrator) (Apache-2.0) — persistent device leases.
- [Agent Client Protocol](https://agentclientprotocol.com), [Model Context Protocol](https://modelcontextprotocol.io),
  [OpenTelemetry](https://opentelemetry.io), [Semi Design](https://semi.design).

qarig is an independent project and is not affiliated with OpenAI, Anthropic, Zed, JetBrains or the projects above.

## License

[MIT](LICENSE). Adapted third-party code keeps its original license.
