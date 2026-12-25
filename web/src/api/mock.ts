import { ApiRequestError, type BoardApi, type StreamHandlers, type StreamOptions } from './client';
import type {
  BoardCounts,
  BoardEvent,
  BoardSnapshot,
  JobActionResponse,
  JobId,
  JobView,
  ListJobsQuery,
  ListTasksQuery,
  StepsQuery,
  TaskId,
  TaskView,
} from './types';
import { DEMO_NOW, DEMO_QUIET_AFTER_S, demoData, latestChange, taskCounts } from '../fixtures/demo';
import { demoFileUrl, demoReport, demoTaskReport } from '../fixtures/report';
import { EARLIER_AFTER_MS, FAILED_TODAY_MS, hasUnfinishedJobs, taskActivityAt, visibleJobs } from '../lib/board';
import { isFailure } from '../lib/jobs';

/** How often the mock pretends the hub sent an update, so "updated Ns ago" stays fresh. */
const TICK_MS = 5_000;
/** How long a stopped job stays in `stopping`. */
const STOP_DELAY_MS = 1_200;

const data = demoData();
const loadedAt = Date.now();
const listeners = new Set<StreamHandlers>();

const now = (): number => Date.parse(DEMO_NOW) + (Date.now() - loadedAt);
const iso = (ms: number): string => new Date(ms).toISOString();

function notFound(entity: string, id: string): ApiRequestError {
  return new ApiRequestError(404, { code: 'not_found', entity, id, message: `${entity} ${id} not found` }, 'Not Found');
}

function counts(): BoardCounts {
  const t = now();
  let running = 0;
  let quiet = 0;
  let queued = 0;
  let failedToday = 0;
  for (const job of data.jobs) {
    if (job.state === 'running' || job.state === 'stopping' || job.state === 'assigned') running += 1;
    if (job.state === 'running' && job.quietSince !== null) quiet += 1;
    if (job.state === 'queued') queued += 1;
    if (isFailure(job) && job.finishedAt !== null && t - Date.parse(job.finishedAt) < FAILED_TODAY_MS) {
      failedToday += 1;
    }
  }
  return { running, quiet, queued, failedToday };
}

/** The snapshot scope of api.md §5. */
function snapshot(): BoardSnapshot {
  const t = now();
  const tasks = data.tasks.filter((task) => hasUnfinishedJobs(task) || t - taskActivityAt(task) < EARLIER_AFTER_MS);
  const jobs = tasks.flatMap((task) => visibleJobs(data.jobs.filter((job) => job.task === task.id)).jobs);
  return {
    generatedAt: iso(t),
    quietAfterS: DEMO_QUIET_AFTER_S,
    counts: counts(),
    tasks: structuredClone(tasks),
    jobs: structuredClone(jobs),
    nodes: structuredClone(data.nodes),
    hubPaused: null,
    storageWarnings: [],
  };
}

function emit(event: BoardEvent): void {
  for (const listener of listeners) listener.onEvent(structuredClone(event));
}

function findJob(id: JobId): JobView {
  const job = data.jobs.find((candidate) => candidate.id === id);
  if (job === undefined) throw notFound('job', String(id));
  return job;
}

/** Replaces a job and sends the events the hub would: the job, its task and the counts. */
function update(next: JobView): void {
  data.jobs = data.jobs.map((job) => (job.id === next.id ? next : job));
  const own = data.jobs.filter((job) => job.task === next.task);
  data.tasks = data.tasks.map(
    (task): TaskView =>
      task.id === next.task ? { ...task, lastActivityAt: latestChange(own), counts: taskCounts(own) } : task,
  );
  emit({ type: 'job', job: next });
  const task = data.tasks.find((candidate) => candidate.id === next.task);
  if (task !== undefined) emit({ type: 'task', task });
  emit({ type: 'counts', counts: counts() });
}

/** Ends a job as `stopped`, releasing what it held on its node. */
function finishStopped(id: JobId): void {
  const job = findJob(id);
  if (job.state === 'finished') return;
  const finishedAt = now();
  const started = job.startedAt === null ? null : Date.parse(job.startedAt);
  update({
    ...job,
    state: 'finished',
    outcome: 'stopped',
    finishedAt: iso(finishedAt),
    durationMs: started === null ? null : finishedAt - started,
    quietSince: null,
    waitingFor: null,
    untrusted: { ...job.untrusted, nowDoing: null },
  });
  data.nodes = data.nodes.map((node) => {
    if (node.name !== job.node) return node;
    const next = {
      ...node,
      running: Math.max(0, node.running - (job.startedAt === null ? 0 : 1)),
      resources: node.resources.map((r) => (r.heldBy === id ? { ...r, state: 'free' as const, heldBy: null } : r)),
    };
    emit({ type: 'node', node: next });
    return next;
  });
}

function stopRequest(job: JobView): JobView {
  return { ...job, stop: { requestedAt: iso(now()), requestedBy: 'board', reason: null } };
}

let ticker = 0;

function subscribe(_options: StreamOptions, handlers: StreamHandlers): () => void {
  // The mock streams no new steps: the drawer's history is all there is.
  listeners.add(handlers);
  handlers.onStatus('connecting');
  const open = window.setTimeout(() => {
    handlers.onStatus('live');
    handlers.onEvent({ type: 'snapshot', snapshot: snapshot() });
  }, 50);
  if (ticker === 0) ticker = window.setInterval(() => emit({ type: 'counts', counts: counts() }), TICK_MS);
  return () => {
    window.clearTimeout(open);
    listeners.delete(handlers);
    if (listeners.size === 0) {
      window.clearInterval(ticker);
      ticker = 0;
    }
  };
}

/** Pages ordered newest first, with a cursor that is the last item's sort key. */
function page<T>(items: T[], limit: number | null | undefined, key: (item: T) => string, before: string | null) {
  const start = before === null ? 0 : items.findIndex((item) => key(item) === before) + 1;
  const size = Math.min(limit ?? 50, 500);
  const slice = items.slice(start, start + size);
  const last = slice[slice.length - 1];
  const more = start + size < items.length && last !== undefined;
  return { slice, next: more ? key(last) : null };
}

/** Fixture data behind the same interface as the hub's API, for `pnpm dev` and screenshots. */
export const mockApi: BoardApi = {
  mode: 'mock',
  now,
  getBoard: async () => snapshot(),
  subscribe,
  getJob: async (id: JobId) => structuredClone(findJob(id)),
  getSteps: async (id: JobId, query: Partial<StepsQuery>) => {
    findJob(id);
    const all = data.steps.get(id) ?? [];
    const after = query.afterSeq ?? 0;
    const limit = Math.min(query.limit ?? 1_000, 1_000);
    const steps = all.filter((step) => step.seq > after).slice(0, limit);
    const last = steps[steps.length - 1];
    const more = last !== undefined && all.some((step) => step.seq > last.seq);
    return { steps: structuredClone(steps), nextAfterSeq: more ? last.seq : null };
  },
  getTask: async (id: TaskId) => {
    const task = data.tasks.find((candidate) => candidate.id === id);
    if (task === undefined) throw notFound('task', id);
    return structuredClone(task);
  },
  listTasks: async (query: Partial<ListTasksQuery>) => {
    const tasks = data.tasks
      .filter((task) => query.session == null || task.dispatcher?.sessionId === query.session)
      .sort((a, b) => taskActivityAt(b) - taskActivityAt(a));
    const { slice, next } = page(tasks, query.limit, (task) => task.id, query.before ?? null);
    return { tasks: structuredClone(slice), nextBefore: next };
  },
  listJobs: async (query: Partial<ListJobsQuery>) => {
    const jobs = data.jobs
      .filter((job) => (query.task == null || job.task === query.task) && (query.state == null || job.state === query.state))
      .sort((a, b) => b.id - a.id);
    const before = query.before ?? null;
    const { slice, next } = page(jobs, query.limit, (job) => String(job.id), before === null ? null : String(before));
    return { jobs: structuredClone(slice), nextBefore: next === null ? null : Number(next) };
  },
  getJobReport: async (id: JobId) => demoReport(findJob(id)),
  getTaskReport: async (id: TaskId) => demoTaskReport(id, data.tasks, data.jobs),
  fileUrl: demoFileUrl,
  stopJob: async (id: JobId): Promise<JobActionResponse> => {
    const job = findJob(id);
    if (job.state === 'finished' || job.state === 'stopping') return { job: structuredClone(job), changed: false };
    if (job.state === 'queued') {
      update(stopRequest(job));
      finishStopped(id);
    } else {
      update({ ...stopRequest(job), state: 'stopping' });
      window.setTimeout(() => finishStopped(id), STOP_DELAY_MS);
    }
    return { job: structuredClone(findJob(id)), changed: true };
  },
  cancelJob: async (id: JobId): Promise<JobActionResponse> => {
    const job = findJob(id);
    if (job.state === 'finished') return { job: structuredClone(job), changed: false };
    if (job.state !== 'queued') {
      throw new ApiRequestError(
        409,
        { code: 'conflict', job: id, message: `job ${id} is no longer queued` },
        'Conflict',
      );
    }
    update(stopRequest(job));
    finishStopped(id);
    return { job: structuredClone(findJob(id)), changed: true };
  },
};
