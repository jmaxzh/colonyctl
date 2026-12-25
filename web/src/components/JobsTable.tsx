import { useMemo, type ComponentProps, type MouseEvent } from 'react';
import { Table, Tooltip } from '@douyinfe/semi-ui-19';
import type { JobId, JobView, TaskId } from '../api/types';
import type { TaskGroup } from '../lib/board';
import { currentActivity, displayStatus, elapsedMs, isWaiting, totalTokens } from '../lib/jobs';
import { formatDuration, formatExactNumber, formatTokens } from '../lib/format';
import { jobHref } from '../lib/url';
import { ActivityText } from './ActivityText';
import { JobActionButton, type JobAction } from './JobActionButton';
import { NodeLabel } from './NodeLabel';
import { ResultLabel } from './ResultLabel';
import { StatusTag } from './StatusTag';
import { TaskSectionHeader } from './TaskSectionHeader';
import styles from './JobsTable.module.css';

type Column = NonNullable<ComponentProps<typeof Table<JobView>>['columns']>[number];

/** `wide`: every column. `medium`: drops result and tokens. `compact`: two-line rows for phones. */
export type TableLayout = 'wide' | 'medium' | 'compact';

/** A row or task header to point at (top-bar counts, deep links). */
export interface Highlight {
  job: JobId | null;
  task: TaskId | null;
}

interface JobsTableProps {
  groups: readonly TaskGroup[];
  /** Tasks whose group is open. */
  expanded: ReadonlySet<TaskId>;
  onToggleTask: (id: TaskId, open: boolean) => void;
  now: number;
  quietAfterS: number;
  receivedAt: ReadonlyMap<JobId, number>;
  layout: TableLayout;
  highlight: Highlight;
  onOpenJob: (id: JobId) => void;
  onAction: (job: JobView, action: JobAction) => void;
  onShowRounds: (id: TaskId) => void;
}

function agentDetail(job: JobView): string {
  return [job.runtime, job.model].filter(Boolean).join(' · ');
}

function JobTitle({ job, onOpen, showId = true }: { job: JobView; onOpen: (id: JobId) => void; showId?: boolean }) {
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

function Elapsed({ job, now, receivedAt }: { job: JobView; now: number; receivedAt: number }) {
  const ms = elapsedMs(job, now, receivedAt);
  if (ms === null) return <span className={styles.muted}>—</span>;
  if (isWaiting(job)) {
    return (
      <span className={`${styles.num} ${styles.muted}`} title={`Waiting for ${formatDuration(ms)}`}>
        {formatDuration(ms)}
      </span>
    );
  }
  return <span className={styles.num}>{formatDuration(ms)}</span>;
}

function Tokens({ job }: { job: JobView }) {
  const total = totalTokens(job);
  if (total === null) return <span className={styles.muted}>—</span>;
  return (
    <span className={styles.num} title={`${formatExactNumber(total)} tokens (input, cache and output)`}>
      {formatTokens(total)}
    </span>
  );
}

function Agent({ job }: { job: JobView }) {
  return (
    <Tooltip content={agentDetail(job)} position="top">
      <span className={styles.agent}>{job.agent}</span>
    </Tooltip>
  );
}

export function JobsTable({
  groups,
  expanded,
  onToggleTask,
  now,
  quietAfterS,
  receivedAt,
  layout,
  highlight,
  onOpenJob,
  onAction,
  onShowRounds,
}: JobsTableProps) {
  // Rows follow the task order; within a task, the order the jobs were dispatched in.
  const rows = useMemo(() => groups.flatMap((group) => group.jobs), [groups]);
  const groupByTask = useMemo(() => new Map(groups.map((group) => [group.task.id, group])), [groups]);
  const expandedKeys = useMemo(() => [...expanded], [expanded]);

  const columns = useMemo((): Column[] => {
    const received = (job: JobView) => receivedAt.get(job.id) ?? now;
    if (layout === 'compact') {
      return [
        {
          title: 'Jobs',
          key: 'job',
          render: (_: unknown, job: JobView) => (
            <div className={styles.compact}>
              <div className={styles.compactTop}>
                <StatusTag job={job} now={now} quietAfterS={quietAfterS} />
                <JobTitle job={job} onOpen={onOpenJob} showId={false} />
                <Elapsed job={job} now={now} receivedAt={received(job)} />
                <JobActionButton job={job} onAction={onAction} />
              </div>
              <div className={styles.compactMeta}>
                <span className={styles.compactFacts}>
                  {job.agent} · <NodeLabel name={job.node} /> · <ResultLabel job={job} />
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
        render: (_: unknown, job: JobView) => <StatusTag job={job} now={now} quietAfterS={quietAfterS} />,
      },
      {
        title: 'Job',
        key: 'title',
        width: '25%',
        render: (_: unknown, job: JobView) => <JobTitle job={job} onOpen={onOpenJob} />,
      },
      {
        title: 'Agent',
        key: 'agent',
        width: 108,
        render: (_: unknown, job: JobView) => <Agent job={job} />,
      },
      {
        title: 'Node',
        key: 'node',
        width: 116,
        render: (_: unknown, job: JobView) => <NodeLabel name={job.node} />,
      },
      {
        title: 'Result',
        key: 'result',
        width: 112,
        hideWhenMedium: true,
        render: (_: unknown, job: JobView) => <ResultLabel job={job} />,
      },
      {
        title: 'Elapsed',
        key: 'elapsed',
        width: 68,
        align: 'right',
        render: (_: unknown, job: JobView) => <Elapsed job={job} now={now} receivedAt={received(job)} />,
      },
      {
        title: 'Tokens',
        key: 'tokens',
        width: 56,
        align: 'right',
        hideWhenMedium: true,
        render: (_: unknown, job: JobView) => <Tokens job={job} />,
      },
      {
        title: 'Now doing',
        key: 'activity',
        render: (_: unknown, job: JobView) => <ActivityText activity={currentActivity(job)} />,
      },
      {
        title: <span className={styles.srOnly}>Actions</span>,
        key: 'actions',
        width: 36,
        render: (_: unknown, job: JobView) => <JobActionButton job={job} onAction={onAction} />,
      },
    ];
    return all
      .filter((column) => layout === 'wide' || !column.hideWhenMedium)
      .map(({ hideWhenMedium: _hide, ...column }) => column);
  }, [layout, now, quietAfterS, receivedAt, onOpenJob, onAction]);

  return (
    <Table<JobView>
      className={`${styles.table} ${layout === 'compact' ? styles.isCompact : ''}`}
      size="small"
      columns={columns}
      dataSource={rows}
      rowKey="id"
      pagination={false}
      showHeader={layout !== 'compact'}
      groupBy="task"
      expandedRowKeys={expandedKeys}
      onExpand={(open, record) => {
        const key = (record as { groupKey?: unknown } | undefined)?.groupKey;
        if (typeof key === 'string') onToggleTask(key, open ?? false);
      }}
      clickGroupedRowToExpand
      renderGroupSection={(taskId) => {
        const group = groupByTask.get(String(taskId));
        if (!group) return null;
        return (
          <TaskSectionHeader
            task={group.task}
            jobs={group.jobs}
            now={now}
            highlighted={highlight.task === group.task.id}
            onShowRounds={onShowRounds}
          />
        );
      }}
      onRow={(job) => {
        if (!job) return {};
        const quiet = ['quiet', 'asking'].includes(displayStatus(job));
        const highlighted = highlight.job === job.id;
        return {
          className: `${styles.row} ${quiet ? styles.quietRow : ''} ${highlighted ? styles.highlightRow : ''}`,
          onClick: () => onOpenJob(job.id),
        };
      }}
    />
  );
}
