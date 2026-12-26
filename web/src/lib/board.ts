import type {
  BoardCounts,
  BoardEvent,
  BoardSnapshot,
  HubPause,
  JobId,
  JobView,
  NodeName,
  NodeView,
  RuntimeView,
  StorageWarning,
  TaskCounts,
  TaskId,
  TaskView,
} from '../api/types';
import { formatStarted } from './format';
import { displayStatus, isFailure, isUnfinished } from './jobs';

// ---------------------------------------------------------------------------
// Nodes
// ---------------------------------------------------------------------------

export interface NodeBadge {
  text: string;
  color: 'grey' | 'orange';
  /** More about it, for a tooltip. */
  detail: string | null;
}

/** Why a node takes no new jobs, or only the last ones, and what is wrong with its tunnel. */
export function nodeBadges(node: NodeView, now: number): NodeBadge[] {
  const badges: NodeBadge[] = [];
  const add = (text: string, color: NodeBadge['color'] = 'grey', detail: string | null = null) =>
    badges.push({ text, color, detail });
  if (!node.online) add('offline');
  if (node.tunnel !== null) {
    const { state, lastError } = node.tunnel;
    if (state === 'down') add('tunnel down', 'orange', lastError);
    else if (state === 'connecting') add('tunnel connecting', 'grey', lastError);
    else if (!node.online) add('tunnel up', 'grey', 'The machine is reachable, but its node program is not connected.');
  }
  if (node.online && node.pausedReason !== null) add(node.pausedReason === 'reconciling' ? 'reconciling' : 'paused');
  if (node.draining) add('draining', 'grey', 'Takes no new jobs until it is resumed.');
  for (const { runtime, state, resetsAt } of node.quota) {
    const resets = resetsAt === null ? '' : ` · resets ${formatStarted(resetsAt, now)}`;
    if (state === 'exhausted') add('quota used up', 'orange', `${runtimeLabel(runtime)}${resets}`);
    else if (state === 'credits_only') add('on credits', 'grey', `${runtimeLabel(runtime)}: quota used up${resets}`);
  }
  return badges;
}

// ---------------------------------------------------------------------------
// Browsing rules (architecture §12, api.md §5)
// ---------------------------------------------------------------------------

/** Finished jobs listed per task, besides all unfinished ones. */
export const FINISHED_JOBS_PER_TASK = 3;
/** A task without unfinished jobs and without activity for this long starts collapsed. */
export const COLLAPSE_IDLE_MS = 6 * 60 * 60_000;
/** A task without unfinished jobs and without activity for this long moves to "Earlier". */
export const EARLIER_AFTER_MS = 3 * 24 * 60 * 60_000;
/** The window of the top bar's "failed today" (hub clock). */
export const FAILED_TODAY_MS = 24 * 60 * 60_000;

const time = (iso: string | null): number => (iso === null ? Number.NEGATIVE_INFINITY : Date.parse(iso));

/** When a task last changed (hub clock): its latest job change, else its creation. */
export const taskActivityAt = (task: TaskView): number => Date.parse(task.lastActivityAt ?? task.createdAt);

export const hasUnfinishedJobs = (task: TaskView): boolean => task.counts.queued + task.counts.active > 0;

/** Finished jobs of a task that count as failed: a failing outcome or the verdict `failed`. */
export function failedJobCount(counts: TaskCounts): number {
  let failed = counts.byVerdict.failed ?? 0;
  for (const [outcome, n] of Object.entries(counts.byOutcome)) {
    if (outcome !== 'completed' && outcome !== 'stopped') failed += n ?? 0;
  }
  return failed;
}

/** Tasks with quiet or failed jobs sort first. */
export const needsAttention = (task: TaskView): boolean =>
  task.counts.quiet > 0 || failedJobCount(task.counts) > 0;

export const isIdle = (task: TaskView, now: number): boolean =>
  !hasUnfinishedJobs(task) && now - taskActivityAt(task) >= COLLAPSE_IDLE_MS;

export const isEarlier = (task: TaskView, now: number): boolean =>
  !hasUnfinishedJobs(task) && now - taskActivityAt(task) >= EARLIER_AFTER_MS;

/** Most recently finished first (hub clock), then the higher id. */
function byRecentFinish(a: JobView, b: JobView): number {
  return time(b.finishedAt) - time(a.finishedAt) || b.id - a.id;
}

/**
 * The jobs a task lists: all unfinished ones plus the latest `FINISHED_JOBS_PER_TASK`
 * finished ones, in dispatch order. Returns how many finished jobs were left out.
 */
export function visibleJobs(jobs: readonly JobView[]): { jobs: JobView[]; hidden: number } {
  const unfinished = jobs.filter(isUnfinished);
  const finished = jobs.filter((job) => !isUnfinished(job)).sort(byRecentFinish);
  const shown = [...unfinished, ...finished.slice(0, FINISHED_JOBS_PER_TASK)].sort((a, b) => a.id - b.id);
  return { jobs: shown, hidden: Math.max(0, finished.length - FINISHED_JOBS_PER_TASK) };
}

/** Attention first, then the most recent activity, then the id for a stable order. */
export function compareTasks(a: TaskView, b: TaskView): number {
  const attention = Number(needsAttention(b)) - Number(needsAttention(a));
  return attention || taskActivityAt(b) - taskActivityAt(a) || a.id.localeCompare(b.id);
}

export interface TaskGroup {
  task: TaskView;
  /** The listed jobs, in dispatch order. */
  jobs: JobView[];
  /** Finished jobs left out by the browsing rule (the board has them, the table does not list them). */
  hiddenFinished: number;
  /** Whether the group starts collapsed (idle for 6 h, or in Earlier). */
  collapsed: boolean;
}

export interface BoardLayout {
  /** Tasks with unfinished jobs or activity in the last 3 days. */
  current: TaskGroup[];
  /** Older tasks, most recent first. */
  earlier: TaskGroup[];
}

/** Applies the browsing rules to the tasks and jobs the board holds. */
export function arrangeBoard(
  tasks: Iterable<TaskView>,
  jobs: Iterable<JobView>,
  now: number,
): BoardLayout {
  const byTask = new Map<TaskId, JobView[]>();
  for (const job of jobs) {
    const list = byTask.get(job.task);
    if (list) list.push(job);
    else byTask.set(job.task, [job]);
  }
  const current: TaskGroup[] = [];
  const earlier: TaskGroup[] = [];
  for (const task of tasks) {
    const { jobs: shown, hidden } = visibleJobs(byTask.get(task.id) ?? []);
    const old = isEarlier(task, now);
    const group = { task, jobs: shown, hiddenFinished: hidden, collapsed: old || isIdle(task, now) };
    (old ? earlier : current).push(group);
  }
  current.sort((a, b) => compareTasks(a.task, b.task));
  earlier.sort((a, b) => taskActivityAt(b.task) - taskActivityAt(a.task) || a.task.id.localeCompare(b.task.id));
  return { current, earlier };
}

// ---------------------------------------------------------------------------
// Top-bar counts
// ---------------------------------------------------------------------------

export type CountKind = 'running' | 'quiet' | 'queued' | 'failedToday';

/** Whether a job is one the given top-bar count counts. */
export function matchesCount(kind: CountKind, job: JobView, now: number): boolean {
  switch (kind) {
    case 'running':
      return job.state !== 'queued' && displayStatus(job) === 'running';
    case 'quiet':
      return displayStatus(job) === 'quiet';
    case 'queued':
      return job.state === 'queued';
    case 'failedToday':
      return isFailure(job) && job.finishedAt !== null && now - Date.parse(job.finishedAt) < FAILED_TODAY_MS;
  }
}

/**
 * The next listed job a top-bar count refers to, after `currentId` in board order and
 * wrapping around, so repeated clicks step through the matching rows.
 */
export function nextMatch(
  order: readonly JobView[],
  kind: CountKind,
  now: number,
  currentId: JobId | null,
): JobView | null {
  const start = currentId === null ? -1 : order.findIndex((job) => job.id === currentId);
  for (let step = 1; step <= order.length; step += 1) {
    const job = order[(start + step + order.length) % order.length];
    if (job !== undefined && matchesCount(kind, job, now)) return job;
  }
  return null;
}

/** The listed jobs in the order the board shows them: current tasks, then Earlier. */
export function boardOrder(layout: BoardLayout): JobView[] {
  return [...layout.current, ...layout.earlier].flatMap((group) => group.jobs);
}

/** The top bar's "running" excludes quiet jobs, which have their own count. */
export const activeRunning = (counts: BoardCounts): number => Math.max(0, counts.running - counts.quiet);

/** Nodes the pause notice names before it counts the rest. */
const PAUSE_NOTICE_NODES = 3;

/**
 * The top bar's notice while the hub assigns no new work to any node, because it lost state
 * (for example after a restore from a backup) and waits to reconcile with the nodes that
 * showed it; `null` otherwise.
 */
export function pauseNotice(paused: HubPause | null): string | null {
  if (paused === null || paused.nodes.length === 0) return null;
  const named = paused.nodes.slice(0, PAUSE_NOTICE_NODES).join(', ');
  const more = paused.nodes.length - PAUSE_NOTICE_NODES;
  return `New work paused: reconciling with ${named}${more > 0 ? ` and ${more} more` : ''}`;
}

const GIB = 1024 ** 3;

/**
 * The top bar's notice while the hub refuses the files nodes upload, because its disk or a
 * node's share of it is full; `null` while it takes them.
 */
export function storageNotice(warnings: readonly StorageWarning[]): string | null {
  if (warnings.length === 0) return null;
  const disk = warnings.find((warning) => warning.kind === 'disk_low');
  const nodes = warnings.flatMap((warning) => (warning.node === null ? [] : [warning.node]));
  const reasons = [
    ...(disk === undefined ? [] : [`${(disk.bytes / GIB).toFixed(1)} GiB free on the hub`]),
    ...(nodes.length === 0 ? [] : [`limit reached for ${nodes.join(', ')}`]),
  ];
  return `Files not saved: ${reasons.join('; ')}`;
}

// ---------------------------------------------------------------------------
// Board state: the snapshot plus the stream's updates
// ---------------------------------------------------------------------------

export interface BoardData {
  /** When the hub took the latest snapshot; `null` before the first one. */
  generatedAt: string | null;
  quietAfterS: number;
  counts: BoardCounts;
  tasks: ReadonlyMap<TaskId, TaskView>;
  jobs: ReadonlyMap<JobId, JobView>;
  nodes: ReadonlyMap<NodeName, NodeView>;
  /** Set while the hub assigns no new work to any node (it reconciles after losing state). */
  hubPaused: HubPause | null;
  /** Why the hub refuses files that nodes upload; empty while it takes them. */
  storageWarnings: readonly StorageWarning[];
  /** When each job view arrived (board clock), to advance running durations. */
  receivedAt: ReadonlyMap<JobId, number>;
}

/** Tasks and jobs the board loaded on demand (Earlier, deep links): kept when a snapshot replaces the rest. */
export interface Retained {
  tasks: ReadonlySet<TaskId>;
  jobs: ReadonlySet<JobId>;
}

export const NOTHING_RETAINED: Retained = { tasks: new Set(), jobs: new Set() };

export function emptyBoard(): BoardData {
  return {
    generatedAt: null,
    quietAfterS: 600,
    counts: { running: 0, quiet: 0, queued: 0, failedToday: 0 },
    tasks: new Map(),
    jobs: new Map(),
    nodes: new Map(),
    hubPaused: null,
    storageWarnings: [],
    receivedAt: new Map(),
  };
}

export function applySnapshot(
  data: BoardData,
  snapshot: BoardSnapshot,
  receivedAt: number,
  retained: Retained = NOTHING_RETAINED,
): BoardData {
  const tasks = new Map<TaskId, TaskView>();
  const jobs = new Map<JobId, JobView>();
  const received = new Map<JobId, number>();
  for (const [id, task] of data.tasks) if (retained.tasks.has(id)) tasks.set(id, task);
  for (const [id, job] of data.jobs) {
    if (retained.tasks.has(job.task) || retained.jobs.has(id)) {
      jobs.set(id, job);
      received.set(id, data.receivedAt.get(id) ?? receivedAt);
    }
  }
  for (const task of snapshot.tasks) tasks.set(task.id, task);
  for (const job of snapshot.jobs) {
    jobs.set(job.id, job);
    received.set(job.id, receivedAt);
  }
  return {
    generatedAt: snapshot.generatedAt,
    quietAfterS: snapshot.quietAfterS,
    counts: snapshot.counts,
    tasks,
    jobs,
    nodes: new Map(snapshot.nodes.map((node) => [node.name, node])),
    hubPaused: snapshot.hubPaused,
    storageWarnings: snapshot.storageWarnings,
    receivedAt: received,
  };
}

/** Adds or replaces jobs (from an event, a page of jobs, or a stop request). */
export function upsertJobs(data: BoardData, views: readonly JobView[], receivedAt: number): BoardData {
  if (views.length === 0) return data;
  const jobs = new Map(data.jobs);
  const received = new Map(data.receivedAt);
  for (const job of views) {
    jobs.set(job.id, job);
    received.set(job.id, receivedAt);
  }
  return { ...data, jobs, receivedAt: received };
}

export function upsertTasks(data: BoardData, views: readonly TaskView[]): BoardData {
  if (views.length === 0) return data;
  const tasks = new Map(data.tasks);
  for (const task of views) tasks.set(task.id, task);
  return { ...data, tasks };
}

/** Applies one stream event; `step` events are not board state and leave it unchanged. */
export function applyEvent(
  data: BoardData,
  event: BoardEvent,
  receivedAt: number,
  retained: Retained = NOTHING_RETAINED,
): BoardData {
  switch (event.type) {
    case 'snapshot':
      return applySnapshot(data, event.snapshot, receivedAt, retained);
    case 'job':
      return upsertJobs(data, [event.job], receivedAt);
    case 'task':
      return upsertTasks(data, [event.task]);
    case 'node': {
      const nodes = new Map(data.nodes);
      nodes.set(event.node.name, event.node);
      return { ...data, nodes };
    }
    case 'counts':
      return { ...data, counts: event.counts };
    default:
      return data;
  }
}

/** `codex` → `Codex`, `claude-code` → `Claude`, `acp:gemini` → `Gemini`. */
export function runtimeLabel(runtime: string): string {
  if (runtime === 'claude-code') return 'Claude';
  if (runtime === 'command') return 'Command';
  const name = runtime.startsWith('acp:') ? runtime.slice(4) : runtime;
  return name.charAt(0).toUpperCase() + name.slice(1);
}

/** What a node says about a runtime: `Codex 0.180.0 · subscription`; how it is billed
 *  gives way to a missing login, since no job can run then. */
export function runtimeSummary(runtime: RuntimeView): string {
  const name = [runtimeLabel(runtime.runtime), runtime.version].filter(Boolean).join(' ');
  if (runtime.loggedIn === false) return `${name} · not logged in`;
  if (runtime.billingMode === 'api') return `${name} · API billing`;
  if (runtime.billingMode === 'subscription') return `${name} · subscription`;
  return name;
}
