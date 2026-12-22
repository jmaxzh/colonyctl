# 0004. Native protocols for Codex and Claude Code, ACP for other agents

- Status: Accepted
- Date: 2026-12-21

## Context
The Agent Client Protocol (ACP, Apache-2.0, maintained by Zed and JetBrains) is a stable v1 standard supported natively
by Gemini CLI, OpenCode, Copilot CLI and others. Its stable version reports only context usage and cumulative cost,
has no per-job skill delivery, and the ACP adapters for Codex and Claude Code are third-party translation layers.

## Decision
Drive Codex through its official `codex app-server` protocol and Claude Code through its stream-json CLI interface.
Drive every other agent through a generic ACP runtime using the official Rust SDK. Model our step events on ACP's
`SessionUpdate` categories, extended with usage, rate limits and exit codes.

## Consequences
Full usage and rate-limit data for the two primary agents; broad coverage for the long tail at low cost; a clean path
to move Codex and Claude Code onto ACP once usage, quota and skills reach ACP's stable spec.
