import { describe, expect, it } from 'vitest';
import type { JobView } from '../api/types';
import { currentActivity, displayStatus, elapsedMs, isFailure, jobAction, quietForMs, usageNote } from './jobs';
import { buildLog } from './steps';
import { finishedJob, makeJob } from './testing';

const NOW = Date.parse('2026-12-21T12:00:00.000Z');

describe('displayStatus', () => {
  it('shows where unfinished jobs are, with quiet jobs apart', () => {
    expect(displayStatus(makeJob({ id: 1, state: 'queued' }))).toBe('queued');
    expect(displayStatus(makeJob({ id: 1, state: 'assigned' }))).toBe('running');
    expect(displayStatus(makeJob({ id: 1, state: 'running' }))).toBe('running');
    expect(displayStatus(makeJob({ id: 1, state: 'stopping' }))).toBe('running');
    expect(displayStatus(makeJob({ id: 1, quietSince: '2026-12-21T11:50:00.000Z' }))).toBe('quiet');
  });

  it('shows the outcome of finished jobs, independent of the verdict', () => {
    const at = '2026-12-21T11:00:00.000Z';
    expect(displayStatus(finishedJob(1, at, { verdict: 'failed' }))).toBe('done');
    expect(displayStatus(finishedJob(1, at, { outcome: 'agent_error' }))).toBe('errored');
    expect(displayStatus(finishedJob(1, at, { outcome: 'infra_error' }))).toBe('errored');
    expect(displayStatus(finishedJob(1, at, { outcome: 'quota_exhausted' }))).toBe('errored');
    expect(displayStatus(finishedJob(1, at, { outcome: 'timeout' }))).toBe('errored');
    expect(displayStatus(finishedJob(1, at, { outcome: 'stopped' }))).toBe('stopped');
    expect(displayStatus(finishedJob(1, at, { outcome: 'lost', nodeOutcome: 'completed' }))).toBe('lost');
  });
});

describe('isFailure', () => {
  const at = '2026-12-21T11:00:00.000Z';
  it('counts failing outcomes and the failed verdict, not stopped or blocked jobs', () => {
    expect(isFailure(finishedJob(1, at, { verdict: 'failed' }))).toBe(true);
    expect(isFailure(finishedJob(1, at, { outcome: 'lost' }))).toBe(true);
    expect(isFailure(finishedJob(1, at, { outcome: 'stopped' }))).toBe(false);
    expect(isFailure(finishedJob(1, at, { verdict: 'blocked' }))).toBe(false);
    expect(isFailure(makeJob({ id: 1, verdict: 'failed' }))).toBe(false);
  });
});

describe('jobAction', () => {
  it('offers cancel for queued jobs and stop for placed or running ones', () => {
    expect(jobAction(makeJob({ id: 1, state: 'queued' }))).toBe('cancel');
    expect(jobAction(makeJob({ id: 1, state: 'assigned' }))).toBe('stop');
    expect(jobAction(makeJob({ id: 1, state: 'running' }))).toBe('stop');
    expect(jobAction(makeJob({ id: 1, state: 'stopping' }))).toBeNull();
    expect(jobAction(finishedJob(1, '2026-12-21T11:00:00.000Z'))).toBeNull();
  });
});

describe('times', () => {
  it('counts quiet time from the hub threshold on', () => {
    const job = makeJob({ id: 1, quietSince: new Date(NOW - 4 * 60_000).toISOString() });
    expect(quietForMs(job, NOW, 600)).toBe(14 * 60_000);
    expect(quietForMs(makeJob({ id: 2 }), NOW, 600)).toBe(0);
  });

  it('advances a running job from its reported duration and counts queued jobs from queuedAt', () => {
    const running = makeJob({ id: 1, durationMs: 60_000 });
    expect(elapsedMs(running, NOW, NOW - 5_000)).toBe(65_000);
    const queued = makeJob({ id: 2, state: 'queued', startedAt: null, queuedAt: new Date(NOW - 90_000).toISOString() });
    expect(elapsedMs(queued, NOW, NOW)).toBe(90_000);
    expect(elapsedMs(finishedJob(3, new Date(NOW).toISOString(), { durationMs: 42_000 }), NOW, 0)).toBe(42_000);
    expect(elapsedMs(finishedJob(4, new Date(NOW).toISOString(), { durationMs: null }), NOW, 0)).toBeNull();
  });
});

describe('currentActivity', () => {
  it('describes waiting, running and finished jobs', () => {
    expect(
      currentActivity(
        makeJob({
          id: 1,
          state: 'queued',
          waitingFor: { reason: 'resource', resource: 'phone', node: 'win-laptop', heldBy: 7, resetsAt: null },
        }),
      ).text,
    ).toBe('Waiting for phone on win-laptop · held by #7');
    // After repeated temporary rejections the hub waits up to 10 minutes whatever the node
    // reports, so the text promises no trigger (api.md §3.2).
    expect(
      currentActivity(makeJob({ id: 1, state: 'queued', waitingFor: { reason: 'rejected', resource: null, node: 'local', heldBy: null, resetsAt: null } }))
        .text,
    ).toBe('Rejected by local · will be offered again later');
    const waiting = (waitingFor: NonNullable<JobView['waitingFor']>) =>
      currentActivity(makeJob({ id: 1, state: 'queued', waitingFor })).text;
    const base = { resource: null, node: 'mac-mini', heldBy: null, resetsAt: null };
    expect(waiting({ ...base, reason: 'draining' })).toBe('Waiting for mac-mini to be resumed · it is draining');
    expect(waiting({ ...base, reason: 'screen_locked', resource: 'screen' })).toBe(
      'The screen of mac-mini is locked · starts once somebody unlocks it',
    );
    expect(waiting({ ...base, reason: 'logged_out' })).toBe(
      'The agent is not logged in on mac-mini · starts once somebody logs in there',
    );
    expect(waiting({ ...base, reason: 'quota' })).toBe('Waiting for agent quota on mac-mini');
    expect(waiting({ ...base, reason: 'quota', resetsAt: '2026-12-27T10:00:00Z' })).toMatch(
      /^Waiting for agent quota on mac-mini · resets .*\d\d:\d\d$/,
    );
    const nowDoing = { nowDoing: 'cargo test', verdictSummary: null, error: null, finalMessage: null, finalMessageTruncated: false };
    expect(currentActivity(makeJob({ id: 2, untrusted: nowDoing })).text).toBe('cargo test');
    const error = { ...nowDoing, nowDoing: null, error: 'boom\nmore' };
    expect(currentActivity(finishedJob(3, '2026-12-21T11:00:00.000Z', { outcome: 'agent_error', untrusted: error }))).toEqual({
      text: 'boom',
      tone: 'danger',
    });
    // The hub says why when the node was not simply offline.
    const restored = { ...nowDoing, nowDoing: null, error: 'the hub was restored from a backup' };
    expect(currentActivity(finishedJob(3, '2026-12-21T11:00:00.000Z', { outcome: 'lost', untrusted: restored })).text).toBe(
      'the hub was restored from a backup',
    );
    const stopped = finishedJob(4, '2026-12-21T11:00:00.000Z', {
      outcome: 'stopped',
      stop: { requestedAt: '2026-12-21T11:00:00.000Z', requestedBy: 'board', reason: null },
    });
    expect(currentActivity(stopped).text).toMatch(/^Stopped by you at /);
  });
});

describe('buildLog', () => {
  it('shows a tool call with its result at the call position', () => {
    const base = { job: 1, attempt: 1, nodeTime: '2026-12-21T11:00:00.000Z', truncated: false };
    const log = buildLog([
      {
        ...base,
        seq: 1,
        untrusted: { kind: 'tool_call', callId: 'c', toolKind: 'command', title: 'ls', input: null, status: 'in_progress', mcpServer: null },
      },
      { ...base, seq: 2, untrusted: { kind: 'thinking', text: 'hm' } },
      { ...base, seq: 3, untrusted: { kind: 'tool_result', callId: 'c', status: 'completed', output: 'a', exitCode: 0, durationMs: 5 } },
      { ...base, seq: 4, untrusted: { kind: 'tool_result', callId: 'orphan', status: 'failed', output: '', exitCode: 1, durationMs: null } },
    ]);
    expect(log.map((item) => item.kind)).toEqual(['tool', 'step', 'tool']);
    expect(log[0]?.kind === 'tool' && log[0].result?.seq).toBe(3);
    expect(log[2]?.kind === 'tool' && log[2].call).toBeNull();
  });
});

describe('usageNote', () => {
  it('says where the counts come from and whether they were reconciled', () => {
    expect(usageNote({ source: 'per_request', reconciled: true })).toEqual({ text: 'Per request · reconciled', mismatch: false });
    expect(usageNote({ source: 'per_request', reconciled: false })).toEqual({
      text: 'Per request · does not reconcile',
      mismatch: true,
    });
    expect(usageNote({ source: 'per_request', reconciled: null })).toEqual({ text: 'Per request · not reconciled', mismatch: false });
    expect(usageNote({ source: 'totals_only', reconciled: null })).toEqual({ text: 'Totals only · not reconciled', mismatch: false });
  });

  it('says nothing without usage or for sources it does not know', () => {
    expect(usageNote({ source: 'none', reconciled: null })).toBeNull();
    expect(usageNote({ source: 'later_source' as 'none', reconciled: null })).toBeNull();
  });
});
