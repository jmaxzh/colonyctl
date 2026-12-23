# 0021. M1a integration findings: stale epochs, skills, raw output collection, stopping `up`

- Status: Accepted
- Date: 2026-12-22

## Context

The M1a pieces were written in parallel against the interface layer ([ADR 0019](0019-m1a-interface-review.md)) and
the integration contract ([ADR 0020](0020-m1a-integration-contract.md)). End-to-end tests against the real hub, node
and Codex runtime with `fake-codex` (development.md §5.2) and a review of the merge found places where the parts, or
the code and the documents, disagreed.

## Decision

- **`stale_epoch` follows the documented rule** (protocol §7.3). The hub had treated it like a temporary rejection: the
  job went back to the queue at once and any other node could take it. A node rejects with `stale_epoch` only when it
  knows a later attempt of the job, so the hub lost that attempt (a restore from a backup); assigning the job
  elsewhere at once could run work that is still running. The job now waits, offered to no node, until the hub has
  reconciled with the rejecting node (its next heartbeat or connection, protocol §7.2): a later attempt the node
  still runs is adopted; otherwise the job is assigned again.
- **Skills are refused explicitly in M1a.** The hub already packs skill bundles, but running skills (fetching bundles,
  `skills/extraRoots/set`) is M1b work. The node rejects such an attempt with `unsupported_option` and a detail that
  says so and names the skills; with no other node the job ends as `infra_error` with that text, and the hub warns at
  start about every agent that names skills (api.md §3.1).
- **The hub asks for raw output archives.** Nothing sent `collect`, so no raw archive ever reached the hub. The hub now
  sends `collect {raw_output}` when it applies the `job_finished` of an attempt whose process started, and, since
  commands are not queued, again on every new connection for the node's attempts of the last 7 days whose archive has
  not arrived. The node ignores a `collect` while one for the same attempt is in progress (protocol §8.2).
- **`colonyctl up` also stops cleanly on Ctrl+Break (Windows) and SIGTERM (Unix).** Ctrl+C cannot be sent to a single
  process group on Windows, so scripts and tests had no way to stop `up` cleanly.
- **The `colonyctl` crate's integration tests use the test kit** as a dev-dependency (for a real hub and node next to
  the binary under test); they find `fake-codex` next to the `colonyctl` binary. Production code still never depends on
  it.

## Consequences

- A job rejected with `stale_epoch` by a node that stays offline waits until that node comes back
  (`waitingFor.reason = rejected`); it can still be stopped or cancelled.
- Agents with skills can be configured but not run until M1b; the board and `colonyctl status` show why their jobs
  ended.
- `cargo test -p colonyctl` alone needs `fake-codex` built (`cargo test --workspace` builds it).

## Alternatives considered

- Documenting the old `stale_epoch` behaviour: simpler, but it gives up the protection the rule exists for.
- Refusing agents with skills at dispatch: the hub cannot know which nodes support skills before node capabilities
  are reported (M1b), and nodes of a later version will run them.
- Uploading the raw archive unasked when an attempt ends: it would bypass the hub's budgets and its choice of what to
  collect, and the protocol already has `collect` for this.
