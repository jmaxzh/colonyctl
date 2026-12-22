# 0017. Adapter points: the node protocol for "how to reach", ACP for "what to run"

- Status: Accepted
- Date: 2026-12-22

## Context
The project requires that both *how agents are reached* and *which agents run* are pluggable. After dropping the
cc-connect adapter (ADR 0003), "how to reach" had no real extension point, and a planned custom "external adapter
protocol" duplicated ACP.

## Decision
- "How to reach": the node protocol is public, specified with JSON Schemas, and backed by a conformance test suite.
  Alternative transports (for example a bridge to cc-connect or Orca) are separate programs that speak it.
- "What to run": built-in runtimes for Codex and Claude Code; every other agent is added by speaking ACP. There is no
  separate adapter protocol.

## Consequences
Both extension points are standard, documented and testable without writing Rust.
