# 0024. M1b hub hardening: adoption preconditions, pausing every node, a proof for API clients

- Status: Accepted, amended by [0025](0025-m2-multiple-machines.md) (after a restore the hub waits for every node and
  runs no job up to a cutoff again; `up --after-restore` closes the window described below)
- Date: 2026-12-23
- Amends: [0022](0022-m1a-review-decisions.md)

## Context

ADR 0022 deferred three items to M1b, to be done before more than one machine is supported: preconditions for adopting
an attempt the hub does not know, pausing new work on every node when a node shows that the hub lost state, and API
clients checking the hub before they send the token. Implementing them needs three details ADR 0022 left open: what
happens when the node that showed the loss never reconciles, whether the pause survives a hub restart, and the exact
form of the check.

## Decision

**Adoption** follows ADR 0022 as written: besides ADR 0019's rule, the hub adopts an attempt a node reports only with a
sign of lost state (lost state or a changed node instance at that connection's `authenticate`; the node still being
among the nodes the hub waits to reconcile with, below, since it showed lost state at an earlier connection; or a
`stale_epoch` rejection of the job by that node not reconciled since), when the job's lasting requirements match the
node (the scheduler's check, without what changes from moment to moment such as free capacity or a busy device), and
when the attempt's lease epoch is not above the `highestLeaseEpoch` of that connection's `authenticate`, or of the one
that showed the loss. Otherwise it sends `stop_job` with reason `lease_revoked`. A sign kept only for one connection
would let a node that reconnects before its backlog arrived have its running attempts revoked, and their jobs, queued
in the restored records, assigned elsewhere once the pause ends.

**Pausing every node.**

- When a node's `authenticate` shows that the hub lost state, the node joins a set of nodes pending reconciliation,
  stored in the database (`hub_meta`), so a restarted hub keeps pausing. While the set is not empty the scheduler
  assigns no new work to any node; nodes show `pausedReason: reconciling` and the board says which nodes the hub waits
  for.
- A node leaves the set when the hub has reconciled with it (after its backlog was applied), or when it stayed offline
  beyond `[hub] lost_after_s` and its live attempts were ended as `lost`. The set keeps the attempts the node reported
  in that `authenticate` and its `highestLeaseEpoch`; before ending the node's attempts the hub records those it does
  not know, under the adoption rules above but whatever the node's labels are now and whether or not it is enabled
  (neither says that it stopped running them), so that their jobs, still queued in the restored records, end as `lost`
  as well. Jobs ended as `lost` are not assigned again (ADR 0015), so lifting the pause then cannot run them twice;
  without this, one node that never returns would stop all work, the reason ADR 0022 gave for rejecting a wait for
  every node.
- The window ADR 0022 describes stays: after a restore, a node that did not run the lost attempts can connect before
  the node that did, before anything has shown the loss.

**Proof for API clients.**

- `GET /api/v1/health?challenge=<64 hex>` answers `{"status": "ok", "proof": "<64 hex>"}` with
  `proof = HMAC-SHA256(key = the 32 bytes the API token's 64 hex characters encode,
  msg = "colonyctl api hub proof v1" || 0x00 || the 32 challenge bytes)`. Without `challenge` it answers as before.
  The health route still needs no credential.
- The CLI, the MCP server and `doctor` send a fresh random challenge before every request that carries the token and
  compare the proof in constant time. A wrong or missing proof means the token is not sent and the command fails with
  the local error `hub_unverified` (exit code 8), which says how to replace a token that may have leaked.

## Consequences

- A hub restored from a backup can no longer be steered by a heartbeat into adopting a queued job on a node that does
  not meet its requirements, and assigns nothing until the node that showed the loss has reconciled or is lost.
- Every authenticated client request costs one more loopback request.
- A client of this version refuses a hub of M1a, which cannot answer the challenge; both come from the same binary.

## Alternatives considered

- Keeping the pause in memory only: a hub restarted during reconciliation would assign work at once, the case the
  pause exists for.
- Checking the proof once per CLI process or MCP server: a hub that restarts while a long `wait` or an MCP server runs
  would leave a window in which another user's process could take the port.
- A separate route for the proof: the health route already needs no credential and is what clients call first.
