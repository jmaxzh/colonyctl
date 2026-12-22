# 0012. Write the runtimes directly; use vibe-kanban and Orca as references

- Status: Accepted, amended by [0018](0018-claude-code-without-real-cli.md) (Claude Code is tested without the real CLI)
- Date: 2026-12-22
- Supersedes: [0005](0005-fork-vibe-kanban-executors.md)

## Context
A review of vibe-kanban's `crates/executors` (source read on 2026-12-22) found that it is built for that product's UI:
it emits JSON-patch updates rather than an append-only event stream, keeps only `total_tokens` and
`model_context_window` for usage, and 37 of its 60 source files depend on vibe-kanban's own utility crates. Its Codex
protocol is pinned to `rust-v0.132.0`, which does not have `skills/extraRoots/set`. Everything we actually need on top
(per-job MCP and skills, telemetry redirection, transcript collection, quotas, approvals) had to be written anyway.

## Decision
Write the Codex, Claude Code and ACP runtimes directly. Each runtime archives the agent's raw output byte for byte and
parses it leniently into steps. Codex types are written from the JSON Schema published in openai/codex, covering only
the fields we use; unknown fields are kept and unknown CLI versions produce a warning, not a refusal. Individual files
from vibe-kanban (command parsing, Windows `.cmd` handling, Claude control-request types) and Orca's transcript and usage
parsing logic may be adapted with attribution in `THIRD-PARTY-NOTICES`.

## Consequences
- No dependency on the third-party crates.io packages named `codex-app-server-protocol` / `codex-protocol`, and no git
  dependency on the whole Codex workspace, so colonyctl can be published to crates.io.
- Codex CLI upgrades no longer break every job; raw archives allow re-processing.
- We own more code, guarded by contract tests recorded from real CLIs.
