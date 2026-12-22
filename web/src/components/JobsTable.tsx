import { useMemo, type ComponentProps, type MouseEvent } from 'react';
import { Table, Tooltip } from '@douyinfe/semi-ui-19';
import type { Job, Task } from '../types';
import {
  currentActivity,
  displayState,
  elapsedMs,
  quietForMs,
  summarizeTask,
  totalTokens,
  type TaskSummary,
} from '../lib/jobs';
import { formatDuration, formatExactNumber, formatTokens } from '../lib/format';
import { jobHref } from '../lib/url';
import { ActivityText } from './ActivityText';
import { NodeLabel } from './NodeLabel';
import { StatusTag } from './StatusTag';
import { StopJobButton } from './StopJobButton';
import { TaskSectionHeader } from './TaskSectionHeader';
import { VerdictLabel } from './VerdictLabel';
import styles from './JobsTable.module.css';

type Column = NonNullable<ComponentProps<typeof Table<Job>>['columns']>[number];

/** `wide`: every column. `medium`: drops verdict and tokens. `compact`: two-line rows for phones. */
export type TableLayout = 'wide' | 'medium' | 'compact';

interface JobsTableProps {
  tasks: Task[];
  jobs: Job[];
  now: number;
  layout: TableLayout;
  onOpenJob: (id: number) => void;
  onStopJob: (id: number) => void;
}

function agentDetail(job: Job): string {
  const { runtime, model, effort } = job.agent;
  return [runtime, model, effort].filter(Boolean).join(' · ');
}

function JobTitle({ job, onOpen, showId = true }: { job: Job; onOpen: (id: number) => void; showId?: boolean }) {
  const open = (event: MouseEvent) => {
    event.preventDefault();
    event.stopPropagation();
    onOpen(job.id);
  };
  return (
    <span className={styles.titleCell}>
      <a className={styles.title} href={jobHref(job.id)} onClick={open} title={job.title}>
        {job.title}
      </a>
      {showId && <span className={styles.jobId}>#{job.id}</span>}
    </span>
  );
}

function Elapsed({ job, now }: { job: Job; now: number }) {
  const ms = elapsedMs(job, now);
  if (job.status === 'queued') {
    return (
      <span className={`${styles.num} ${styles.muted}`} title={`Waiting for ${formatDuration(ms)}`}>
        {formatDuration(ms)}
      </span>
    );
  }
  return <span className={styles.num}>{formatDuration(ms)}</span>;
}

function Tokens({ job }: { job: Job }) {
  const total = totalTokens(job);
  if (total === null) return <span className={styles.muted}>—</span>;
  return (
    <span className={styles.num} title={`${formatExactNumber(total)} tokens (input + output)`}>
      {formatTokens(total)}
    </span>
  );
}

function Agent({ job }: { job: Job }) {
  return (
    <Tooltip content={agentDetail(job)} position="top">
      <span className={styles.agent}>{job.agent.name}</span>
    </Tooltip>
  );
}

function Actions({ job, onStop }: { job: Job; onStop: (id: number) => void }) {
  return job.status === 'running' ? <StopJobButton jobId={job.id} onStop={onStop} /> : null;
}

export function JobsTable({ tasks, jobs, now, layout, onOpenJob, onStopJob }: JobsTableProps) {
  // Rows follow task order, then the order the orchestrator created the jobs in.
  const rows = useMemo(() => {
    const order = new Map(tasks.map((task, index) => [task.id, index]));
    return [...jobs].sort(
      (a, b) => (order.get(a.taskId) ?? Infinity) - (order.get(b.taskId) ?? Infinity) || a.id - b.id,
    );
  }, [tasks, jobs]);

  const summaries = useMemo(() => {
    const map = new Map<string, TaskSummary>();
    for (const task of tasks) {
      map.set(
        task.id,
        summarizeTask(
          rows.filter((job) => job.taskId === task.id),
          now,
        ),
      );
    }
    return map;
  }, [tasks, rows, now]);

  const columns = useMemo((): Column[] => {
    if (layout === 'compact') {
      return [
        {
          title: 'Jobs',
          key: 'job',
          render: (_: unknown, job: Job) => (
            <div className={styles.compact}>
              <div className={styles.compactTop}>
                <StatusTag state={displayState(job, now)} quietMs={quietForMs(job, now)} />
                <JobTitle job={job} onOpen={onOpenJob} showId={false} />
                <Elapsed job={job} now={now} />
                <Actions job={job} onStop={onStopJob} />
              </div>
              <div className={styles.compactMeta}>
                <span className={styles.compactFacts}>
                  {job.agent.name} · <NodeLabel name={job.node} /> · <Tokens job={job} />
                </span>
                <ActivityText activity={currentActivity(job)} />
              </div>
            </div>
          ),
        },
      ];
    }

    const all: (Column & { hideWhenMedium?: boolean })[] = [
      {
        title: 'Status',
        key: 'status',
        width: 104,
        render: (_: unknown, job: Job) => (
          <StatusTag state={displayState(job, now)} quietMs={quietForMs(job, now)} />
        ),
      },
      {
        title: 'Job',
        key: 'title',
        width: '27%',
        render: (_: unknown, job: Job) => <JobTitle job={job} onOpen={onOpenJob} />,
      },
      {
        title: 'Agent',
        key: 'agent',
        width: 108,
        render: (_: unknown, job: Job) => <Agent job={job} />,
      },
      {
        title: 'Node',
        key: 'node',
        width: 116,
        render: (_: unknown, job: Job) => <NodeLabel name={job.node} />,
      },
      {
        title: 'Verdict',
        key: 'verdict',
        width: 80,
        hideWhenMedium: true,
        render: (_: unknown, job: Job) => <VerdictLabel verdict={job.verdict} />,
      },
      {
        title: 'Elapsed',
        key: 'elapsed',
        width: 68,
        align: 'right',
        render: (_: unknown, job: Job) => <Elapsed job={job} now={now} />,
      },
      {
        title: 'Tokens',
        key: 'tokens',
        width: 56,
        align: 'right',
        hideWhenMedium: true,
        render: (_: unknown, job: Job) => <Tokens job={job} />,
      },
      {
        title: 'Now doing',
        key: 'activity',
        render: (_: unknown, job: Job) => <ActivityText activity={currentActivity(job)} />,
      },
      {
        title: <span className={styles.srOnly}>Actions</span>,
        key: 'actions',
        width: 36,
        render: (_: unknown, job: Job) => <Actions job={job} onStop={onStopJob} />,
      },
    ];
    return all
      .filter((column) => layout === 'wide' || !column.hideWhenMedium)
      .map(({ hideWhenMedium: _hide, ...column }) => column);
  }, [layout, now, onOpenJob, onStopJob]);

  const taskById = useMemo(() => new Map(tasks.map((task) => [task.id, task])), [tasks]);

  return (
    <Table<Job>
      className={`${styles.table} ${layout === 'compact' ? styles.isCompact : ''}`}
      size="small"
      columns={columns}
      dataSource={rows}
      rowKey="id"
      pagination={false}
      showHeader={layout !== 'compact'}
      groupBy="taskId"
      defaultExpandAllGroupRows
      clickGroupedRowToExpand
      renderGroupSection={(taskId) => {
        const task = taskById.get(String(taskId));
        const summary = summaries.get(String(taskId));
        if (!task || !summary) return null;
        return <TaskSectionHeader task={task} summary={summary} now={now} />;
      }}
      onRow={(job) => {
        if (!job) return {};
        const quiet = displayState(job, now) === 'quiet';
        return {
          className: `${styles.row} ${quiet ? styles.quietRow : ''}`,
          onClick: () => onOpenJob(job.id),
        };
      }}
    />
  );
}
