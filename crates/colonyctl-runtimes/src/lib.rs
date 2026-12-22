//! Runtimes that drive coding agents: Codex through `codex app-server`, Claude Code
//! through the user's own `claude` CLI in stream-json mode (M1b), and ACP agents (M3).
//! Every runtime archives the agent's raw output byte for byte and parses it leniently
//! into steps.
//!
//! Status: M1a in progress. See docs/architecture.md §8 and ADRs 0012 and 0018.
