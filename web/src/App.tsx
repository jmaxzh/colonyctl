import { lazy, Suspense, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Banner, Toast } from '@douyinfe/semi-ui-19';
import { ApiRequestError, type BoardApi } from './api/client';
import type { JobId, JobView, TaskId } from './api/types';
import { EarlierSection } from './components/EarlierSection';
import type { JobAction } from './components/JobActionButton';
import { JobsTable, type Highlight, type TableLayout } from './components/JobsTable';
import { NodesPanel } from './components/NodesPanel';
import { TopBar } from './components/TopBar';
import { describe, useBoard } from './hooks/useBoard';
import { useJobSteps } from './hooks/useJobSteps';
import { useMediaQuery } from './hooks/useMediaQuery';
import { useThemeMode } from './hooks/useThemeMode';
import { useUrlParams } from './hooks/useUrlParams';
import { arrangeBoard, boardOrder, nextMatch, type CountKind, type TaskGroup } from './lib/board';
import { isUnfinished } from './lib/jobs';
import styles from './App.module.css';

// The drawer pulls in Markdown rendering and the log; load it on first use.
const JobDrawer = lazy(() => import('./components/JobDrawer'));
const RoundsSheet = lazy(() => import('./components/RoundsSheet'));

const TICK_MS = 1_000;
/** How long a row stays highlighted after a jump. */
const HIGHLIGHT_MS = 2_600;
const NO_HIGHLIGHT: Highlight = { job: null, task: null };

function useNow(api: BoardApi): number {
  const [now, setNow] = useState(() => api.now());
  useEffect(() => {
    const tick = window.setInterval(() => setNow(api.now()), TICK_MS);
    return () => window.clearInterval(tick);
  }, [api]);
  return now;
}

function scrollToRow(selector: string): void {
  window.requestAnimationFrame(() => {
    document.querySelector(selector)?.scrollIntoView({ block: 'center', behavior: 'smooth' });
  });
}

const rowSelector = (id: JobId) => `tr[data-row-key="${id}"]:not(.semi-table-row-section)`;
const taskSelector = (id: TaskId) => `[data-task-id="${CSS.escape(id)}"]`;

function actionMessage(job: JobView, action: JobAction, changed: boolean): string {
  if (action === 'cancel') return changed ? `Cancelled #${job.id}` : `#${job.id} had already finished`;
  return changed ? `Stopping #${job.id}` : `#${job.id} had already finished`;
}

export default function App({ api }: { api: BoardApi }) {
  const { params, openJob, closeJob, setTask } = useUrlParams();
  const board = useBoard(api, params.job);
  const now = useNow(api);
  const theme = useThemeMode();
  const compact = useMediaQuery('(max-width: 719px)');
  const medium = useMediaQuery('(max-width: 1023px)');
  const drawerFullWidth = useMediaQuery('(max-width: 759px)');
  const layoutKind: TableLayout = compact ? 'compact' : medium ? 'medium' : 'wide';
  const { data } = board;

  // The browsing rules work in hours; re-arranging once a minute is enough.
  const minute = Math.floor(now / 60_000);
  const layout = useMemo(
    () => arrangeBoard(data.tasks.values(), data.jobs.values(), minute * 60_000),
    [data.tasks, data.jobs, minute],
  );

  // Group open/closed: the browsing rule's default until the viewer toggles it.
  const [toggled, setToggled] = useState<ReadonlyMap<TaskId, boolean>>(new Map());
  const expandedOf = useCallback(
    (groups: readonly TaskGroup[]) =>
      new Set(groups.filter((g) => toggled.get(g.task.id) ?? !g.collapsed).map((g) => g.task.id)),
    [toggled],
  );
  const expandedCurrent = useMemo(() => expandedOf(layout.current), [expandedOf, layout.current]);
  const expandedEarlier = useMemo(() => expandedOf(layout.earlier), [expandedOf, layout.earlier]);
  const toggleTask = useCallback((id: TaskId, open: boolean) => {
    setToggled((current) => new Map(current).set(id, open));
  }, []);

  const [highlight, setHighlight] = useState<Highlight>(NO_HIGHLIGHT);
  const highlightTimer = useRef(0);
  const point = useCallback((target: Highlight) => {
    window.clearTimeout(highlightTimer.current);
    setHighlight(target);
    if (target.task !== null) setToggled((current) => new Map(current).set(target.task as TaskId, true));
    highlightTimer.current = window.setTimeout(() => setHighlight(NO_HIGHLIGHT), HIGHLIGHT_MS);
  }, []);
  useEffect(() => {
    if (highlight.job !== null) scrollToRow(rowSelector(highlight.job));
    else if (highlight.task !== null) scrollToRow(taskSelector(highlight.task));
  }, [highlight]);

  // Top-bar counts: each click moves to the next matching row.
  const lastJump = useRef<{ kind: CountKind; job: JobId } | null>(null);
  const jump = useCallback(
    (kind: CountKind) => {
      const previous = lastJump.current?.kind === kind ? lastJump.current.job : null;
      const job = nextMatch(boardOrder(layout), kind, now, previous);
      if (job === null) {
        Toast.info({ content: 'None of these jobs is listed on the board', duration: 2 });
        return;
      }
      lastJump.current = { kind, job: job.id };
      // Expand the task first so the row exists, then point at it.
      setToggled((current) => new Map(current).set(job.task, true));
      point({ job: job.id, task: null });
    },
    [layout, now, point],
  );

  // Deep links: `?task=` (and the legacy `?s=`), `?job=`.
  const { ensureTask, ensureJob, sessionTasks } = board;
  useEffect(() => {
    if (params.session === null || params.task !== null) return;
    let cancelled = false;
    void sessionTasks(params.session).then((ids) => {
      if (cancelled) return;
      if (ids[0] === undefined) Toast.warning({ content: `No tasks for session ${params.session}`, duration: 3 });
      else setTask(ids[0]);
    });
    return () => {
      cancelled = true;
    };
  }, [params.session, params.task, sessionTasks, setTask]);

  const ready = data.generatedAt !== null;
  useEffect(() => {
    if (params.task === null || !ready) return;
    const id = params.task;
    let cancelled = false;
    void ensureTask(id).then((found) => {
      if (cancelled) return;
      if (found) point({ job: null, task: id });
      else Toast.warning({ content: `Task ${id} was not found`, duration: 3 });
    });
    return () => {
      cancelled = true;
    };
  }, [params.task, ready, ensureTask, point]);

  useEffect(() => {
    if (params.job === null || !ready) return;
    const id = params.job;
    let cancelled = false;
    void ensureJob(id).then((found) => {
      if (cancelled || found) return;
      Toast.warning({ content: `Job #${id} was not found`, duration: 3 });
      closeJob();
    });
    return () => {
      cancelled = true;
    };
  }, [params.job, ready, ensureJob, closeJob]);

  // Remember the last opened job so the drawer keeps its content while closing.
  const [drawerJobId, setDrawerJobId] = useState<JobId | null>(params.job);
  if (params.job !== null && params.job !== drawerJobId) setDrawerJobId(params.job);
  const drawerJob = drawerJobId === null ? null : (data.jobs.get(drawerJobId) ?? null);
  const drawerTask = drawerJob === null ? null : (data.tasks.get(drawerJob.task) ?? null);
  const steps = useJobSteps(api, drawerJob?.id ?? null, drawerJob?.attempts ?? 0, board.onStep);

  const { stopJob, cancelJob } = board;
  const handleAction = useCallback(
    (job: JobView, action: JobAction) => {
      const request = action === 'stop' ? stopJob(job.id) : cancelJob(job.id);
      request
        .then((response) => Toast.success({ content: actionMessage(job, action, response.changed), duration: 2 }))
        .catch((error: unknown) => {
          const content =
            error instanceof ApiRequestError && error.code === 'conflict'
              ? `#${job.id} has already started; stop it instead`
              : `Could not ${action} #${job.id}: ${describe(error)}`;
          Toast.error({ content, duration: 4 });
        });
    },
    [stopJob, cancelJob],
  );

  // Like the drawer's job: kept while the sheet closes.
  const [roundsTask, setRoundsTask] = useState<TaskId | null>(null);
  const [roundsVisible, setRoundsVisible] = useState(false);
  const showRounds = useCallback((id: TaskId) => {
    setRoundsTask(id);
    setRoundsVisible(true);
  }, []);

  const listed = layout.current.flatMap((group) => group.jobs);
  const active = listed.filter(isUnfinished).length;
  const nodes = useMemo(() => [...data.nodes.values()], [data.nodes]);

  const tableProps = {
    onToggleTask: toggleTask,
    now,
    quietAfterS: data.quietAfterS,
    receivedAt: data.receivedAt,
    layout: layoutKind,
    highlight,
    onOpenJob: openJob,
    onAction: handleAction,
    onShowRounds: showRounds,
  };

  return (
    <>
      <TopBar
        counts={data.counts}
        quietAfterS={data.quietAfterS}
        status={board.status}
        syncedAgoMs={board.syncedAt === null ? null : now - board.syncedAt}
        hubPaused={data.hubPaused}
        storageWarnings={data.storageWarnings}
        mock={api.mode === 'mock'}
        theme={theme.mode}
        followsSystem={theme.followsSystem}
        onToggleTheme={theme.toggle}
        onJump={jump}
      />
      {board.status === 'unauthorized' && (
        <Banner
          className={styles.notice}
          type="warning"
          closeIcon={null}
          description="Not signed in. Open a one-time login link: qarig up prints one, and qarig board prints a new one. The board then connects by itself."
        />
      )}
      <main className={styles.layout}>
        <section className={styles.tasks} aria-labelledby="tasks-heading">
          <header className={styles.tasksHeader}>
            <h2 id="tasks-heading" className={styles.heading}>
              Tasks
            </h2>
            <span className={styles.summary}>
              {layout.current.length} tasks · {listed.length} jobs · {active} active
            </span>
          </header>
          {layout.current.length > 0 ? (
            <JobsTable groups={layout.current} expanded={expandedCurrent} {...tableProps} />
          ) : (
            <p className={styles.empty}>
              {ready
                ? 'No tasks in the last 3 days. Jobs appear here as soon as an orchestrator dispatches them.'
                : 'Loading…'}
            </p>
          )}
          <EarlierSection count={layout.earlier.length} state={board.earlier} onLoad={() => void board.loadEarlier()}>
            {layout.earlier.length > 0 && (
              <JobsTable groups={layout.earlier} expanded={expandedEarlier} {...tableProps} />
            )}
          </EarlierSection>
        </section>
        <NodesPanel nodes={nodes} jobs={data.jobs.values()} now={now} onOpenJob={openJob} />
      </main>
      {roundsTask !== null && (
        <Suspense fallback={null}>
          <RoundsSheet
            api={api}
            visible={roundsVisible}
            task={data.tasks.get(roundsTask) ?? null}
            jobs={[...data.jobs.values()].filter((job) => job.task === roundsTask)}
            onClose={() => setRoundsVisible(false)}
            onOpenJob={openJob}
          />
        </Suspense>
      )}
      {drawerJobId !== null && (
        <Suspense fallback={null}>
          <JobDrawer
            api={api}
            visible={params.job !== null}
            job={drawerJob}
            task={drawerTask}
            nodes={data.nodes}
            now={now}
            quietAfterS={data.quietAfterS}
            receivedAt={drawerJob === null ? now : (data.receivedAt.get(drawerJob.id) ?? now)}
            steps={steps}
            fullWidth={drawerFullWidth}
            onClose={closeJob}
            onAction={handleAction}
          />
        </Suspense>
      )}
    </>
  );
}
