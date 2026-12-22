# colonyctl

**Let your coding agent run Codex, Claude Code and other agents on all your machines — real devices are leased, never
shared, and every step and token is recorded.**

[简体中文](README.zh-CN.md)

> **Status: pre-alpha, design phase.** Nothing runs yet. The architecture is written down in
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
| M1b | Claude Code (tested with fixtures and a test double, not the real CLI), telemetry and transcripts, usage reconciliation, per-job MCP and skills |
| M2 | Multiple machines: autostart on Windows/macOS/Linux, device leases, probes, quotas, upgrades |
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
