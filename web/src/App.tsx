import { lazy, Suspense, useMemo, useState } from 'react';
import { Toast } from '@douyinfe/semi-ui-19';
import { JobsTable, type TableLayout } from './components/JobsTable';
import { NodesPanel } from './components/NodesPanel';
import { TopBar } from './components/TopBar';
import { useDemoBoard } from './hooks/useDemoBoard';
import { useJobParam } from './hooks/useJobParam';
import { useMediaQuery } from './hooks/useMediaQuery';
import { useThemeMode } from './hooks/useThemeMode';
import { boardCounts } from './lib/jobs';
import styles from './App.module.css';

// The drawer pulls in Markdown rendering and the log; load it on first use.
const JobDrawer = lazy(() => import('./components/JobDrawer'));

export default function App() {
  const { snapshot, now, syncedAt, stopJob } = useDemoBoard();
  const theme = useThemeMode();
  const [jobId, openJob, closeJob] = useJobParam();
  const compact = useMediaQuery('(max-width: 719px)');
  const medium = useMediaQuery('(max-width: 1023px)');
  const drawerFullWidth = useMediaQuery('(max-width: 759px)');
  const layout: TableLayout = compact ? 'compact' : medium ? 'medium' : 'wide';

  // Remember the last opened job so the drawer keeps its content while closing.
  const [drawerJobId, setDrawerJobId] = useState<number | null>(jobId);
  if (jobId !== null && jobId !== drawerJobId) setDrawerJobId(jobId);

  const { tasks, jobs, nodes } = snapshot;
  const counts = useMemo(() => boardCounts(jobs, now), [jobs, now]);
  const drawerJob = jobs.find((job) => job.id === drawerJobId) ?? null;
  const drawerTask = tasks.find((task) => task.id === drawerJob?.taskId) ?? null;
  const active = jobs.filter((job) => job.status === 'running' || job.status === 'queued').length;

  const handleStop = (id: number) => {
    stopJob(id);
    Toast.success({ content: `Stopped #${id}`, duration: 2 });
  };

  return (
    <>
      <TopBar
        counts={counts}
        syncedAgoMs={now - syncedAt}
        theme={theme.mode}
        followsSystem={theme.followsSystem}
        onToggleTheme={theme.toggle}
      />
      <main className={styles.layout}>
        <section className={styles.tasks} aria-labelledby="tasks-heading">
          <header className={styles.tasksHeader}>
            <h2 id="tasks-heading" className={styles.heading}>
              Tasks
            </h2>
            <span className={styles.summary}>
              {tasks.length} tasks · {jobs.length} jobs · {active} active
            </span>
          </header>
          <JobsTable
            tasks={tasks}
            jobs={jobs}
            now={now}
            layout={layout}
            onOpenJob={openJob}
            onStopJob={handleStop}
          />
        </section>
        <NodesPanel nodes={nodes} jobs={jobs} now={now} onOpenJob={openJob} />
      </main>
      {drawerJobId !== null && (
        <Suspense fallback={null}>
          <JobDrawer
            visible={jobId !== null}
            job={drawerJob}
            task={drawerTask}
            nodes={nodes}
            now={now}
            fullWidth={drawerFullWidth}
            onClose={closeJob}
            onStopJob={handleStop}
          />
        </Suspense>
      )}
    </>
  );
}
