# 0002. Rust for hub, node, CLI and MCP; React for the board

- Status: Accepted
- Date: 2026-12-21

## Context
The node program runs unattended on every machine (Windows, macOS, Linux), manages process trees and persists data.
The hub and the node share protocol and event types. The board is a web UI.

## Decision
Write the hub, node program, CLI and MCP server in Rust, built as one binary. Write the board in TypeScript with
React; generate its types from Rust with `ts-rs`.

## Consequences
- One self-contained binary per platform; no runtime to install on nodes.
- Direct access to OS facilities (Windows Job Objects through Microsoft's `windows` crate).
- Reuse of mature Rust code: OpenAI's official `codex-app-server-protocol` crate, vibe-kanban's `executors`,
  Paperclip's durable transport, and the official Rust SDKs for MCP (`rmcp`), ACP and OpenTelemetry.
- Slower compiles and a higher contribution bar than TypeScript; mitigated because agents can be added through ACP or
  the language-neutral external adapter protocol without writing Rust.

## Alternatives considered
- **TypeScript everywhere**: first chosen out of habit (MCP's TypeScript SDK came first, the board is TypeScript, Orca
  and happy are TypeScript). Rejected after comparing per-component needs and available reusable code.
- **Go**: also produces single binaries, but the reusable code listed above is in Rust.
