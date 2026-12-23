# 0018. Cover the Claude Code runtime without running the `claude` CLI

- Status: Accepted, amended by [0023](0023-m1b-claude-code-telemetry-and-usage.md) (how permissions, telemetry and
  usage work for Claude Code, from its documentation)
- Date: 2026-12-22
- Amends: [0012](0012-write-runtimes-directly.md)

## Context
colonyctl drives the user's own `claude` CLI in headless stream-json mode ([0007](0007-launch-users-claude-cli.md)).
ADR 0012 planned contract tests recorded from each real CLI. Spike S5 had confirmed part of the Claude Code flags
against the real CLI when the maintainers decided that the project's own spikes and tests do not run the `claude` CLI.
Claude Code stays a supported runtime.

## Decision
- No spike, CI job, contract test or release smoke test starts the real `claude` CLI.
- The runtime follows the Claude Code CLI reference and the stream-json message and control-request types documented
  for Anthropic's Agent SDK, and records which type version it follows.
- What S5 confirmed against the real CLI is used as tested: `--session-id`, `--mcp-config` with `--strict-mcp-config`,
  `--plugin-dir` (skills named `<plugin>:<skill>`), the prompt on stdin, and success decided by `is_error`.
- Coverage without the real CLI:
  - hand-written stream-json fixtures based on those types (init, assistant and tool messages, results with and without
    `structured_output`, `subtype: success` with `is_error: true`, error endings), replayed with snapshot tests;
  - `fake-claude`, a scripted test double built in the workspace that accepts the CLI's arguments, checks what the
    runtime passes, reads stream-json on stdin, answers the interrupt control request and can also hang or ignore it;
    CI runs it on Windows, macOS and Linux;
  - argument construction unit-tested against the CLI reference.
- Behaviour that only the real CLI could confirm fails safe: an interrupt that does not end the turn within a grace
  period ends the process tree (Job Object or process group, see spike S3); a missing `structured_output` leaves the
  verdict empty instead of failing the job; unknown messages are archived and kept.

## Consequences
- Developing and testing colonyctl needs no Anthropic account.
- The project does not verify against the real CLI that a plugin skill gets used, the exact `--json-schema` output, or
  the interrupt. The README says how Claude Code support is tested. Bug reports can attach a redacted raw archive,
  which `colonyctl reprocess` replays.
- The Codex and ACP runtimes keep contract tests recorded from their real CLIs.

## Alternatives considered
- Recording fixtures from the real CLI once and committing them: ruled out by the same decision.
- Dropping the Claude Code runtime: rejected; supporting Claude Code is a product requirement.
