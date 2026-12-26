# Development

How the code is organised, how the pieces are started and wired, where they keep their files, and how to test and
run them. The design is in [architecture.md](architecture.md); the wiring described here is decided in
[ADR 0020](adr/0020-m1a-integration-contract.md).

## 1. Setup

- Rust stable (`rust-toolchain.toml`; minimum version in the root `Cargo.toml`), edition 2024.
- For the board: Node.js 22 or later and pnpm 10.
- Windows: long paths are often not enabled, so paths must stay below 260 characters. Keep directory and file names
  short, in code (job directories are `jobs/<job>-<attempt>-<epoch>`) and in tests.
- No agent CLI and no account is needed to build and test. Tests never run the real `codex` or `claude` CLI
  ([ADR 0018](adr/0018-claude-code-without-real-cli.md)); `fake-codex` stands in for Codex and `fake-claude` for
  Claude Code (§5).

## 2. Crates

Dependencies only point downwards (architecture §13). Shared dependency versions live in the root `Cargo.toml`;
crates use `name.workspace = true`.

| Crate | What lives there |
|---|---|
| `qarig` | The binary: CLI commands, the MCP server (`qarig mcp`, stdio), and the wiring that starts the hub and the node (`up`, `node run`). Depends on all crates below. |
| `qarig-hub` | Scheduler, leases, the SQLite database and its migrations (`migrations/`, a public contract), the HTTP API, the board's static files and server-sent events, the node protocol endpoint and the blob endpoint, the SSH tunnels to the nodes. Entry point `Hub::start`. |
| `qarig-node` | The node program: hub connection and handshake, the SQLite outbox, attempt execution at most once, crash recovery, resource probes, the secrets file. Entry point `Node::start`. |
| `qarig-runtimes` | The `Runtime` and `AgentSession` traits and their types (launch plans, job directories, raw archive, approvals, redaction), the runtime registry, and the runtimes themselves: `codex` (M1a), Claude Code (M1b), ACP (planned). |
| `qarig-protocol` | Shared types: node protocol frames and events, HTTP API and MCP types, configuration files, domain types. Generates `docs/schemas/` and `web/src/generated/`. Depends on nothing in the workspace. |
| `qarig-platform` | Platform differences: the data directory, user-only files, the data directory lock, interactive session checks, process trees. Depends on nothing in the workspace. |
| `qarig-background` | Windows only: the small program without a window that the scheduled task starts; it runs qarig in a job object and starts it again (§4.4). Builds everywhere, does nothing elsewhere. |
| `qarig-testkit` | Test-only (`publish = false`): helpers that start a hub and a node in-process, the `fake-codex`, `fake-claude`, `fake-ssh` and `fake-program` test doubles, the `test-node` and `test-hub` binaries (the node and the hub programs in processes of their own), the end-to-end tests. May depend on every crate; only the `qarig` crate's integration tests use it, as a dev-dependency. |

Conventions: `thiserror` in libraries, `anyhow` only in the binary and tests; no `unwrap()` or `expect()` in library
code outside tests; doc comments on every public item; libraries log with `tracing`, only the binary installs a
subscriber. Changes to `qarig-protocol`, `qarig-platform` and the runtime traits are additive.

## 3. Entry points

The binary and the end-to-end tests start the hub and the node through these functions and nothing else. Both run
their work in background tasks on the caller's Tokio runtime.

```rust
// qarig-hub
let mut options = HubOptions::new(data_dir, hub_config);   // 127.0.0.1 and the configured ports
options.api_addr = "127.0.0.1:0".parse()?;                  // tests: any free port
options.ssh = path;                                         // tests: `fake-ssh` instead of the system's ssh
let hub: HubHandle = Hub::start(options).await?;
hub.api_addr(); hub.node_addr();                            // the bound addresses
hub.api_url(); hub.node_url();                              // http://127.0.0.1:<p>, ws://127.0.0.1:<p>/v1/node
let link: String = hub.board_login_url()?;                  // a fresh one-time board login link
let token: NodeToken = hub.provision_node(&NodeName::new("win-laptop")).await?; // create or rotate
hub.shutdown().await?;

// qarig-runtimes
let registry = default_registry(&node_config);              // the runtimes the node's policy allows
let codex = CodexRuntime::new(CodexOptions::new().with_executable(path).with_codex_home(dir));
let claude = ClaudeCodeRuntime::new(ClaudeOptions::new().with_executable(path).with_config_dir(dir));

// qarig-node
let node: NodeHandle = Node::start(NodeOptions::new(node_dir, hub.node_url(), token, node_config, registry)).await?;
node.shutdown().await?;
```

- `default_registry` runs the Codex the node finds (the newest installation; on Windows inside the Codex app
  package), or the executable set in `node.toml` (`[runtimes.codex] executable`).
- When the policy allows `claude-code`, `default_registry` adds the Claude Code runtime. It runs the `claude` the
  node finds (the newest on `PATH`, in the native installer's `~/.local/bin` or in npm's global directory; never the
  copy inside Claude's desktop app), or the executable set in `node.toml` (`[runtimes.claude-code] executable`).
  `ClaudeOptions::with_config_dir` sets `CLAUDE_CONFIG_DIR` for it, where it keeps its transcripts. Building a
  runtime runs nothing; `detect` and `prepare` run the CLI (tests point it at `fake-claude`, never at a real
  `claude`).
- A launch plan's `files` are text the node writes into the job directory; its `copies` are directories the node
  copies inside the job directory (regular files and directories only, never out of it), for example a skill
  unpacked into `skills/<name>/` into the plugin directory a Claude Code job loads (`plugin/`).
- The Codex runtime asks the operating system whether it runs in the desktop session; in Windows session 0 it
  refuses `read-only` and `workspace-write` jobs (architecture §11). `CodexOptions::with_interactive_session` gives
  the answer instead: the test kit's runtimes (`qarig_testkit::fake_codex_options`) say `true`, so tests behave
  the same over SSH as in the desktop session, and a test acts as a node in session 0 with `false`.
- The options decide; the configuration keys that say the same (`[hub] data_dir`, `api_port`, `node_port`;
  `[node] data_dir`, `hub_url`, `token_file`) are read by the binary only, which turns them into options.
- `Hub::start` returns once the hub serves requests. `Node::start` returns once the node's local state is ready and
  does not wait for the hub; tests wait for the node to appear online (`GET /api/v1/nodes`, with
  `qarig_testkit::eventually`).
- `provision_node` returns the token and keeps only its id and derived key; whoever calls it hands the token to the
  node (protocol §3). The node named `local` (`qarig_hub::LOCAL_NODE_NAME`) is recorded as the hub's own machine.
- The option structs are `#[non_exhaustive]`: build them with `new` and set fields afterwards, so a field added later
  does not break callers.
- Until a piece is implemented, its functions return a `NotImplemented` error.

### `qarig up`

1. Find the data directory: `QARIG_HOME`, else the platform default (`qarig_platform::data_dir`).
2. Read `qarig.toml` from it and `node/node.toml` below it; a missing file means the defaults (the default node
   policy allows no runtime, so `up` suggests `qarig init`, which writes starting files).
3. `Hub::start(HubOptions::new(data_dir, hub_config))`.
4. `provision_node(LOCAL_NODE_NAME)` and write the token to `node/node-token`, or to `[node] token_file` when set
   (`write_private_file`), where `node run` reads it. This happens on every start; the previous token is revoked.
5. `Node::start` with `node/`, `hub.node_url()`, the token, the node configuration and `default_registry`.
6. Write `ready` into the status files (§4.4) and print `board_login_url()`; on Ctrl+C (also Ctrl+Break on Windows and SIGTERM on Unix, so scripts and service
   managers can stop it) shut down the node, then the hub.

`up --install` and `node install` start the same programs with `--background` (§4.4).

`qarig node run` does steps 1, 2 and 5 only, with the token from `[node] token_file` (default `node/node-token`)
and `[node] hub_url`.

## 4. Data directory

qarig's data directory is `QARIG_HOME`, or `%LOCALAPPDATA%\qarig` on Windows,
`~/Library/Application Support/qarig` on macOS, `$XDG_DATA_HOME/qarig` (or `~/.local/share/qarig`) on
Linux. It is created readable only by the user. The hub uses it directly; a node always uses its `node`
subdirectory, on the hub's machine and elsewhere.

```text
<data dir>/                  the hub (qarig_hub::layout)
├─ qarig.toml            hub configuration; agent instruction paths are relative to this directory
├─ qarig.db              the database (WAL: also -wal and -shm), a public contract (data-model.md)
├─ hub.lock                  only one hub per directory
├─ hub-status.json           the running hub's status (§4.4)
├─ api-token                 user-only; kept across restarts
├─ secrets/
│  ├─ node-keys              user-only: derived node keys K (protocol §3)
│  └─ account-hmac-key       user-only (data-model.md §1)
├─ blobs/                    content-addressed blobs and partial uploads (inner layout: the hub's)
├─ bin/                      the installed qarig, on Windows also qarig-background.exe (§4.4)
├─ logs/                     log files of programs in the background: <hub|node|launcher>-<date>.log, seven of each
├─ upgrade.json, upgrade-*/  an upgrade that is not decided yet; databases backed up by the latest one
├─ tunnels.json              the `ssh` processes of the tunnels, while they run
├─ install.lock              only one `install` or `uninstall` at a time
├─ downloads/                evidence `qarig mcp` fetched for its caller, for a week
├─ skills/<name>/            skill directories named by agents' `skills`; packed into bundles (below)
└─ node/                     the node (qarig_node::layout)
   ├─ node.toml              node configuration: policy, resources, limits
   ├─ node.db                identity, outbox, launch records (data-model.md §6)
   ├─ node.lock              only one node program per directory
   ├─ launcher.lock          Windows: held by qarig-background (the hub's is in the data directory)
   ├─ node-status.json       the running node's status (§4.4)
   ├─ node-token             user-only; written by `up` (local node) or `node install`
   ├─ secrets.toml           user-only: values of ${node:NAME} secrets (§4.1)
   ├─ incoming/              code sent along with jobs, while their worktrees are made
   ├─ bundles/<sha256>.tar   skill bundles fetched from the hub, verified (below)
   ├─ jobs/<job>-<attempt>-<epoch>/   attempt directories (qarig_runtimes::JobDir)
   │  ├─ evidence/<sha256>   copies of the files the agent showed for its checks
   │  ├─ skills/<name>/      the attempt's skills, unpacked from their bundles
   │  └─ bundles.txt         digests of the bundles the attempt used, one per line
   └─ worktrees/             git worktrees for jobs, unless `[node] worktree_root` names another place
```

An attempt directory holds, among others, the raw archive `protocol.ndjson` and `otel/otlp.bin`, the telemetry its
endpoint received (§4.2).

A skill bundle is the skill directory packed as a deterministic POSIX `ustar` archive (regular files only,
sorted paths, mode 0644, time 0, media type `application/x-tar`), so the same content always has the same digest;
the hub stores it as a blob and `start_job.bundles` refers to it.

While it prepares an attempt (protocol §7.3), the node fetches every bundle of `start_job.bundles` from the hub's blob
endpoint (protocol §9), checks its size and digest, and keeps it as `bundles/<sha256>.tar`, so a bundle is fetched
once however many attempts use it; a cached copy is checked again before every use. It then unpacks each skill of the
definition into the job directory's `skills/<name>/`, where the runtime finds it. It refuses with `invalid_request`,
naming the skill and the problem, a bundle of more than 64 MiB or 4096 files, an entry that is not a regular file or
a directory (links included), an absolute path, a `..` component, `\` or `:` in a path, a missing `SKILL.md` at the
root and, on Windows, a full path longer than 259 characters (programs open no longer one without long path
support). On every platform it also refuses skill names and path components that name another file on Windows: a
device name (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`, in any case, also with an extension such as
`nul.txt`) and a name that ends in a dot or a space (`qarig_platform::paths::portable_name_problem`); the hub
refuses the same in `skills` names and in the files of `skills/<name>/` when it builds the agent, at start and at
dispatch. When writing a skill fails halfway (a full disk, a name the file system refuses), the node removes the
partly written `skills/<name>/`, so the job directory matches the refusal. A bundle the hub cannot deliver now (no connection, an error of the hub) is a temporary rejection
(`capacity`); one it does not hold or whose bytes do not match is lasting (`invalid_request`). When the node starts, it
removes the cached bundles that no job directory lists in its `bundles.txt`, so the cache is kept as long as the job
directories that used it, and at most until the next start after they were removed (§4.3).

A machine that only runs a node has the same `node/` directory, `bin/` and `logs/`, and nothing of the hub. Because `up` and `node run` use
the same directory on one machine, they are the same node, and `node.lock` keeps them from running at once.

### 4.1 Secrets

MCP server definitions refer to secrets as `${node:NAME}`; the hub stores and forwards the references, and only the node
resolves them, while preparing an attempt. The node reads the values from `node/secrets.toml`
(`qarig_node::secrets::FileSecrets`):

```toml
MOBILE_TOKEN = "..."
```

- A flat table: names are letters, digits and `_`, not starting with a digit; values are strings.
- The owner writes the file; qarig never does. It must be readable only by the user (the node's data directory
  already is).
- It is read again for every attempt, so changes apply without a restart. A missing file means no secrets; a
  reference the file does not hold rejects the attempt with `invalid_request`.
- Values reach MCP servers through environment variables only and are masked in everything that leaves the node
  (`LaunchPlan::resolve_secrets`).
- A definition may refer only to the names `node.toml` lists in `[policy] mcp_secrets`; any other reference rejects
  the attempt with `policy_denied` before the file is read. Likewise a URL MCP server must lie under a prefix in
  `[policy] mcp_urls`, and a command server must match `[policy] mcp_commands` (a string allows the command with any
  arguments, an array only with the arguments it starts with):

  ```toml
  [policy]
  mcp_commands = ["uvx", ["npx", "-y", "some-mobile-mcp"]]
  mcp_urls = ["https://mcp.example.com/"]
  mcp_secrets = ["MOBILE_TOKEN"]
  ```

  `mcp_urls` and `mcp_secrets` are empty by default, so URL servers and secrets are refused until the owner lists
  them; `qarig init` writes both empty, with a comment, and `qarig doctor` names every agent MCP server the
  local node's policy would refuse and the entry to add (`mcp policy`).

### 4.2 Telemetry

Unless `[node] telemetry = false` in `node.toml` (the default is `true`), `Node::start` also starts the node's OTLP
receiver on `127.0.0.1`, on a free port (architecture §9.1). Each attempt gets an endpoint of its own while it is
prepared, which the runtime hands to the agent (`JobSpec.telemetry`); it closes 10 s after the attempt ended. With
`telemetry = false`, or when the receiver cannot bind, agents get no endpoint: Codex's exporters are switched off, as
in M1a; Claude Code gets no OpenTelemetry variables of qarig's own (the `OTEL_*` variables the node inherited are
still removed), so its own telemetry follows the user's Claude Code settings, as ADR 0023 leaves it, and the job has
only its usage totals. The endpoint listens on loopback only, and the node forwards only allow-listed attributes to
the hub.

### 4.3 Repositories, tunnels, the user's plugins and how long files are kept

Configuration of M2 ([ADR 0025](adr/0025-m2-multiple-machines.md)).

| File | Key | Default | Meaning |
|---|---|---|---|
| `node.toml` | `[repos.<name>] path` | none | a git repository's checkout on this machine (absolute). Jobs name the repository, so it has the same name on every node. Names are `[a-z0-9][a-z0-9._-]{0,63}` |
| `node.toml` | `[node] worktree_root` | `worktrees/` in the node's data directory | where jobs get their worktrees (absolute). Choose a short path on Windows |
| `node.toml` | `[policy] allow_user_plugins` | `false` | whether agents with `user_plugins` may run: with every plugin and MCP server of the machine's own Codex configuration, whatever `mcp_commands` and `mcp_urls` say |
| `node.toml` | `[node] keep_job_dirs_days` | `7` | days a job directory is kept after its job ended, once its files are uploaded; for 14 days, or this long if that is longer, when the hub never took them. `0`: for good |
| `node.toml` | `[node] keep_worktrees_days` | `7` | days a worktree is kept after the last job that used it ended; one with something to keep stays. `0`: for good |
| `qarig.toml` | `[agents.<name>] user_plugins` | `false` | run the agent with the node's own Codex plugins; a configuration error unless `runtime = "codex"` and `permissions = "full-access"` |
| `qarig.toml` | `[nodes.<name>] ssh` | none | the SSH destination the hub keeps a tunnel to: one word that does not start with `-` |
| `qarig.toml` | `[hub] keep_files_days` | `30` | days the hub keeps the files nodes uploaded for a job after it finished. `0`: for good |

A repository's checkout and the worktree root count as `workspace_roots` without being listed there. The files and
worktrees of a job that is still using them are never removed. The rules for removing are in
[architecture §9.7](architecture.md#97-scope-and-privacy); in the code they are `cleanup::examine` (worktrees) and
`cleanup::clean_job_dir` in `qarig-node`, and `blobs::remove_expired` in the hub.

A worktree is created in `<worktree_root>/<repo>-<job>-<lease epoch>`. git must be 2.31 or later (`doctor` checks it; tested
with 2.56) and needs a remote named `origin` and a login that works without a prompt (an ssh agent, a credential helper
that has the login). The file `.qarig-worktrees` in the worktree root is created on first use. If it is missing while
worktrees are recorded there, jobs wait with `repo_unavailable`: mount the disk, or, if the worktrees were deleted by
hand, create an empty file of that name. What a preparation that failed or was
stopped left is removed right after its end is reported; what a crash left, when the node starts or when the hub sends the
attempt again.

### 4.4 In the background

`qarig node install` and `qarig up --install` run the node program or the hub in the background and start it at
login ([ADR 0025](adr/0025-m2-multiple-machines.md)); `node uninstall` and `down` undo it and keep the data. The code is
in `qarig/src/commands/install.rs` and `install/upgrade.rs`, `qarig/src/program.rs` (status, request to stop),
`qarig_platform::service` (what is registered) and `qarig-background`.

**What is registered.** Per data directory, under a name with a hash of its path (`qarig-node-<hash>`), so that two
data directories do not replace each other:

- Windows: a scheduled task (`schtasks /Create /XML`; a data directory whose path contains `%...%` is refused, since the
  Task Scheduler would replace it) that runs `bin\qarig-background.exe "<data dir>" <node|hub>` when
  the user logs on. That command line is a contract between versions. The launcher puts itself into a job object that
  ends all its processes when it closes, starts `qarig.exe` next to it with `QARIG_HOME` set and no console
  window, and starts it again after 2 seconds, doubling to 5 minutes, unless it ended with exit code 0.
- macOS: `~/Library/LaunchAgents/io.github.jmaxzh.qarig.<node|hub>-<hash>.plist`, loaded into `gui/<uid>`. launchd
  starts qarig with `QARIG_HOME` and the `PATH` that `install` ran with (plus `~/.local/bin`, `/opt/homebrew/bin`
  and `/usr/local/bin` when they exist), and starts it again unless it ended with exit code 0. Run `install` again after
  changing `PATH`.
- Linux: nothing; the commands say so.

**`--background`** (hidden; what the registration starts) makes `up` and `node run` log to `logs/` instead of stderr and
watch for a request to stop. The hub does not log the board's login link; use `qarig board`.

**Status file.** Every hub and node program, in the foreground too, writes `hub-status.json` or `node/node-status.json`:
`version`, `pid` and `startTime` (together they identify the process), `sessionId` (Windows), `background`, `state`
(`starting`, `ready`, `failed`), `startedAt` and `lastError`. A clean stop removes it. One whose process is gone means that
the program does not run. Versions read each other's files, so fields are only added.

**Stopping.** The stopper writes `hub-stop.json` or `node/node-stop.json` with the process it means (`pid`, `startTime`),
which works from an SSH session too. The program looks for it twice a second, stops in order and exits with 0. If that
takes longer than 45 seconds, or it was not ready yet, the task or the LaunchAgent is ended. The locks `hub.lock`,
`node.lock` and `launcher.lock` tell when everything is gone. A program started by hand is never stopped.

Unless `--force` was given, the request says `onlyIfIdle` and has an `id`, and the program decides, since only it knows of
jobs it is still preparing. In one step it either sees that none is being prepared or runs and takes no new one (it
rejects them as `draining`, which the hub tries again later), or declines and goes on. It answers in `*-stop-answer.json`
(`id`, `jobs`). No answer within 15 seconds counts as declined, and the request is withdrawn. For the hub's `down` and
`up --install` only the jobs of its local node count: they end with the program, while jobs on other nodes go on and
report to the hub when it is back.

**Upgrading** is `install` with another version. It copies the new files to `bin/*.new-<id>`, stops the program (see
above), and then, holding the locks, writes `upgrade.json`, backs up each database to `upgrade-<id>/` as one file (what is
still in the write-ahead log included), renames the old files to `*.old-<id>` and the new ones into place, registers and
starts. The new program **removes `upgrade.json` when it is ready**. That decides the upgrade: from then on nothing puts
the old database back. If it fails twice, gives no sign of life for 30 seconds or is not ready after 3 minutes, databases
and programs are put back in this order. That only renames and removes files, so it works on a full disk, and it can be
interrupted anywhere and called again. An `install` that finds `upgrade.json` (the earlier one was interrupted) does the
same first. A token given with `--token-file` is replaced by the old one again. Whatever fails after the program was
stopped, the program is started again if it was installed. What an upgrade left behind is removed when the program is
ready after a later start.

## 5. Tests

| Kind | Where |
|---|---|
| Unit tests | next to the code (`#[cfg(test)]`) |
| Protocol round trips, test vectors, configuration, generated schemas | `crates/qarig-protocol/tests/` |
| Runtime interface, driven like the node drives it | `crates/qarig-runtimes/tests/` |
| Process trees (own harness) | `crates/qarig-platform/tests/` |
| End-to-end: hub, node and runtime together | `crates/qarig-testkit/tests/` |
| End-to-end through the binary: `qarig up`, the CLI, `qarig mcp` | `crates/qarig/tests/e2e_*.rs` |
| Programs in the background, with the real binary; the launcher with `fake-program` | `crates/qarig/tests/background.rs`, `crates/qarig-background/tests/` |

Tests that need a repository run the real git in temporary directories, with a configuration of its own
(`GIT_CONFIG_GLOBAL`, `GIT_CONFIG_NOSYSTEM`; in `qarig-node` through `testgit`), so git must be installed.

Rules: bind to `127.0.0.1:0`, never to fixed ports; no network access, no installed agent CLI, no login; temporary
directories with short names; wait for conditions (`eventually`), never for fixed times.

Tests change nothing on the machine: no scheduled task, LaunchAgent, sshd setting or environment variable, and no `ssh`
runs. What would be registered is compared with snapshots (`qarig-platform/src/service/snapshots/`); installing and
upgrading is tested against an implementation of `qarig_platform::service::Service` of the tests' own
(`commands/install/tests.rs`). So never run `node install`, `node uninstall`, `up --install` or `down` through the binary
in a test (only on Linux, where they refuse), and never `doctor`, which runs the machine's `codex` and `claude`.

### 5.1 The test kit and `fake-codex`

`qarig_testkit::TestCluster::start(&fake_codex!())` starts a hub and its `local` node the way `qarig up`
does, in a temporary directory with `home/` (the data directory, with `home/node/`), `codex/` (`CODEX_HOME`) and
`work/` (the node's only workspace root). The hub defines one agent, `tester` (Codex, `workspace-write`). The
cluster gives the hub and node handles, the API token, and the paths; `shutdown` stops both and removes the
directory.

`fake-codex` is a binary of the test kit that stands in for the `codex` executable: the node's Codex runtime runs it
through `CodexOptions::with_executable`. It answers `--version` and speaks the `app-server` JSON-RPC protocol as far
as the runtime uses it. It reads its scenario from `fake-codex.json` in its `CODEX_HOME`
(`qarig_testkit::write_fake_codex_scenario`); every cluster has its own, so tests running in parallel never share
a scenario through environment variables (`FAKE_CODEX_SCENARIO` overrides the file for manual runs). Scenarios:
`success` (thinking, a command, a file change, usage, the account's quota, a JSON final message), `failing-command`, `approval` (server
requests the runtime must answer), `until-interrupted`, `until-released` (a thinking step every 100 ms, or
`"stepsPerTick": n` of them, until the file `release` appears in `CODEX_HOME`, then it ends like `success`),
`long-message` (a 10,000-character message), `crash` (exits mid-turn), `extra-mcp` (an MCP server that is not the
job's is active), `chatgpt-apps` (the server of ChatGPT apps is active), `ignore-stdin` (keeps running when its input closes and leaves a grandchild behind), `config-error`
(exits at once), `script` (plays the `turns` of `fake-codex.json`, `qarig_testkit::script`: calls the tools of the job's MCP servers, writes files, waits for `turn/steer`; `write_fake_codex_script` writes it), `rollout-mismatch` (like `success`, but its rollout does not add up to the totals it reports). `"rateLimits": {...}` in `fake-codex.json` is what it answers to `account/rateLimits/read`. `"grandchild": true` in `fake-codex.json` leaves a grandchild behind in any scenario (its pid and
start time in `grandchild.pid`). Like Codex it refuses quoted `-c` keys; like Codex 0.180 it lists every MCP server of
its `-c` overrides and configuration files in `mcpServerStatus/list`, switched-off ones included, and reports the
overrides in `config/read`. When `-c otel.exporter` names an `otlp-http` endpoint it sends OTLP logs there at the end
of every turn, shaped like the Codex events of spikes S1 and S4: a `codex.user_prompt` record and one
`codex.sse_event` record per response, whose token counts add up to the turn's usage (`success` adds a 2-token
background request first), each with `conversation.id`, an account id and an e-mail address
(`FAKE_CODEX_ACCOUNT_ID`, `FAKE_CODEX_EMAIL`), and when its input closes one metric data point to
`-c otel.metrics_exporter`; it logs each export's answer. Its rollout file (under `CODEX_HOME/sessions`, named uniquely
per process) gets a `token_usage_record` line per response that the totals count, with the same token values as the
response's telemetry record and a response id unique to the process, so the hub can reconcile and match them. It logs its command line, its pid and start time, qarig's environment variables and
every message it receives to `fake-codex.log` in `CODEX_HOME` (or `FAKE_CODEX_LOG`), so tests can check what qarig
sent and how often an agent started. Tests check that a process is gone by pid and start time
(`qarig_testkit::logged_process`, `grandchild_process`, `running_process`): operating systems reuse pids, Windows
within seconds. Cargo exposes the binary's path only to the test kit's own integration tests, through the
`fake_codex!()` macro; the `qarig` crate's tests find it next to the `qarig` binary
(`qarig_testkit::workspace_binary`), so build it first with `cargo test --workspace` or
`cargo build -p qarig-testkit --bins`. `tests/codex_runtime.rs` drives the Codex runtime against it without a hub
or node.

### 5.2 `fake-claude` and the Claude Code fixtures

No test runs the real `claude` CLI ([ADR 0018](adr/0018-claude-code-without-real-cli.md)). The Claude Code runtime is
covered in three ways:

- Unit tests of the command line, the job files and the permission table on each host (`src/claude/args.rs`),
  written against the CLI reference.
- Hand-written stream-json fixtures in `crates/qarig-runtimes/tests/fixtures/claude/`, each naming the
  documentation page and the Agent SDK type version it follows, replayed through the parser with `insta` snapshots of
  the steps, the usage and the end-of-turn decision (`src/claude/snapshots/`). Lines starting with `#` are comments;
  `#> verdict` (the job asked for a verdict), `#> interrupt` (qarig sent the interrupt) and `#> stderr <text>`
  are directives of the replay. After a parser change, review the changed snapshots (`cargo insta review`, or run
  the test with `INSTA_UPDATE=always` and read `git diff`).
- `fake-claude`, a binary of the test kit that stands in for `claude` (`ClaudeOptions::with_executable`). It accepts
  only the flags of the CLI reference (an unknown flag fails with exit code 1, like the CLI), refuses a prompt on the
  command line, checks that `--session-id` is a UUID and that the files qarig names exist and parse, answers
  `--version` and `auth status`, reads stream-json on stdin, writes messages shaped after the Agent SDK types,
  answers the `interrupt` control request, writes a transcript of its own format to
  `projects/<encoded directory>/<session id>.jsonl` in its `CLAUDE_CONFIG_DIR`, and, when telemetry is switched on,
  sends `claude_code.api_request` log records over OTLP/HTTP with protobuf to `OTEL_EXPORTER_OTLP_LOGS_ENDPOINT`, else
  to `OTEL_EXPORTER_OTLP_ENDPOINT/v1/logs`, with token counts that add up to the result's `modelUsage`; like Claude
  Code it reads these variables from the `env` of the settings files (the user's `settings.json` in its
  `CLAUDE_CONFIG_DIR`, the working directory's `.claude/settings.json` and `settings.local.json`, then `--settings`)
  before its environment (with `--setting-sources` only the layers named there, and it logs which events the loaded layers
  have hooks for), and ignores the telemetry variables a repository may not set in the project and local ones
  (apart from values that turn telemetry off). It reads its
  scenario from `fake-claude.json` in its `CLAUDE_CONFIG_DIR` (`qarig_testkit::write_fake_claude_scenario`;
  `FAKE_CLAUDE_SCENARIO` overrides it for manual runs) and logs its command line, the names of its environment
  variables (values only of qarig's own non-secret ones), whether each MCP server's `${VAR}` references resolve,
  and every line it receives, to `fake-claude.log` there.

Scenarios: `success` (thinking, an answer, `structured_output` when `--json-schema` is given; also named
`structured`, `init-before-prompt` and `grandchild`, which leaves a grandchild behind), `tools` (Bash, TodoWrite,
Write, an MCP tool of the job, a denied WebFetch, a subagent with a transcript of its own, two models in
`modelUsage`), `no-structured`, `is-error` (`subtype: success` with `is_error: true`), `until-interrupted`,
`ignore-interrupt` (never answers the interrupt, exits when its input closes), `hang` (also ignores its input
closing), `crash` (exits with code 3 mid-turn, no result), `extra-mcp` (`system/init` lists a server that is not the
job's), `wrong-permission-mode` (`system/init` reports `default`), `not-logged-in` and `api-key` (what `auth status`
reports), `rate-limited` (a rejected `rate_limit_event`), `otel-missing` (no telemetry), `otel-mismatch` (telemetry
that does not add up), `init-after-prompt` (`system/init` only after the first prompt). In `fake-claude.json`,
`"grandchild": true` and `"initAfterPrompt": true` apply to any scenario.

`tests/claude_runtime.rs` drives the runtime against these scenarios without a hub or node; the binary's path comes
from the `fake_claude!()` macro, and `qarig_testkit::fake_claude_options` points a runtime at it, with
`managed/` in its `CLAUDE_CONFIG_DIR` as the managed settings directory, so that the machine's own managed settings
never change a test's result. It also covers what the runtime does without fake-claude running: settings files that
widen a `workspace-write` job (in the test's configuration, managed and workspace directories) refuse it, and on
Windows a batch file that the standard library refuses to start is explained.

`fake-ssh` stands in for `ssh` (`HubOptions::ssh`), contacts no machine and does what `fake-ssh.json` next to it says: it
listens on a port that stands for the node's 7601 and forwards it to the hub, with or without saying so, or fails like
`ssh` with a port that is taken or an unknown host. `fake-program` stands in for qarig in the launcher's tests.

### 5.3 End-to-end tests

The M1a acceptance criteria are tested end to end, with `fake-codex` in place of Codex:

| Test | What it shows |
|---|---|
| `qarig-testkit/tests/e2e.rs` | a job dispatched through the API completes with steps of every kind, final message, token use, a structured verdict and its raw archive uploaded as a blob; a stopped job leaves no process behind (agent and grandchild) 10 s later; a job of an agent with skills runs with the skill unpacked in its job directory, which fake-codex receives in `skills/extraRoots/set` and as a `skill` input item, and the bundle stays cached on the node; a node in Windows session 0 (acted out) refuses `read-only` and `workspace-write` Codex jobs with `runtime_unavailable` and runs `full-access` ones |
| `qarig-testkit/tests/models.rs` | a job without a model gets the newest Sol fake-codex lists, not Codex's default or a hidden one; a dispatch chooses model and effort, and one nobody has fails at once with those there are; a provider of the user's own keeps its model; a continued session keeps its model when a newer one appears, a new session takes it |
| `qarig-testkit/tests/commands.rs` | a command brings back its output, standard error included, and its exit code, starts no agent and is read by no shell; it runs beside an agent on a node that runs one at a time, and stopping it ends its process; the node's owner has to allow it, on the hub's machine twice |
| `qarig-testkit/tests/desktop.rs` | a job that needs the screen waits while it is locked, whoever waits is woken once, other jobs run meanwhile, and it starts by itself once unlocked; a job waits until somebody logged in to the agent, which the node notices without a restart |
| `qarig-testkit/tests/checks.rs` | several results in one call are recorded and answered one by one; an agent reports checks with evidence in Chinese paths, the verdict follows from them and not from what it says, the files are served harmlessly; wrong reports are answered, gaps asked for once and then `blocked`; a changed result changes the verdict; a task's report keeps checks with the same id and another title apart; results and evidence survive a hard-killed node; the same with Claude Code's double |
| `qarig-testkit/tests/messages.rs` | an agent asks, who waits is woken once, the answer reaches it and the job goes on; nobody answers, or the job is stopped meanwhile; messages to both agents while they work, one that comes when Claude Code's turn is over, an answer faster than the end of the turn; a Claude Code job continued in a copy of its session. Continuing in a worktree, with a fixed version, is in `worktrees.rs` |
| `qarig-testkit/tests/telemetry.rs` | a Codex job's telemetry reaches the hub through the attempt's endpoint: `otel_events` rows without the e-mail address or account id, `usage_requests` rows of source `otel` with derived ids, the `usage_sources` row once the endpoint closed, the `otel` artifact without personal values, and `sessions.account_hmac` set to the account's HMAC; the attempt's environment fingerprint (labels and digests of `CODEX_HOME`'s files, fake-codex's report, the new repository's git state) without the test machine's paths or the configuration's secret, the session's CLI version, model and billing mode, the quota at the end, `concurrent_jobs` once the account is known, and the next job's quota at the start |
| `qarig-testkit/tests/e2e_claude.rs` | a Claude Code job (`TestCluster::start_with_claude`, its runtime running `fake-claude`) completes with steps of every kind (a subagent's with `parent_call_id`), the final message, token totals from `modelUsage`, a structured verdict, its raw archive, and its transcript and the subagent's as `transcript` artifacts (`tools`); its `api_request` telemetry becomes authoritative `otel` rows keyed by request id that reconcile with `modelUsage` (`usage_reconciled = 1`), with `sessions.account_hmac`, `billing_mode` and the CLI version, and the attempt's environment fingerprint with the agent's report, without the test machine's paths or the account's e-mail address (`success`); `otel-mismatch` ends with `usage_reconciled = 0`, `otel-missing` with `totals_only` and unreconciled; a job of an agent with skills runs with `--plugin-dir` and the skill's `SKILL.md` in the plugin directory (`TestCluster::start_with_claude_prepared`); a stopped one sends the interrupt control request and leaves no process behind (agent and grandchild); one whose `system/init` lists an MCP server that is not the job's ends as `infra_error` |
| `qarig-testkit/tests/quota.rs` | a node whose account is used up gets no job, and the job waits for `quota` with the reset time; one at 100 % with credits runs jobs; the quota is read before the node connects and again after the job, without a turn; an agent with `user_plugins` runs only on a node that allows it, with the active servers in its `session_info` |
| `qarig-testkit/tests/tunnel.rs` | a node reaches the hub through the tunnel; when `ssh` is killed, another runs within 10 s and the node is back; the last one ends with the hub; errors are shown without `ssh`'s debug output and tried again; a forgotten node's tunnel ends; a connected node proves a tunnel that says nothing |
| `qarig/tests/background.rs` | the node and the hub with `--background`: status files, log files without the token or the login link, the request to stop, why a program could not start, the decision on an upgrade; on Windows the launcher starts a killed node again and ends with one that was asked to stop |
| `qarig-hub/tests/restore.rs` | (the hub and scripted nodes) a hub whose database was really copied away and put back runs no job again that ran since: one that finished, one assigned in the backup, a job id given out twice, a crash at the end of the wait; new jobs run |
| `qarig-testkit/tests/usage.rs` | a Codex job's rollout records, uploaded and read by the node after the job, are its authoritative usage and reconcile with the protocol totals (`usage_reconciled = 1`); once the telemetry endpoint closed, the telemetry requests that match them are `cross_check` with `matches` and the background request stays `auxiliary`; `rollout-mismatch` ends with `usage_reconciled = 0` and the differences in `usage_mismatch_json`; an attempt whose rollout never reached the hub (as M1a's) gets its rows when the node connects again |
| `qarig-testkit/tests/durability.rs` | during one job the hub, running as `test-hub`, stops cleanly once, is killed hard twice (`TerminateProcess`, `SIGKILL`) and loses the node's connection once, each time while it applies a backlog of events that piled up while it was down (fake-codex reports about 500 thinking steps a second; the hub applies the backlog in transactions of up to 128 events, back to back, so a kill almost always cuts one off): no event is lost or duplicated (sequence numbers and counts compared between `node.db` and `qarig.db`, every stored step applied), the agent starts once and no hub process is left; a job that ends while the hub is down (`HubHandle::crash` in the test process) is finished only after its final message and tokens arrived; a hard-killed node (`test-node`) takes the agent's process tree with it, and after it restarts the attempt is `lost` and never run again |
| `qarig-testkit/tests/worktrees.rs` | a job that names a repository runs in a new worktree at the remote's newest commit; a node (`test-node`) killed hard while it fetches, while it checks out, or before it accepts the job prepares the same attempt again after its restart, the job completes, git has ended and no other directory or record is left; with two nodes, a job that names one runs there, waits while it drains and ends when it is forgotten; the worktree of a job a restored hub ends as `lost` stays until it is old enough and holds nothing to lose |
| `qarig-testkit/tests/board.rs` | the hub serves the built board under its Content-Security-Policy with every referenced file loadable and no inline script; the login link sets the cookie, which reads the board snapshot, the event stream and other `GET` routes but never dispatches, waits or changes state without the hub's `Origin`. Without `web/dist` it checks the placeholder page only, so build the board first (§6) |
| `qarig/tests/e2e_local.rs` | `qarig dispatch --local --file` tests commits that are not pushed, staged, new and deleted files, with a program and a directory beside them, and changes nothing in the dispatching checkout; two jobs test the same commit; `continue --local --file` brings the fix; the old worktree goes with its refs; a link an agent left in `.qarig` is not followed (Unix); the same through MCP |
| `qarig/tests/e2e_mcp.rs` | `qarig mcp` against a real hub: `dispatch_job` with Codex turn metadata groups the job under the thread, and from a server started with `CLAUDE_CODE_SESSION_ID` under that Claude Code session (`claude-code:<id>`); `wait_jobs` returns it, `get_job_steps` cuts text to 4 KiB, dispatch inside a job is refused |
| `qarig/tests/e2e_cli.rs` | the quickstart through the binary: `init`, the `node.toml` edits, `up` as a child process, `dispatch`, `wait`, `status --json`, `stop`, and a graceful shutdown (Ctrl+Break on Windows, SIGINT elsewhere); run in Windows session 0 (over SSH), where the binary's node refuses the quickstart's `workspace-write` agent, it checks that refusal instead of running and stopping jobs |

`TestCluster` puts a TCP proxy between the node and the hub's node port, standing in for the SSH tunnel: tests
restart the hub on the same data directory (`restart_hub`) and drop the connection (`drop_node_connection`) while the
node keeps running. `TestCluster::start_hub_only` with `spawn_node` runs the node as `test-node` in a process of its
own, which a test can kill hard; it reads `node.toml` from the node's data directory if the test wrote one,
`TEST_NODE_CLEANUP_MS` shortens the hour between two looks for what can be removed, and
`spawn_node_with` adds environment variables. `TestCluster::start_with_hub_process` runs the hub as `test-hub` in a process of its
own, so that `stop_hub(false)` and `restart_hub(false)` kill it hard: unlike `HubHandle::crash` (what they do to a hub
in the test process), a kill can cut a database transaction off halfway. `qarig up` runs the hub and its node in
one process; the tests kill the hub and the node separately.

## 6. Checks

What CI runs on Windows, macOS and Linux:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --no-fail-fast
```

CI's binaries job builds `qarig` for Windows x64 (with `qarig-background.exe`, without the Visual C++ runtime as a
dependency) and macOS arm64 on every pull request and on `main`, board included, and keeps them as artifacts for 7 days
(`gh run download <run> -n qarig-macos-arm64`), so nothing is compiled on the nodes. They are not signed and not a
release. Artifacts lose the executable bit: `chmod +x qarig`.

`--no-fail-fast` runs every test binary even after one fails, so that one CI run shows every failure.

After changing types in `qarig-protocol`, regenerate the JSON Schemas and the board's TypeScript types and
commit them:

```sh
QARIG_UPDATE_GENERATED=1 cargo test -p qarig-protocol --test generated
```

The board (CI's web job):

```sh
cd web
pnpm install --frozen-lockfile
pnpm build          # type checks and builds web/dist
pnpm test           # unit tests of the browsing rules, the event stream parser and the links (vitest)
```

The board in a browser under the hub's Content-Security-Policy (CI's board CSP job, on Linux only):

```sh
cd web && pnpm build && cd ..                     # first: the hub embeds web/dist at build time
cargo build --bin qarig --bin fake-codex
cd web && pnpm csp-check
```

`web/scripts/csp-check.mjs` runs `qarig init` and `qarig up` in a temporary data directory, with `fake-codex`
as the node's Codex (no real agent runs), and dispatches four jobs through the CLI: one completes, one crashes, one
runs until the board stops it and one waits in the queue until the board cancels it. It logs in with the one-time link
and drives Google Chrome (through `playwright-core`; nothing is downloaded) through the board: signed out, the job
table and the nodes panel, tooltips, the top bar's counts, the job drawer with its step log for the completed, the
crashed and the running job (one opened from a `?job=` link), dark mode, cancel and stop with their confirmations,
Earlier, a `?task=` link and the narrow layout. It fails on any `securitypolicyviolation` event, listened for before
the board's own scripts run, and on console errors that mention the Content Security Policy. To show that it would
see one, it ends by injecting an inline style itself, which must be reported. `CHROME_PATH` runs another
Chromium-based browser instead, for example Microsoft Edge; `QARIG_BIN` names another `qarig` binary, with
`fake-codex` next to it.

## 7. Running locally

Use a separate data directory for development so your real one stays untouched; `/.qarig/` in the repository is
ignored by git:

```sh
QARIG_HOME=$PWD/.qarig cargo run -p qarig -- up       # PowerShell: $env:QARIG_HOME = "$PWD/.qarig"
```

`up` prints a one-time board login link; open it in a browser. The hub serves the board from `web/dist`, embedded at
build time, so run `pnpm build` in `web/` first; a Rust build without `web/dist` (CI's Rust job) still works and
serves a page saying that the board was not built.

To work on the board itself:

```sh
cd web
pnpm dev            # the board with fixture data (web/src/fixtures, served by web/src/api/mock.ts), no hub needed
pnpm dev:hub        # the live board against a running hub
```

With `pnpm dev:hub` the dev server proxies `/api` and `/board` to the hub (address in `QARIG_API`, default
`http://127.0.0.1:7600`) and rewrites `Host` and `Origin` to the hub's, which the hub's request checks require
(api.md §2). Open the login link with the dev server's origin instead of the hub's (same path and code). Whether the
board uses fixture data is decided at build time: `pnpm build` (what the hub embeds) never contains the fixtures.

The board's page loads `theme-init.js` (from `web/public/`) before its bundle, as a file rather than an inline
script, because the hub's `Content-Security-Policy` (`default-src 'self'`) blocks inline scripts; the hub serves
every file of `web/dist`. The policy also blocks `<style>` elements and `style` attributes in markup or set with
`setAttribute`, as some libraries do at run time (React's `style` property is allowed); `pnpm csp-check` (§6) finds
them.

Design-review screenshots of the board, with fixture data: `pnpm build:mock`, then see
`web/scripts/screenshots.mjs`.
