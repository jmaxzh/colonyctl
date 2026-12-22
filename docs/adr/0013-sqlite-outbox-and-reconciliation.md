# 0013. SQLite outbox for node events; state reconciliation for hub commands

- Status: Accepted, amended by [0019](0019-m1a-interface-review.md)
- Date: 2026-12-22
- Supersedes: [0006](0006-vendor-paperclip-delivery.md)

## Context
Paperclip's durable transport rewrites its entire state (including the outbox) as pretty-printed JSON and fsyncs on
every save, uses blocking threads, is exercised on Unix only, and its control-plane half is TypeScript. On a
long-running node with a backlog and a slow Windows disk, save time grows with the backlog. Replaying stored hub commands
after a long disconnect would also start jobs that have timed out or been reassigned.

## Decision
- Node → hub: a SQLite (WAL) outbox, committed in batches; events carry `(stream_id, generation, seq)`; the hub inserts
  with a uniqueness constraint and acknowledges cumulatively after commit; lifecycle events have priority; backlog limits
  drop telemetry before anything else.
- Hub → node: no command replay. Nodes report their running attempts in the handshake and heartbeats; the hub re-sends
  what differs from the desired state. Commands carry attempt numbers and lease epochs; nodes reject stale ones.
- Paperclip's semantics (cumulative acks, replay by original sequence) and its recovery test scenarios serve as the
  specification.

## Consequences
A few hundred lines instead of adapting ~15k. Throughput on slow disks is validated by spike S2 before implementation.
