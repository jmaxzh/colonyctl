import { describe, expect, it } from 'vitest';
import type { CheckView, JobReport, TaskReport } from '../api/types';
import { countsText, roundRows, stateOf, versionText } from './checks';

const check = (id: string, title: string, more: Partial<CheckView> = {}): CheckView => ({
  id, title, added: false, status: 'passed', baseline: null, reportedAt: null, reports: 1, changedFiles: null,
  review: null, evidence: [], detailsMissing: false, untrustedObservation: null, ...more,
});
const report = (job: number, checks: CheckView[], more: Partial<JobReport> = {}): JobReport => ({
  job, task: 't', title: '', node: null, commit: null, local: null, state: 'finished', outcome: 'completed', checks,
  counts: { total: 0, reported: 0, passed: 0, failed: 0, failedBefore: 0, blocked: 0, notTested: 0, verdict: null, revision: 0 },
  ...more,
});

describe('checks', () => {
  it('puts a changed result before the agent’s', () => {
    const failed = check('A1', 'x', { status: 'failed', baseline: 'passed' });
    expect(stateOf(failed)).toBe('failed');
    expect(stateOf({ ...failed, baseline: 'failed' })).toBe('failed_before');
    const review = { status: 'passed' as const, reason: 'r', by: 'cli', at: '' };
    expect(stateOf({ ...failed, review })).toBe('passed');
    expect(stateOf({ ...failed, baseline: 'failed', review: { ...review, status: 'failed' } })).toBe('failed');
    expect(stateOf(check('A1', 'x', { status: null }))).toBe('none');
  });

  it('keeps checks with the same id and another title apart', () => {
    const task: TaskReport = {
      task: 't', title: null, latestCommit: null,
      jobs: [report(1, [check('1', 'It opens')]), report(2, [check('1', 'It closes'), check('1', 'It opens')])],
    };
    expect(roundRows(task).map((row) => [row.title, row.cells.map((cell) => cell !== null)])).toEqual([
      ['It opens', [true, true]],
      ['It closes', [false, true]],
    ]);
  });

  it('names code that was not committed by what it was made from', () => {
    const local = { base: 'aaaaaaaaaa', branch: null, unpushedCommits: 1, changedFiles: ['a'], changedCount: 1 };
    expect(versionText('bbbbbbbbbb', local)).toBe('aaaaaaa + 1 changed file');
    expect(versionText('bbbbbbbbbb', { ...local, changedFiles: [], changedCount: 0 })).toBe('bbbbbbb');
    expect(versionText('bbbbbbbbbb', null)).toBe('bbbbbbb');
    expect(versionText(null, null)).toBeNull();
  });

  it('says what is left only while the job runs', () => {
    const counts = { total: 3, reported: 1, passed: 1, failed: 0, failedBefore: 0, blocked: 0, notTested: 0, verdict: null, revision: 1 };
    expect(countsText(report(1, [], { counts, state: 'running' }))).toBe('1 of 3 tested · 1 passed · 2 to go');
    expect(countsText(report(1, [], { counts: { ...counts, notTested: 2 } }))).toBe('1 passed · 2 not tested');
  });
});
