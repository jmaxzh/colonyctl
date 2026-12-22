import type { Job, JobStatus, Step } from '../types';
import { firstLine, formatClock } from './format';

/** A running job with no new step for this long is flagged as quiet (likely stuck). */
export const QUIET_AFTER_MS = 10 * 60_000;

/** What the board shows for a job: its status, or `quiet` for a running job that went silent. */
export type DisplayState = JobStatus | 'quiet';

const FINISHED: ReadonlySet<JobStatus> = new Set(['passed', 'failed', 'blocked', 'stopped']);

export const isFinished = (status: JobStatus): boolean => FINISHED.has(status);

export const isActive = (job: Job): boolean => job.status === 'running';

export function quietForMs(job: Job, now: number): number {
  return job.status === 'running' ? Math.max(0, now - Date.parse(job.lastEventAt)) : 0;
}

export function isQuiet(job: Job, now: number): boolean {
  return quietForMs(job, now) > QUIET_AFTER_MS;
}

export function displayState(job: Job, now: number): DisplayState {
  return isQuiet(job, now) ? 'quiet' : job.status;
}

/** Run time for started jobs, wait time for queued ones. */
export function elapsedMs(job: Job, now: number): number {
  if (job.status === 'queued' || job.startedAt === null) return now - Date.parse(job.createdAt);
  const end = job.finishedAt === null ? now : Date.parse(job.finishedAt);
  return end - Date.parse(job.startedAt);
}

export function totalTokens(job: Job): number | null {
  return job.usage === null ? null : job.usage.inputTokens + job.usage.outputTokens;
}

export interface Activity {
  /** `command` renders monospaced with a `$` prompt. */
  kind: 'command' | 'text';
  text: string;
  tone: 'default' | 'muted' | 'danger';
}

function describeStep(step: Step): Activity | null {
  switch (step.kind) {
    case 'command':
      return { kind: 'command', text: step.command, tone: 'default' };
    case 'thinking':
      return { kind: 'text', text: step.text, tone: 'muted' };
    case 'message':
      return { kind: 'text', text: firstLine(step.markdown), tone: 'default' };
    case 'fileChange': {
      const verb = step.change === 'added' ? 'Adding' : step.change === 'deleted' ? 'Deleting' : 'Editing';
      return { kind: 'text', text: `${verb} ${step.path}`, tone: 'default' };
    }
    case 'error':
      return { kind: 'text', text: step.text, tone: 'danger' };
    case 'lifecycle':
      return { kind: 'text', text: step.text, tone: 'muted' };
    case 'usage':
      return null;
  }
}

/** One line answering "what is it doing right now" (or, once finished, "what came out of it"). */
export function currentActivity(job: Job): Activity {
  switch (job.status) {
    case 'queued': {
      const wait = job.waitingFor;
      if (wait === null) return { kind: 'text', text: 'Waiting for a free node', tone: 'muted' };
      const holder = wait.heldBy === null ? '' : ` · held by #${wait.heldBy}`;
      return { kind: 'text', text: `Waiting for ${wait.resource} on ${wait.node}${holder}`, tone: 'muted' };
    }
    case 'running': {
      for (let i = job.steps.length - 1; i >= 0; i -= 1) {
        const step = job.steps[i];
        const activity = step ? describeStep(step) : null;
        if (activity) return activity;
      }
      return { kind: 'text', text: 'Starting', tone: 'muted' };
    }
    case 'stopped': {
      const who = job.stoppedBy ?? 'the scheduler';
      const when = job.finishedAt === null ? '' : ` at ${formatClock(job.finishedAt)}`;
      return { kind: 'text', text: `Stopped by ${who}${when}`, tone: 'muted' };
    }
    case 'passed':
    case 'failed':
    case 'blocked':
      return job.conclusion === null
        ? { kind: 'text', text: 'No conclusion reported', tone: 'muted' }
        : { kind: 'text', text: firstLine(job.conclusion), tone: 'default' };
  }
}

/** The latest agent message, shown while the job has no conclusion yet. */
export function latestMessage(job: Job): Extract<Step, { kind: 'message' }> | null {
  for (let i = job.steps.length - 1; i >= 0; i -= 1) {
    const step = job.steps[i];
    if (step?.kind === 'message') return step;
  }
  return null;
}

export type StateCounts = Record<DisplayState, number>;

const emptyCounts = (): StateCounts => ({
  queued: 0,
  running: 0,
  quiet: 0,
  passed: 0,
  failed: 0,
  blocked: 0,
  stopped: 0,
});

export interface TaskSummary {
  total: number;
  finished: number;
  counts: StateCounts;
  /** Job states in fixture order, for the segmented progress bar. */
  states: { id: number; title: string; state: DisplayState }[];
}

export function summarizeTask(jobs: Job[], now: number): TaskSummary {
  const counts = emptyCounts();
  const states = jobs.map((job) => {
    const state = displayState(job, now);
    counts[state] += 1;
    return { id: job.id, title: job.title, state };
  });
  return {
    total: jobs.length,
    finished: jobs.filter((job) => isFinished(job.status)).length,
    counts,
    states,
  };
}

export interface BoardCounts {
  running: number;
  quiet: number;
  queued: number;
  failedToday: number;
}

export function boardCounts(jobs: Job[], now: number): BoardCounts {
  const today = new Date(now).toDateString();
  let running = 0;
  let quiet = 0;
  let queued = 0;
  let failedToday = 0;
  for (const job of jobs) {
    const state = displayState(job, now);
    if (state === 'running') running += 1;
    else if (state === 'quiet') quiet += 1;
    else if (state === 'queued') queued += 1;
    else if (
      state === 'failed' &&
      job.finishedAt !== null &&
      new Date(job.finishedAt).toDateString() === today
    ) {
      failedToday += 1;
    }
  }
  return { running, quiet, queued, failedToday };
}
