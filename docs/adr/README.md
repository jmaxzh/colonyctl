# Architecture Decision Records

We record significant decisions as short ADRs: context, decision, consequences and the alternatives we rejected.
A decision is changed by adding a new ADR that supersedes the old one, never by rewriting history.

| ADR | Title | Status |
|---|---|---|
| [0001](0001-record-architecture-decisions.md) | Record architecture decisions | Accepted |
| [0002](0002-rust-backend-react-board.md) | Rust for hub, node, CLI and MCP; React for the board | Accepted |
| [0003](0003-own-node-program.md) | Our own node program; no cc-connect adapter or gateway in v0.1 | Accepted |
| [0004](0004-native-protocols-plus-acp.md) | Native protocols for Codex and Claude Code, ACP for other agents | Accepted |
| [0005](0005-fork-vibe-kanban-executors.md) | Fork vibe-kanban's executors as the runtime layer | Accepted |
| [0006](0006-vendor-paperclip-delivery.md) | Adapt Paperclip's durable transport for hub ⇄ node delivery | Accepted |
| [0007](0007-launch-users-claude-cli.md) | Launch the user's own `claude` CLI instead of the Agent SDK | Accepted |
| [0008](0008-data-capture-and-storage.md) | Data capture: four sources, raw archive, SQLite, Parquet via arrow | Accepted |
| [0009](0009-semi-design-board.md) | Semi Design for the board | Accepted |
| [0010](0010-toml-configuration.md) | TOML configuration with JSON Schema | Accepted |
| [0011](0011-mit-license-and-releases.md) | MIT license; publish only real releases | Accepted |
