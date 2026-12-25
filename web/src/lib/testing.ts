import type { JobView, TaskCounts, TaskView } from '../api/types';

/** A plain running job for tests; override what the test is about. */
export function makeJob(overrides: Partial<JobView> & { id: number }): JobView {
  return {
    task: 't1',
    title: `Job ${overrides.id}`,
    agent: 'tester',
    runtime: 'codex',
    model: null,
    node: 'local',
    targetNode: null,
    workingDirectory: null,
    commit: null,
    local: null,
    files: [],
    state: 'running',
    outcome: null,
    nodeOutcome: null,
    verdict: null,
    checks: null,
    question: null,
    continues: null,
    attempts: 1,
    queuedAt: '2026-12-21T10:00:00.000Z',
    startedAt: '2026-12-21T10:00:05.000Z',
    finishedAt: null,
    durationMs: null,
    lastActivityAt: null,
    quietSince: null,
    tokens: null,
    usage: { source: 'none', reconciled: null },
    waitingFor: null,
    lastRejection: null,
    stop: null,
    untrusted: { nowDoing: null, verdictSummary: null, error: null, finalMessage: null, finalMessageTruncated: false },
    ...overrides,
  };
}

/** A finished job: `completed` unless the test says otherwise. */
export function finishedJob(id: number, finishedAt: string, overrides: Partial<JobView> = {}): JobView {
  return makeJob({ id, state: 'finished', outcome: 'completed', finishedAt, ...overrides });
}

export function makeCounts(overrides: Partial<TaskCounts> = {}): TaskCounts {
  return { total: 0, queued: 0, active: 0, quiet: 0, finished: 0, byOutcome: {}, byVerdict: {}, ...overrides };
}

export function makeTask(id: string, lastActivityAt: string, counts: Partial<TaskCounts> = {}): TaskView {
  return {
    id,
    title: id,
    dispatcher: null,
    createdAt: '2026-12-01T00:00:00.000Z',
    lastActivityAt,
    counts: makeCounts(counts),
  };
}
