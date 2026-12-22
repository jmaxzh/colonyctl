# 0005. Fork vibe-kanban's executors as the runtime layer

- Status: Superseded by [0012](0012-write-runtimes-directly.md)
- Date: 2026-12-21

## Context
vibe-kanban's `crates/executors` (Apache-2.0, Rust) already drives Claude Code (stream-json), Codex (app-server, via
OpenAI's official protocol crates pinned to a release tag) and ACP agents, normalises their logs, and uses
`command-group` for cross-platform process groups. Upstream is community-maintained and changes slowly
(33 commits in the 90 days before 2026-12-21).

## Decision
Copy `crates/executors` at a pinned commit (plus the few helpers it needs from vibe-kanban's internal crates) into
`crates/colonyctl-runtimes`, without vibe-kanban's history. Keep Codex, Claude Code and ACP; drop product-specific
parts (slash commands, code review, init prompts, board database code) and other executors for now. Wrap them in our
`Runtime` trait and add per-job skills, OpenTelemetry redirection, transcript collection, quota reading and Windows Job
Object fallback.

## Consequences
- Apache-2.0 obligations: keep the license, mark modified files ("Modified by colonyctl contributors"), list the
  source in `THIRD-PARTY-NOTICES`, record the upstream commit in `crates/colonyctl-runtimes/UPSTREAM.md`.
- We own future changes for new agent CLI versions; contract tests guard each runtime.
