# 0020. M1a integration contract: entry points, data directory layout, secrets file, testkit

- Status: Accepted, amended by [ADR 0021](0021-m1a-integration-findings.md) (the `colonyctl` crate's tests use the
  test kit as a dev-dependency) and [ADR 0025](0025-m2-multiple-machines.md) (the secrets file stays the only source; no
  OS credential store)
- Date: 2026-12-22

## Context

The M1a code (Codex runtime, node program, hub, CLI, board) is written in parallel on separate branches. They meet
in a few places that the interface layer ([ADR 0019](0019-m1a-interface-review.md)) did not fix: how the binary and the
tests start a hub and a node, where each keeps its files when `colonyctl up` runs both on one machine, where a node
gets `${node:NAME}` secrets before the OS credential store exists (M2), and where end-to-end tests live, since only
the binary depends on both the hub and the node.

## Decision

- **Entry points.** `colonyctl_hub::Hub::start(HubOptions) -> HubHandle` and
  `colonyctl_node::Node::start(NodeOptions) -> NodeHandle`, both async on the caller's Tokio runtime. The options
  carry the data directory, the parsed configuration and the addresses (hub) or the hub URL, token and runtimes
  (node); they override the corresponding configuration keys, which only the binary reads. The hub handle reports the
  bound addresses (tests use port 0), creates one-time board login links and provisions node tokens: it returns the
  token and keeps only its id and derived key. `colonyctl_runtimes::default_registry` builds a node's runtimes from
  its policy; `CodexRuntime::new(CodexOptions)` takes an executable override and `CODEX_HOME`.
- **Data directory.** The hub uses colonyctl's data directory itself (`COLONYCTL_HOME` or the platform default):
  `colonyctl.toml`, `colonyctl.db`, `hub.lock`, `api-token`, `secrets/`, `blobs/`. A node always uses its `node`
  subdirectory: `node.toml`, `node.db`, `node.lock`, `node-token`, `secrets.toml`, `jobs/`. On the hub's machine that
  is the built-in node of `colonyctl up`, named `local`, whose token `up` provisions and writes to
  `node/node-token` on every start; `colonyctl node run` on the same machine is the same node and is kept off by the
  lock.
- **Secrets in M1a.** The node resolves `${node:NAME}` from `secrets.toml` in its data directory: a flat TOML table of
  names and string values, written by the owner, never by colonyctl, protected like the rest of the user-only data
  directory, read again for every attempt. A missing name rejects the attempt (`invalid_request`). In M2 the OS
  credential store becomes the primary source and the file its fallback (architecture §10).
- **Test kit.** A crate `colonyctl-testkit` (`publish = false`) holds helpers that start a hub and its local node
  in-process, the `fake-codex` test double (a binary of that crate) and the end-to-end tests. It may depend on every
  crate; nothing depends on it.

## Consequences

- The binary is thin wiring; tests exercise the same entry points as `colonyctl up`.
- `[hub] data_dir`, `api_port`, `node_port` and `[node] data_dir`, `hub_url`, `token_file` are read by the binary
  only. `data_dir` inside a configuration file that lives in the data directory can only be honoured by a caller that
  found the file elsewhere; it is kept for compatibility and may be removed before the first release.
- A secret in a plain file is readable by every process of the user, including the node's agents; this is the same
  same-user trust ADR 0019 states for tokens.
- Contributors find the wiring, layout and test setup in `docs/development.md`.

## Alternatives considered

- Nodes in the root of the data directory, next to the hub's files: `secrets/` (the hub's keys) and `secrets.toml`
  (the node's values) would sit side by side, and a node's files would be mixed with the hub's on one machine but not
  on others.
- Secrets from environment variables of the node program: they would also reach every agent the node starts.
- End-to-end tests in the `colonyctl` binary crate: they would need the binary's private wiring and a fake runtime
  binary next to the product's own.
