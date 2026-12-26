import type { JobUsage, JobView, Outcome, Verdict, WaitingFor } from '../api/types';
import { firstLine, formatClock, formatStarted } from './format';

/**
 * What the status column shows (architecture §12): the outcome of a finished job, or
 * where an unfinished one is. `asking` is a running job whose agent waits for an answer,
 * `quiet` one the hub flagged as quiet: it may be stuck. The verdict has its own column.
 */
export type DisplayStatus = 'asking' | 'queued' | 'running' | 'quiet' | 'done' | 'errored' | 'stopped' | 'lost';

/** Outcomes for people; `Errored` jobs show theirs in the status tooltip. */
export const OUTCOME_LABEL: Record<Outcome, string> = {
  completed: 'Completed',
  agent_error: 'Agent error',
  infra_error: 'Infrastructure error',
  quota_exhausted: 'Quota exhausted',
  timeout: 'Timed out',
  stopped: 'Stopped',
  lost: 'Lost',
};

export const isUnfinished = (job: JobView): boolean => job.state !== 'finished';

function outcomeStatus(outcome: Outcome | null): DisplayStatus {
  switch (outcome) {
    case 'completed':
      return 'done';
    case 'stopped':
      return 'stopped';
    case 'lost':
      return 'lost';
    default:
      // `agent_error`, `infra_error`, `quota_exhausted`, `timeout`, and outcomes of later
      // hub versions this board does not know.
      return 'errored';
  }
}

export function displayStatus(job: JobView): DisplayStatus {
  switch (job.state) {
    case 'queued':
      return 'queued';
    case 'running':
      if (job.question !== null) return 'asking';
      return job.quietSince === null ? 'running' : 'quiet';
    case 'assigned':
    case 'stopping':
      return 'running';
    case 'finished':
      return outcomeStatus(job.outcome);
    default:
      return 'running';
  }
}

/** The verdict to show: with results changed afterwards, if any were. */
export const shownVerdict = (job: JobView): Verdict | null => job.checks?.verdict ?? job.verdict;

/**
 * Whether a finished job counts as failed for the top bar and for sorting tasks: an
 * outcome other than `completed` and `stopped`, or the verdict `failed` (api.md §5).
 */
export function isFailure(job: JobView): boolean {
  if (job.state !== 'finished') return false;
  if (shownVerdict(job) === 'failed') return true;
  return job.outcome !== null && job.outcome !== 'completed' && job.outcome !== 'stopped';
}

/** Whether the board offers `stop` (the job is placed or running) or `cancel` (still queued). */
export function jobAction(job: JobView): 'stop' | 'cancel' | null {
  switch (job.state) {
    case 'queued':
      return 'cancel';
    case 'assigned':
    case 'running':
      return 'stop';
    default:
      return null;
  }
}

/**
 * How long a quiet job has been silent: the hub flags it after `quietAfterS` without
 * activity, and `quietSince` (hub clock) is when it did.
 */
export function quietForMs(job: JobView, now: number, quietAfterS: number): number {
  if (job.state !== 'running' || job.quietSince === null) return 0;
  return Math.max(0, now - Date.parse(job.quietSince)) + quietAfterS * 1_000;
}

/** Whether the elapsed column shows waiting time rather than run time. */
export const isWaiting = (job: JobView): boolean =>
  job.state === 'queued' || (job.state === 'assigned' && job.startedAt === null);

/**
 * Run time for started jobs, waiting time for queued ones, `null` when unknown.
 * `durationMs` is node time as of the latest update, received at `receivedAt` (board
 * clock); while the job runs the board adds the time since then. Queued jobs count from
 * `queuedAt`, which is hub time and comparable with the board clock.
 */
export function elapsedMs(job: JobView, now: number, receivedAt: number): number | null {
  if (isWaiting(job)) return Math.max(0, now - Date.parse(job.queuedAt));
  if (job.state === 'finished') return job.durationMs;
  if (job.durationMs !== null) return job.durationMs + Math.max(0, now - receivedAt);
  return job.startedAt === null ? null : Math.max(0, now - Date.parse(job.startedAt));
}

/** All tokens of a job (input, cache reads and writes, output), or `null` before any usage. */
export function totalTokens(job: JobView): number | null {
  const t = job.tokens;
  return t === null ? null : t.inputUncached + t.cacheRead + t.cacheWrite + t.output;
}

export interface Activity {
  text: string;
  tone: 'default' | 'muted' | 'danger';
}

export function waitingText(wait: WaitingFor | null): string {
  if (wait === null) return 'Waiting for a free node';
  const on = wait.node === null ? '' : ` on ${wait.node}`;
  switch (wait.reason) {
    case 'resource': {
      const holder = wait.heldBy === null ? '' : ` · held by #${wait.heldBy}`;
      return `Waiting for ${wait.resource ?? 'a resource'}${on}${holder}`;
    }
    case 'capacity':
      return `Waiting for a free slot${on}`;
    case 'quota': {
      const resets = wait.resetsAt === null ? '' : ` · resets ${formatStarted(wait.resetsAt, Date.now())}`;
      return `Waiting for agent quota${on}${resets}`;
    }
    case 'screen_locked':
      return `The screen of ${wait.node ?? 'the machine'} is locked · starts once somebody unlocks it`;
    case 'logged_out':
      return `The agent is not logged in on ${wait.node ?? 'the machine'} · starts once somebody logs in there`;
    case 'draining':
      return `Waiting for ${wait.node ?? 'a node'} to be resumed · it is draining`;
    case 'node_offline':
      return wait.node === null ? 'Waiting for a node to come online' : `Waiting for ${wait.node} to come online`;
    case 'rejected':
      // No trigger is promised: after repeated temporary rejections the hub waits up to
      // 10 minutes whatever the node reports, and `waitingFor` does not say until when
      // (api.md §3.2).
      return `Rejected${wait.node === null ? '' : ` by ${wait.node}`} · will be offered again later`;
    default:
      return 'Waiting';
  }
}

/** Who asked for a stop, for people: the board's own requests are the viewer's. */
export function stopRequester(requestedBy: string): string {
  return requestedBy === 'board' ? 'you' : requestedBy;
}

/** The single "now doing" line: what an unfinished job is doing, or what came out of a finished one. */
export function currentActivity(job: JobView): Activity {
  const u = job.untrusted;
  switch (job.state) {
    case 'queued':
      return { text: waitingText(job.waitingFor), tone: 'muted' };
    case 'assigned':
      return { text: job.node === null ? 'Starting' : `Starting on ${job.node}`, tone: 'muted' };
    case 'stopping': {
      const who = job.stop === null ? '' : ` · requested by ${stopRequester(job.stop.requestedBy)}`;
      return { text: `Stopping${who}`, tone: 'muted' };
    }
    case 'running':
      if (job.question !== null) return { text: firstLine(job.question.untrustedText), tone: 'default' };
      return u.nowDoing === null ? { text: 'Starting', tone: 'muted' } : { text: u.nowDoing, tone: 'default' };
    default:
      break;
  }
  const status = displayStatus(job);
  if (status === 'stopped') {
    const who = job.stop === null ? 'the hub' : stopRequester(job.stop.requestedBy);
    const when = job.finishedAt === null ? '' : ` at ${formatClock(job.finishedAt)}`;
    return { text: `Stopped by ${who}${when}`, tone: 'muted' };
  }
  if (status === 'lost') {
    // The hub gives a reason when it is not the node being offline.
    if (u.error !== null) return { text: firstLine(u.error), tone: 'muted' };
    const later = job.nodeOutcome === null ? '' : ` · node later reported ${OUTCOME_LABEL[job.nodeOutcome] ?? job.nodeOutcome}`;
    return { text: `Lost contact with ${job.node ?? 'the node'}${later}`, tone: 'muted' };
  }
  if (status === 'errored' && u.error !== null) return { text: firstLine(u.error), tone: 'danger' };
  if (u.verdictSummary !== null) return { text: firstLine(u.verdictSummary), tone: 'default' };
  if (u.finalMessage !== null && firstLine(u.finalMessage) !== '') {
    return { text: firstLine(u.finalMessage), tone: 'default' };
  }
  if (status === 'errored') {
    return { text: job.outcome === null ? 'Errored' : OUTCOME_LABEL[job.outcome] ?? 'Errored', tone: 'danger' };
  }
  return { text: 'No conclusion reported', tone: 'muted' };
}

/** What the job drawer says about a job's token counts. */
export interface UsageNote {
  text: string;
  /** The per-request records do not add up to the totals, or some were lost. */
  mismatch: boolean;
}

/**
 * Where the latest attempt's token counts come from and whether they were reconciled
 * (api.md §3.2, data-model.md §4): per-request records or cumulative totals only, and
 * whether the records add up to the totals. `null` when no usage arrived.
 */
export function usageNote(usage: JobUsage): UsageNote | null {
  let source: string;
  switch (usage.source) {
    case 'per_request':
      source = 'Per request';
      break;
    case 'totals_only':
      source = 'Totals only';
      break;
    default:
      // `none`, and sources of later hub versions this board does not know.
      return null;
  }
  if (usage.reconciled === true) return { text: `${source} · reconciled`, mismatch: false };
  if (usage.reconciled === false) return { text: `${source} · does not reconcile`, mismatch: true };
  return { text: `${source} · not reconciled`, mismatch: false };
}
