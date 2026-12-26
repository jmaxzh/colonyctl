import { describe, expect, it } from 'vitest';
import type { BoardSnapshot, NodeView, RuntimeView } from '../api/types';
import { demoData } from '../fixtures/demo';
import {
  applyEvent,
  applySnapshot,
  arrangeBoard,
  boardOrder,
  compareTasks,
  emptyBoard,
  isEarlier,
  isIdle,
  matchesCount,
  needsAttention,
  nextMatch,
  nodeBadges,
  pauseNotice,
  runtimeSummary,
  storageNotice,
  visibleJobs,
} from './board';
import { finishedJob, makeJob, makeTask } from './testing';

const NOW = Date.parse('2026-12-21T12:00:00.000Z');
const hoursAgo = (h: number) => new Date(NOW - h * 3_600_000).toISOString();

describe('visibleJobs', () => {
  it('lists every unfinished job plus the latest three finished ones, in dispatch order', () => {
    const jobs = [
      finishedJob(1, hoursAgo(5)),
      finishedJob(2, hoursAgo(4)),
      makeJob({ id: 3, state: 'queued' }),
      finishedJob(4, hoursAgo(1)),
      finishedJob(5, hoursAgo(3)),
      makeJob({ id: 6, state: 'running' }),
      makeJob({ id: 7, state: 'stopping' }),
      finishedJob(8, hoursAgo(2)),
    ];
    const { jobs: shown, hidden } = visibleJobs(jobs);
    expect(shown.map((job) => job.id)).toEqual([3, 4, 5, 6, 7, 8]);
    expect(hidden).toBe(2);
  });

  it('picks the latest finished jobs by finish time, not by id', () => {
    const jobs = [finishedJob(10, hoursAgo(1)), finishedJob(11, hoursAgo(9)), finishedJob(12, hoursAgo(8)), finishedJob(13, hoursAgo(2))];
    expect(visibleJobs(jobs).jobs.map((job) => job.id)).toEqual([10, 12, 13]);
  });

  it('keeps all jobs when nothing is over the limit', () => {
    const jobs = [makeJob({ id: 2 }), finishedJob(1, hoursAgo(1))];
    expect(visibleJobs(jobs)).toEqual({ jobs: [jobs[1], jobs[0]], hidden: 0 });
  });
});

describe('task age', () => {
  it('collapses a task idle for 6 hours, but not one with unfinished jobs', () => {
    expect(isIdle(makeTask('a', hoursAgo(5.9)), NOW)).toBe(false);
    expect(isIdle(makeTask('a', hoursAgo(6)), NOW)).toBe(true);
    expect(isIdle(makeTask('a', hoursAgo(30), { active: 1 }), NOW)).toBe(false);
    expect(isIdle(makeTask('a', hoursAgo(30), { queued: 1 }), NOW)).toBe(false);
  });

  it('moves a task older than 3 days to Earlier, unless it still has unfinished jobs', () => {
    expect(isEarlier(makeTask('a', hoursAgo(71)), NOW)).toBe(false);
    expect(isEarlier(makeTask('a', hoursAgo(72)), NOW)).toBe(true);
    expect(isEarlier(makeTask('a', hoursAgo(200), { queued: 1 }), NOW)).toBe(false);
  });

  it('falls back to the creation time when a task has no activity yet', () => {
    const task = { ...makeTask('a', hoursAgo(0)), lastActivityAt: null, createdAt: hoursAgo(80) };
    expect(isEarlier(task, NOW)).toBe(true);
  });
});

describe('task order', () => {
  it('flags tasks with quiet jobs, failed verdicts or failing outcomes, but not blocked or stopped ones', () => {
    expect(needsAttention(makeTask('a', hoursAgo(1), { quiet: 1 }))).toBe(true);
    expect(needsAttention(makeTask('a', hoursAgo(1), { byVerdict: { failed: 1 } }))).toBe(true);
    expect(needsAttention(makeTask('a', hoursAgo(1), { byOutcome: { lost: 1 } }))).toBe(true);
    expect(needsAttention(makeTask('a', hoursAgo(1), { byOutcome: { timeout: 2 } }))).toBe(true);
    expect(needsAttention(makeTask('a', hoursAgo(1), { byOutcome: { completed: 3, stopped: 1 } }))).toBe(false);
    expect(needsAttention(makeTask('a', hoursAgo(1), { byVerdict: { blocked: 1, passed: 2 } }))).toBe(false);
  });

  it('sorts tasks needing attention first, then by latest activity', () => {
    const tasks = [
      makeTask('recent', hoursAgo(0.1)),
      makeTask('quiet', hoursAgo(2), { quiet: 1, active: 1 }),
      makeTask('older', hoursAgo(1)),
      makeTask('failed', hoursAgo(0.5), { byVerdict: { failed: 1 } }),
    ];
    expect([...tasks].sort(compareTasks).map((task) => task.id)).toEqual(['failed', 'quiet', 'recent', 'older']);
  });
});

describe('arrangeBoard', () => {
  it('splits current and Earlier tasks, applies the job rule and marks idle tasks collapsed', () => {
    const tasks = [
      makeTask('live', hoursAgo(0.2), { active: 1, total: 1 }),
      makeTask('idle', hoursAgo(7), { finished: 1, total: 1 }),
      makeTask('old', hoursAgo(100), { finished: 5, total: 5 }),
    ];
    const jobs = [
      makeJob({ id: 1, task: 'live' }),
      finishedJob(2, hoursAgo(7), { task: 'idle' }),
      ...[3, 4, 5, 6, 7].map((id) => finishedJob(id, hoursAgo(100 + id), { task: 'old' })),
    ];
    const layout = arrangeBoard(tasks, jobs, NOW);
    expect(layout.current.map((g) => [g.task.id, g.collapsed])).toEqual([
      ['live', false],
      ['idle', true],
    ]);
    expect(layout.earlier).toHaveLength(1);
    expect(layout.earlier[0]?.collapsed).toBe(true);
    expect(layout.earlier[0]?.jobs.map((job) => job.id)).toEqual([3, 4, 5]);
    expect(layout.earlier[0]?.hiddenFinished).toBe(2);
    expect(boardOrder(layout).map((job) => job.id)).toEqual([1, 2, 3, 4, 5]);
  });
});

describe('top-bar counts', () => {
  const quiet = makeJob({ id: 1, quietSince: hoursAgo(0.1) });
  const running = makeJob({ id: 2 });
  const queued = makeJob({ id: 3, state: 'queued', startedAt: null });
  const failedVerdict = finishedJob(4, hoursAgo(2), { verdict: 'failed' });
  const errored = finishedJob(5, hoursAgo(3), { outcome: 'agent_error' });
  const oldFailure = finishedJob(6, hoursAgo(25), { outcome: 'infra_error' });
  const stopped = finishedJob(7, hoursAgo(1), { outcome: 'stopped' });
  const passed = finishedJob(8, hoursAgo(1), { verdict: 'passed' });
  const order = [quiet, running, queued, failedVerdict, errored, oldFailure, stopped, passed];

  it('matches each count to its jobs', () => {
    const ids = (kind: Parameters<typeof matchesCount>[0]) =>
      order.filter((job) => matchesCount(kind, job, NOW)).map((job) => job.id);
    expect(ids('running')).toEqual([2]);
    expect(ids('quiet')).toEqual([1]);
    expect(ids('queued')).toEqual([3]);
    expect(ids('failedToday')).toEqual([4, 5]);
  });

  it('steps through the matching rows on repeated clicks and wraps around', () => {
    const first = nextMatch(order, 'failedToday', NOW, null);
    expect(first?.id).toBe(4);
    const second = nextMatch(order, 'failedToday', NOW, first?.id ?? null);
    expect(second?.id).toBe(5);
    expect(nextMatch(order, 'failedToday', NOW, second?.id ?? null)?.id).toBe(4);
  });

  it('finds nothing when no listed job matches', () => {
    expect(nextMatch([running, passed], 'quiet', NOW, null)).toBeNull();
    expect(nextMatch([], 'queued', NOW, null)).toBeNull();
  });
});

describe('board state', () => {
  const snapshot = (jobs = [makeJob({ id: 1 })]): BoardSnapshot => ({
    generatedAt: hoursAgo(0),
    quietAfterS: 300,
    counts: { running: 1, quiet: 0, queued: 0, failedToday: 0 },
    tasks: [makeTask('t1', hoursAgo(0), { active: 1, total: 1 })],
    jobs,
    nodes: [],
    hubPaused: null,
    storageWarnings: [],
  });

  it('replaces jobs, tasks and counts from events', () => {
    let data = applySnapshot(emptyBoard(), snapshot(), 1);
    data = applyEvent(data, { type: 'job', job: makeJob({ id: 1, state: 'stopping' }) }, 2);
    data = applyEvent(data, { type: 'job', job: makeJob({ id: 2, state: 'queued' }) }, 3);
    data = applyEvent(data, { type: 'counts', counts: { running: 1, quiet: 0, queued: 1, failedToday: 0 } }, 3);
    expect(data.jobs.get(1)?.state).toBe('stopping');
    expect(data.jobs.get(2)?.state).toBe('queued');
    expect(data.receivedAt.get(1)).toBe(2);
    expect(data.counts.queued).toBe(1);
    expect(data.quietAfterS).toBe(300);
  });

  it('keeps tasks loaded on demand across a new snapshot and drops the rest', () => {
    let data = applySnapshot(emptyBoard(), snapshot(), 1);
    data = applyEvent(data, { type: 'task', task: makeTask('old', hoursAgo(100)) }, 2);
    data = applyEvent(data, { type: 'job', job: finishedJob(9, hoursAgo(100), { task: 'old' }) }, 2);
    data = applyEvent(data, { type: 'job', job: finishedJob(10, hoursAgo(100), { task: 'gone' }) }, 2);
    data = applyEvent(data, { type: 'snapshot', snapshot: snapshot([]) }, 5, {
      tasks: new Set(['old']),
      jobs: new Set(),
    });
    expect([...data.tasks.keys()].sort()).toEqual(['old', 't1']);
    expect([...data.jobs.keys()]).toEqual([9]);
    expect(data.receivedAt.get(9)).toBe(2);
  });

  it('takes the hub pause from every snapshot', () => {
    const paused = { nodes: ['node-a'], since: hoursAgo(1) };
    let data = applySnapshot(emptyBoard(), { ...snapshot(), hubPaused: paused }, 1);
    expect(data.hubPaused).toEqual(paused);
    data = applyEvent(data, { type: 'snapshot', snapshot: snapshot() }, 2);
    expect(data.hubPaused).toBeNull();
  });

  it('takes the storage warnings from every snapshot', () => {
    const warning = { kind: 'node_limit' as const, node: 'node-a', bytes: 5, limit: 5 };
    let data = applySnapshot(emptyBoard(), { ...snapshot(), storageWarnings: [warning] }, 1);
    expect(data.storageWarnings).toEqual([warning]);
    data = applyEvent(data, { type: 'snapshot', snapshot: snapshot() }, 2);
    expect(data.storageWarnings).toEqual([]);
  });

  it('ignores step events', () => {
    const data = applySnapshot(emptyBoard(), snapshot(), 1);
    const step = {
      type: 'step' as const,
      step: { job: 1, attempt: 1, seq: 1, nodeTime: hoursAgo(0), truncated: false, untrusted: { kind: 'thinking' as const, text: 'x' } },
    };
    expect(applyEvent(data, step, 2)).toBe(data);
  });
});

describe('nodeBadges', () => {
  const [node] = demoData().nodes as [NodeView, ...NodeView[]];
  const badges = (over: Partial<NodeView>) => nodeBadges({ ...node, ...over }, NOW).map((badge) => badge.text);

  it('is empty for a node that takes jobs', () => {
    expect(badges({})).toEqual([]);
    expect(badges({ quota: [{ runtime: 'codex', state: 'ok', resetsAt: null }] })).toEqual([]);
  });

  it('says why a node takes no jobs, or only the last ones', () => {
    expect(badges({ online: false, draining: true })).toEqual(['offline', 'draining']);
    expect(badges({ acceptsNewWork: false, pausedReason: 'reconciling' })).toEqual(['reconciling']);
    expect(badges({ acceptsNewWork: false, pausedReason: 'incompatible_version' })).toEqual(['paused']);
    const quota = (state: 'exhausted' | 'credits_only') => [{ runtime: 'codex' as const, state, resetsAt: '2026-12-21T18:00:00Z' }];
    expect(badges({ quota: quota('credits_only') })).toEqual(['on credits']);
    const [used] = nodeBadges({ ...node, quota: quota('exhausted') }, NOW);
    expect(used).toMatchObject({ text: 'quota used up', color: 'orange' });
    expect(used?.detail).toMatch(/^Codex · resets .*\d\d:\d\d$/);
  });

  it('tells a missing tunnel from a missing node program', () => {
    const tunnel = (state: 'up' | 'down') => ({ state, lastError: null, since: hoursAgo(1) });
    expect(badges({ tunnel: tunnel('up') })).toEqual([]);
    expect(badges({ online: false, tunnel: tunnel('up') })).toEqual(['offline', 'tunnel up']);
    expect(badges({ online: false, tunnel: tunnel('down') })).toEqual(['offline', 'tunnel down']);
  });
});

describe('pauseNotice', () => {
  it('says nothing while the hub assigns work', () => {
    expect(pauseNotice(null)).toBeNull();
    expect(pauseNotice({ nodes: [], since: hoursAgo(0) })).toBeNull();
  });

  it('names the nodes the hub waits for, and counts the rest beyond three', () => {
    expect(pauseNotice({ nodes: ['node-a'], since: hoursAgo(0) })).toBe('New work paused: reconciling with node-a');
    expect(pauseNotice({ nodes: ['a', 'b', 'c', 'd', 'e'], since: hoursAgo(0) })).toBe(
      'New work paused: reconciling with a, b, c and 2 more',
    );
  });
});

describe('storageNotice', () => {
  it('says nothing while the hub takes files', () => {
    expect(storageNotice([])).toBeNull();
  });

  it('names the disk and the nodes', () => {
    const gib = 1024 ** 3;
    const node = (name: string) => ({ kind: 'node_limit' as const, node: name, bytes: 64 * gib, limit: 64 * gib });
    expect(storageNotice([{ kind: 'disk_low', node: null, bytes: gib / 2, limit: gib }, node('a'), node('b')])).toBe(
      'Files not saved: 0.5 GiB free on the hub; limit reached for a, b',
    );
    expect(storageNotice([node('a')])).toBe('Files not saved: limit reached for a');
  });
});

describe('runtimeSummary', () => {
  const claude: RuntimeView = { runtime: 'claude-code', installed: true, version: '2.1.357', loggedIn: true, billingMode: null, models: [], automaticModel: null };

  it('names the runtime, its version and how it is billed', () => {
    expect(runtimeSummary(claude)).toBe('Claude 2.1.357');
    expect(runtimeSummary({ ...claude, billingMode: 'subscription' })).toBe('Claude 2.1.357 · subscription');
    expect(runtimeSummary({ ...claude, billingMode: 'api' })).toBe('Claude 2.1.357 · API billing');
    expect(runtimeSummary({ ...claude, runtime: 'codex', version: null })).toBe('Codex');
  });

  it('says when it is not logged in instead', () => {
    expect(runtimeSummary({ ...claude, loggedIn: false, billingMode: 'api' })).toBe('Claude 2.1.357 · not logged in');
  });
});
