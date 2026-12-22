# 0010. TOML configuration with JSON Schema

- Status: Accepted
- Date: 2026-12-21

## Decision
Configuration files (`colonyctl.toml` on the hub, `node.toml` on nodes) use TOML, consistent with Cargo, Codex and
most Rust tooling. A JSON Schema is generated from the Rust types so editors can complete and validate them.
Secrets are referenced (`${node:NAME}`) and resolved on the node.
