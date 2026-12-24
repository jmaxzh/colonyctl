# 0019. Interface review before M1a: restores, idempotent starts, bounded events, same-user trust

- Status: Accepted, amended by [0022](0022-m1a-review-decisions.md) (repeated temporary rejections by one node
  back off; from M1b on, adopting an attempt the hub does not know needs a sign that the hub lost state) and
  [0025](0025-m2-multiple-machines.md) (after a restore, jobs up to a cutoff are not run again)
- Date: 2026-12-22
- Amends: [0013](0013-sqlite-outbox-and-reconciliation.md), [0014](0014-security-boundary.md),
  [0015](0015-execution-semantics.md)

## Context

A review of the M1a interface layer (node protocol, API, configuration, schemas, runtime interface) found that some
rules could not be implemented as written:

- A hub restored from a backup could not tell: its instance id lives in the restored database, job ids and per-job
  lease epochs started again, and the node identified attempts by `(job, attempt)`. Old events could land on new jobs,
  and "an attempt the hub does not know → stop it" would kill a job the backup still had queued.
- The hub re-sent `start_job` whenever a heartbeat did not list the attempt; a node still preparing (fetching bundles)
  answered the repeat with a rejection, which sent the job back to the queue while it was starting: double execution.
- Lifecycle events are sent before older events, so gaps are normal; the rule "a gap after `lastAckedSeq` is data loss"
  either deleted unsent events or waited forever.
- One event the hub could not parse or store, or one larger than a frame, stopped the cumulative ack for good.
- Several states had no rule: a stop before the node accepted, a late `job_finished` after `lost`, a process tree that
  cannot be killed, two node programs on one data directory.
- The security boundary was stated more strongly than it holds: on the hub's machine every agent runs as the user who
  can read the API token, and directory workspaces could point anywhere.

## Decision

**Identity and restores (amends 0013, 0015).**

- Lease epochs come from one hub-wide counter, so an epoch identifies an attempt on a node; job directories are
  `jobs/<job>-<attempt>-<epoch>`, launch records are keyed by epoch. Every event about an attempt carries job,
  attempt and lease epoch.
- `authenticate` reports `ackedSeq`, `highestLeaseEpoch` and `highestJobId`. A value above the hub's records means the
  hub lost state: it records the deleted range as a gap, raises its counters, replaces its instance id and
  reconciles. Gaps above `ackedSeq` are in flight and only waited for.
- An attempt a node reports that the hub does not know is adopted when its job exists, is unfinished and has no other
  live attempt; otherwise it is stopped.
- The hub rejects a node whose `highestSeq` is below what the hub received on that stream (`stale_stream`); moved
  events carry their original position.

**Starting and stopping (amends 0015).**

- A node reports an attempt as `preparing` from `start_job` on. `job_rejected` is only possible before `job_accepted`,
  which is committed together with `launching`. `start_job` is re-sent only on a new connection; a repeated
  `start_job` changes nothing (an ended attempt's `job_finished` is sent again). `attempt_already_started` is removed.
- Rejection handling depends on the reason: temporary reasons requeue and wait for a change on that node; lasting ones
  keep the node away from the job, and the job ends as `infra_error` when no node is left; `stale_epoch` reconciles.
  This is how "`rejected` returns a job to the queue" (ADR 0015) applies without endless loops on one machine.
- A stop while the attempt is assigned ends it as `stopped` when the node never accepted it; a node that is still
  preparing cancels and reports `stopped` with `exit.end = not_started`.
- Once the hub decided `lost` (node offline beyond the threshold) and woke waiters, the job's outcome stays; a later
  `job_finished` is recorded on the attempt (`node_outcome`). "Execution facts win" applies until the end is decided.
- A node that cannot end a process tree by its deadline still sends `job_finished` with `treeGone: false` and keeps
  the attempt's resources busy.
- Only one hub and one node program use a data directory at a time (an OS file lock); the hub keeps one connection
  per node. Agent processes carry an attempt marker in their environment, so a node that crashed before recording a
  pid still finds them (Unix), and a reused process group id is never killed on suspicion.

**Events never stop the stream (amends 0013).** Events are capped (256 KiB serialised; lifecycle free text 8 KiB per
field), batches are filled by size, an event the hub cannot read or apply is stored unapplied with its error and
acknowledged, and `start_job` larger than a frame fails at dispatch. Stable-core enums tolerate values of later
versions. Definition snapshots are hashed over canonical JSON of the received value and read with unknown fields
ignored, so minor versions can add fields.

**Security boundary (amends 0014).**

- The handshake changes no state before both proofs are verified; an unauthenticated `rejected` only delays the next
  attempt. Port 7601 refuses requests with an `Origin` header and limits unauthenticated connections.
- Directory workspaces must lie under the node's `workspace_roots` (default: none) and away from the data directory and
  agent configuration. File-change approvals resolve links and junctions and deny requests that name no files.
- Same-user trust is stated as it is: jobs on the hub's machine can read the API token, and jobs on any node can read
  the node token. `COLONYCTL_JOB_ID` prevents accidental recursion only. Recommended: no `full-access` agents on the
  hub's machine, or a separate system user for the hub. Peer-process checks on the API are not built (listed as a
  risk).
- Credentials are not stored in the public database: node keys and the account HMAC key are user-only files. Account
  ids are turned into HMACs on the node, with the key from `welcome`; OpenTelemetry attributes are filtered on the
  node.
- Secrets for MCP servers are kept apart from the agent's own environment in the launch plan and hidden from the
  agent's tools where the runtime allows it (Codex); Claude Code's Bash tool can still read them (documented). Allowing
  an MCP launcher such as `npx` allows arbitrary code; M1b adds argument prefixes and allow-lists for MCP URLs and
  secret names, empty by default.
- Blob uploads name their attempt, so the hub can check ownership and count bytes per job and node; partial uploads
  are kept per node. Tokens are 32 random bytes compared in constant time. A global limit of unfinished jobs bounds a
  dispatcher that invents task names.

**Interfaces.** The CLI gains `cancel`; every command has `--json` output and fixed exit codes; stop and cancel
requests record who asked. Wait continues with the `pending` ids. Job views carry the final message, `quietSince`
(decided by the hub) and the latest rejection; the board snapshot has top-bar counts and a defined scope.

## Consequences

- Restore, restart and partition scenarios now have one rule each, which the conformance suite tests (including "the
  hub restarts after lifecycle events overtook output" and "the hub is restored from an older backup").
- More fields on the wire and in the schema, all defined before the first release.
- The boundary documentation is weaker but true; a stronger one (separate user, peer-process checks) is possible
  later without changing the protocol.

## Alternatives considered

- A random assignment id per attempt instead of hub-wide epochs: equivalent for identity, but a second identifier on
  every message; global epochs already satisfy "every assignment gets a higher epoch".
- Namespacing node-side records by hub instance: needs the hub to rotate its instance exactly on restore and never on
  restart; fragile.
- Checking the peer process of API connections: platform-specific, and a `full-access` agent can start processes
  outside its tree anyway.
- Moving the board's credential out of the cookie: only useful together with peer-process checks.
