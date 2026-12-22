# 0003. Our own node program; no cc-connect adapter or gateway in v0.1

- Status: Accepted
- Date: 2026-12-21

## Context
Per-job MCP servers and skills, and access to agents' native transcripts and telemetry, require a process on each
machine that launches the agent and can read its files. Chat bridges such as cc-connect launch agents from their own
project configuration and forward display text only. Its repository also has no license file (issue #1938 open since
2026-09-30). We evaluated forking Orca's orcad, happy's daemon, Paperclip's runner, agent-orchestrator and cc-connect
(2026-12-21): each is too large, too fast-moving, lacks Windows login-session autostart or durable outbound delivery,
or cannot be licensed.

## Decision
Write a lightweight node program that runs in the logged-in user's session, dials the hub and launches agents itself.
Reuse proven code where it fits (ADR 0005, ADR 0006). Do not ship a cc-connect adapter in v0.1. Because nodes persist
and replay, no separate always-on gateway process is needed.

## Consequences
- One transport to build and test well; the hub can restart at any time without losing events.
- Users must install the node program on each machine (one command).
- A node-implementation interface is kept so Orca or cc-connect compatibility layers can be added later.

## Alternatives considered
- Fork a whole project (see Context). Rejected.
- Keep a cc-connect adapter as a second transport. Rejected for v0.1: strictly fewer capabilities, no end-of-turn
  signal, and it is the only reason a gateway would be needed.
