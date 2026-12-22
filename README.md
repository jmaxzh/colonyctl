# colonyctl

**A headless scheduler for fleets of coding agents across your machines — your agent dispatches, devices never collide, you just watch.**

[简体中文](README.zh-CN.md)

> **Status: pre-alpha, design phase.** Nothing works yet. The architecture is settled and written down in
> [docs/architecture.md](docs/architecture.md) and the [decision records](docs/adr/). Follow the roadmap below.

---

## What it is

colonyctl lets one agent (for example a Claude Code or Codex session) hand work to many other agents running on
many machines — Windows, macOS and Linux — and see exactly what each of them did.

- **Agents as definitions.** Name an agent once: which CLI (Codex, Claude Code, or any [ACP](https://agentclientprotocol.com)
  agent), model, reasoning effort, instructions, MCP servers, skills and permissions. Dispatch work to it by name and
  add per-job extras.
- **Scheduling that respects real devices.** Jobs declare what they need (`phone`, `screen`, `platform = "macos"`);
  colonyctl picks a node, leases exclusive resources and queues when nothing is free — two jobs never fight over the
  same phone or screen, and machines their owners are using are left alone.
- **Nothing gets lost.** Every message between the hub and the nodes is persisted before it is sent and deleted only
  after the other side acknowledges it. Restart the hub mid-job; the job keeps going and every step arrives.
- **Complete data for analysis.** Per job: every step, the exact prompt and agent definition used, token usage and
  rate limits, the agents' own OpenTelemetry and their native session transcripts — tied together by one set of IDs
  and exportable to Parquet for session analysis, cost analysis and A/B experiments.
- **Driven by agents, watched by people.** Orchestrators use the CLI or the MCP server. Humans get a quiet,
  read-mostly board: what is running, for how long, what is stuck, what the verdict was — and a stop button.

## What it is not

- Not an IDE or chat UI. It does not replace the interfaces of Codex or Claude Code.
- Not a hosted service. Everything runs on your own machines and your data stays there. colonyctl collects no
  telemetry for itself.
- Not a login broker. colonyctl launches the agent CLIs you already installed and logged in to; it never handles
  your credentials.

## How it works

```text
 orchestrator (Claude / Codex session)              you
        │ CLI / MCP                                  │ browser: view and stop
        ▼                                            ▼
┌──────────────────────── hub (restart any time) ──────────────────────┐
│ scheduling · resource leases · agent definitions · storage · API · MCP · board │
└──────────────────────────────▲───────────────────────────────────────┘
                               │ nodes dial in (LAN or SSH reverse tunnel)
                               │ persisted, acknowledged, replayed on reconnect
┌──────────────────────────────┴───────────────────────────────────────┐
│ node program — one per machine, runs in the logged-in user's session  │
│ · launches Codex (app-server), Claude Code (stream-json), ACP agents  │
│ · applies the agent definition per job · receives OpenTelemetry       │
│ · collects native transcripts                                          │
└───────────────────────────────────────────────────────────────────────┘
```

One Rust binary contains the hub, the node program, the CLI and the MCP server. The board is a React app embedded in
it. See [docs/architecture.md](docs/architecture.md) for the full design.

## How it compares

| | colonyctl | Orca | vibe-kanban |
|---|---|---|---|
| Primary user | an orchestrator agent | a human in a desktop IDE | a human on a kanban board |
| Multiple machines | yes, Windows included | yes (Windows background service not yet available) | single machine |
| Exclusive device leases | yes | no | no |
| Data capture for analysis / A/B | four sources, Parquet export | usage view | logs |

colonyctl stands on the shoulders of these projects — see [Acknowledgements](#acknowledgements).

## Roadmap

| Milestone | Scope |
|---|---|
| M0 | Design frozen, repository skeleton, board design mock |
| M1 | Hub, node program, reliable delivery, Codex / Claude Code / ACP runtimes, agent definitions, data capture — on one machine |
| M2 | Multiple machines: autostart on Windows/macOS/Linux, resource leases, probes, queueing, quotas |
| M3 | MCP server, live board, A/B matrix dispatch, Parquet export |
| M4 | Docs site, release pipeline, v0.1.0 |

## Acknowledgements

- [vibe-kanban](https://github.com/BloopAI/vibe-kanban) — the agent runtime layer will be forked from its `executors`
  crate (Apache-2.0).
- [Paperclip](https://github.com/paperclipai/paperclip) — the reliable delivery layer will be adapted from its runner's
  durable transport (MIT).
- [Orca](https://github.com/stablyai/orca) — transcript and usage parsing informed by its implementation (MIT).
- [Agent Client Protocol](https://agentclientprotocol.com), [Model Context Protocol](https://modelcontextprotocol.io),
  [OpenTelemetry](https://opentelemetry.io), [Semi Design](https://semi.design).

colonyctl is an independent project and is not affiliated with OpenAI, Anthropic, Zed or JetBrains.

## License

[MIT](LICENSE). Third-party code keeps its original license; see `THIRD-PARTY-NOTICES` once vendored code lands.
