# 0015. Execution semantics: at most once per attempt; the node owns execution facts

- Status: Accepted, amended by [0019](0019-m1a-interface-review.md)
- Date: 2026-12-22

## Decision
- A job runs as numbered attempts. Before spawning, the node commits `launching(job, attempt, lease_epoch)`; an attempt
  found in that state after a crash is reported `lost` once its process tree is confirmed gone. Nothing is retried
  automatically.
- Agent process trees die with the node: Windows Job Objects with kill-on-close; process groups elsewhere.
- The hub owns intent and history; the node owns execution facts and resource occupancy. On disagreement, execution facts
  win. The node re-probes resources on `start_job` and may reject it.
- Outcome (decided by the hub) and verdict (reported by the agent in a structured way) are separate fields.
- States: `queued`, `assigned`, `running`, `stopping`, and the end states `completed`, `agent_error`, `infra_error`,
  `quota_exhausted`, `timeout`, `stopped`, `lost`; `rejected` returns a job to the queue.
- Windows scheduled tasks are registered with `ExecutionTimeLimit=PT0S` (the default stops them after 72 hours).

## Consequences
Side-effecting agent work is never silently duplicated; orchestrators see `lost` and decide.
