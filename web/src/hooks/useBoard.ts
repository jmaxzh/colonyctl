import { useCallback, useEffect, useRef, useState } from 'react';
import type { BoardApi, ConnectionStatus } from '../api/client';
import type { JobActionResponse, JobId, StepView, TaskId } from '../api/types';
import { applyEvent, applySnapshot, emptyBoard, upsertJobs, upsertTasks, type BoardData } from '../lib/board';

/** Jobs fetched per task loaded on demand; the browsing rule then picks what to list. */
const JOBS_PER_LOADED_TASK = 50;
/** Tasks per "Earlier" page. */
const EARLIER_PAGE = 20;

export interface EarlierState {
  /** Whether a page was requested at least once. */
  opened: boolean;
  loading: boolean;
  /** The cursor for the next page; `null` when there is none (after the first page). */
  nextBefore: string | null;
  error: string | null;
}

/** See {@link Board.onStep}. */
export type StepSubscription = (listener: (step: StepView) => void, onResync?: () => void) => () => void;

export interface Board {
  data: BoardData;
  status: ConnectionStatus;
  /** When the last event arrived (board clock); `null` before the first. */
  syncedAt: number | null;
  /** Tasks loaded through "Earlier" or a deep link, in load order. */
  loadedTasks: readonly TaskId[];
  earlier: EarlierState;
  /**
   * Listens to the focused job's new steps; returns the unsubscribe function. `onResync`
   * is called whenever the stream (re)starts with a snapshot: the hub does not resend the
   * steps that arrived while the board was not connected, so the listener fetches them.
   */
  onStep: StepSubscription;
  stopJob: (id: JobId) => Promise<JobActionResponse>;
  cancelJob: (id: JobId) => Promise<JobActionResponse>;
  loadEarlier: () => Promise<void>;
  /** Makes sure a task and its jobs are on the board (deep links). Resolves to whether it exists. */
  ensureTask: (id: TaskId) => Promise<boolean>;
  /** Makes sure a job is on the board (deep links). Resolves to whether it exists. */
  ensureJob: (id: JobId) => Promise<boolean>;
  /** The tasks of a dispatching session, most recent first (legacy `?s=` links). */
  sessionTasks: (session: string) => Promise<TaskId[]>;
}

/**
 * The board's data: the snapshot and the event stream (reconnecting), plus tasks and
 * jobs loaded on demand. `focusJob` also streams that job's steps (`?job=` on the stream).
 */
export function useBoard(api: BoardApi, focusJob: JobId | null): Board {
  const [data, setData] = useState<BoardData>(emptyBoard);
  const [status, setStatus] = useState<ConnectionStatus>('connecting');
  const [syncedAt, setSyncedAt] = useState<number | null>(null);
  const [loadedTasks, setLoadedTasks] = useState<TaskId[]>([]);
  const [earlier, setEarlier] = useState<EarlierState>({
    opened: false,
    loading: false,
    nextBefore: null,
    error: null,
  });
  // Kept across snapshots: what the board loaded on demand.
  const retained = useRef({ tasks: new Set<TaskId>(), jobs: new Set<JobId>() });
  const stepListeners = useRef(new Set<(step: StepView) => void>());
  const resyncListeners = useRef(new Set<() => void>());

  useEffect(() => {
    let cancelled = false;
    // The stream starts with a snapshot too; this one only makes the first paint faster.
    api
      .getBoard()
      .then((snapshot) => {
        if (cancelled) return;
        setData((current) =>
          current.generatedAt === null ? applySnapshot(current, snapshot, api.now(), retained.current) : current,
        );
        setSyncedAt((current) => current ?? api.now());
      })
      .catch(() => {
        // The stream reports the connection state (including a missing login).
      });
    return () => {
      cancelled = true;
    };
  }, [api]);

  useEffect(
    () =>
      api.subscribe(
        { job: focusJob },
        {
          onStatus: setStatus,
          onEvent: (event) => {
            const at = api.now();
            setSyncedAt(at);
            if (event.type === 'step') {
              for (const listener of stepListeners.current) listener(event.step);
              return;
            }
            if (event.type === 'snapshot') {
              for (const listener of resyncListeners.current) listener();
            }
            setData((current) => applyEvent(current, event, at, retained.current));
          },
        },
      ),
    [api, focusJob],
  );

  const onStep = useCallback<StepSubscription>((listener, onResync) => {
    stepListeners.current.add(listener);
    if (onResync) resyncListeners.current.add(onResync);
    return () => {
      stepListeners.current.delete(listener);
      if (onResync) resyncListeners.current.delete(onResync);
    };
  }, []);

  const act = useCallback(
    async (request: Promise<JobActionResponse>) => {
      const response = await request;
      setData((current) => upsertJobs(current, [response.job], api.now()));
      return response;
    },
    [api],
  );
  const stopJob = useCallback((id: JobId) => act(api.stopJob(id)), [act, api]);
  const cancelJob = useCallback((id: JobId) => act(api.cancelJob(id)), [act, api]);

  /** Loads tasks with their jobs and keeps them across snapshots. */
  const loadTasks = useCallback(
    async (tasks: Awaited<ReturnType<BoardApi['getTask']>>[]) => {
      const pages = await Promise.all(tasks.map((task) => api.listJobs({ task: task.id, limit: JOBS_PER_LOADED_TASK })));
      for (const task of tasks) retained.current.tasks.add(task.id);
      setData((current) =>
        upsertJobs(
          upsertTasks(current, tasks),
          pages.flatMap((page) => page.jobs),
          api.now(),
        ),
      );
      setLoadedTasks((current) => [...current, ...tasks.map((task) => task.id).filter((id) => !current.includes(id))]);
    },
    [api],
  );

  const earlierRef = useRef(earlier);
  earlierRef.current = earlier;
  const dataRef = useRef(data);
  dataRef.current = data;

  const loadEarlier = useCallback(async () => {
    const state = earlierRef.current;
    if (state.loading || (state.opened && state.nextBefore === null)) return;
    setEarlier({ ...state, opened: true, loading: true, error: null });
    try {
      let before = state.opened ? state.nextBefore : null;
      const found: Awaited<ReturnType<BoardApi['getTask']>>[] = [];
      // Skip pages that only hold tasks the snapshot already has.
      for (;;) {
        const page = await api.listTasks({ before, limit: EARLIER_PAGE });
        found.push(...page.tasks.filter((task) => !dataRef.current.tasks.has(task.id)));
        before = page.nextBefore;
        if (found.length > 0 || before === null) break;
      }
      await loadTasks(found);
      setEarlier({ opened: true, loading: false, nextBefore: before, error: null });
    } catch (error) {
      setEarlier((current) => ({ ...current, loading: false, error: describe(error) }));
    }
  }, [api, loadTasks]);

  const ensureTask = useCallback(
    async (id: TaskId) => {
      if (dataRef.current.tasks.has(id)) return true;
      try {
        await loadTasks([await api.getTask(id)]);
        return true;
      } catch {
        return false;
      }
    },
    [api, loadTasks],
  );

  const ensureJob = useCallback(
    async (id: JobId) => {
      if (dataRef.current.jobs.has(id)) return true;
      try {
        const job = await api.getJob(id);
        retained.current.jobs.add(id);
        setData((current) => upsertJobs(current, [job], api.now()));
        // Show the job's task too, so the drawer can name it and the table can list it.
        if (!dataRef.current.tasks.has(job.task)) {
          await api
            .getTask(job.task)
            .then((task) => loadTasks([task]))
            .catch(() => undefined);
        }
        return true;
      } catch {
        return false;
      }
    },
    [api, loadTasks],
  );

  const sessionTasks = useCallback(
    async (session: string) => {
      try {
        const page = await api.listTasks({ session, limit: EARLIER_PAGE });
        return page.tasks.map((task) => task.id);
      } catch {
        return [];
      }
    },
    [api],
  );

  return {
    data,
    status,
    syncedAt,
    loadedTasks,
    earlier,
    onStep,
    stopJob,
    cancelJob,
    loadEarlier,
    ensureTask,
    ensureJob,
    sessionTasks,
  };
}

export function describe(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}
