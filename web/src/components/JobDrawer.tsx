import { useCallback, useEffect, useRef, type ReactNode } from 'react';
import { Banner, Button, Descriptions, SideSheet, Typography } from '@douyinfe/semi-ui-19';
import { IconArrowDown } from '@douyinfe/semi-icons';
import type { Job, Node, Task } from '../types';
import { displayState, elapsedMs, latestMessage, quietForMs } from '../lib/jobs';
import { formatClock, formatClockSeconds, formatDuration, formatSpan } from '../lib/format';
import { Markdown } from './Markdown';
import { NodeLabel } from './NodeLabel';
import { StatusTag } from './StatusTag';
import { StepLog } from './StepLog';
import { StopJobButton } from './StopJobButton';
import { UsageSummary } from './UsageSummary';
import { VerdictLabel } from './VerdictLabel';
import styles from './JobDrawer.module.css';

export interface JobDrawerProps {
  visible: boolean;
  /** The job to show. Stays set while the drawer animates closed. */
  job: Job | null;
  task: Task | null;
  nodes: Node[];
  now: number;
  fullWidth: boolean;
  onClose: () => void;
  onStopJob: (id: number) => void;
}

function timing(job: Job, now: number): string {
  const created = `Created ${formatClockSeconds(job.createdAt)}`;
  if (job.startedAt === null) return `${created} · waiting ${formatDuration(elapsedMs(job, now))}`;
  const started = `started ${formatClockSeconds(job.startedAt)}`;
  if (job.finishedAt === null) return `${created} · ${started} · running ${formatDuration(elapsedMs(job, now))}`;
  return `${created} · ${started} · ended ${formatClockSeconds(job.finishedAt)} · took ${formatDuration(elapsedMs(job, now))}`;
}

function lastOutputLine(output: string): string {
  const lines = output.trimEnd().split('\n');
  return lines[lines.length - 1] ?? '';
}

function QuietDetail({ job }: { job: Job }) {
  const last = job.steps[job.steps.length - 1];
  const since = `Silent since ${formatClock(job.lastEventAt)}.`;
  if (last?.kind !== 'command') return <>{since} Stop the job if it is waiting on something that will not come.</>;
  const output = lastOutputLine(last.output);
  return (
    <>
      {since} Last step: <code className={styles.inlineCode}>{last.command}</code>
      {output !== '' && (
        <>
          , last output <code className={styles.inlineCode}>{output}</code>
        </>
      )}
      . Stop the job if it is waiting on something that will not come.
    </>
  );
}

function StateBanner({ job, now }: { job: Job; now: number }) {
  const state = displayState(job, now);
  if (state === 'quiet') {
    return (
      <Banner
        className={styles.banner}
        type="warning"
        fullMode={false}
        closeIcon={null}
        title={`No new step for ${formatSpan(quietForMs(job, now))}`}
        description={<QuietDetail job={job} />}
      />
    );
  }
  if (state === 'queued' && job.waitingFor !== null) {
    const { resource, node, heldBy } = job.waitingFor;
    return (
      <Banner
        className={styles.banner}
        type="info"
        fullMode={false}
        closeIcon={null}
        description={`Waiting for ${resource} on ${node}${heldBy === null ? '' : `, held by #${heldBy}`}. Starts automatically when the lock is released.`}
      />
    );
  }
  return null;
}

function ConclusionCard({ job }: { job: Job }) {
  if (job.conclusion !== null) {
    return (
      <section className={styles.card} aria-labelledby="conclusion-heading">
        <header className={styles.cardHeader}>
          <h3 id="conclusion-heading" className={styles.sectionTitle}>
            Conclusion
          </h3>
          <span className={styles.cardMeta}>
            Verdict <VerdictLabel verdict={job.verdict} />
          </span>
        </header>
        <Markdown source={job.conclusion} />
      </section>
    );
  }
  const message = latestMessage(job);
  if (message !== null && job.status === 'running') {
    return (
      <section className={styles.card} aria-labelledby="conclusion-heading">
        <header className={styles.cardHeader}>
          <h3 id="conclusion-heading" className={styles.sectionTitle}>
            Latest message
          </h3>
          <span className={styles.cardMeta}>
            {formatClockSeconds(message.at)} · the conclusion appears when the job finishes
          </span>
        </header>
        <Markdown source={message.markdown} />
      </section>
    );
  }
  return (
    <section className={`${styles.card} ${styles.emptyCard}`}>
      <Typography.Text type="tertiary">
        {job.status === 'stopped'
          ? 'Stopped before the agent wrote a conclusion.'
          : job.status === 'queued'
            ? 'No conclusion yet: the job has not started.'
            : 'No conclusion yet: the agent has not posted a message.'}
      </Typography.Text>
    </section>
  );
}

type DrawerHeaderProps = Pick<JobDrawerProps, 'task' | 'nodes' | 'now' | 'onStopJob'> & { job: Job };

function DrawerHeader({ job, task, nodes, now, onStopJob }: DrawerHeaderProps) {
  const node = nodes.find((n) => n.name === job.node);
  const held = node?.resources.filter((r) => r.heldBy === job.id).map((r) => r.name) ?? [];
  const agent = [job.agent.runtime, job.agent.model, job.agent.effort].filter(Boolean).join(' · ');

  const facts: { key: string; value: ReactNode }[] = [
    { key: 'Task', value: task?.title ?? job.taskId },
    {
      key: 'Agent',
      value: (
        <span>
          {job.agent.name} <span className={styles.subtle}>· {agent}</span>
        </span>
      ),
    },
    {
      key: 'Node',
      value: (
        <span className={styles.nodeValue}>
          <NodeLabel name={job.node} />
          {held.length > 0 && <span className={styles.subtle}>· holds {held.join(', ')}</span>}
        </span>
      ),
    },
    { key: 'Timing', value: <span className={styles.numeric}>{timing(job, now)}</span> },
    {
      key: 'Worktree',
      value:
        job.worktree === null ? (
          <span className={styles.subtle}>Created when the job starts</span>
        ) : (
          <Typography.Text className={styles.path} copyable={{ content: job.worktree }}>
            {job.worktree}
          </Typography.Text>
        ),
    },
  ];

  return (
    <div className={styles.header}>
      <div className={styles.titleRow}>
        <StatusTag state={displayState(job, now)} quietMs={quietForMs(job, now)} />
        <h2 className={styles.title}>{job.title}</h2>
        <span className={styles.jobId}>#{job.id}</span>
        {job.status === 'running' && (
          <span className={styles.headerAction}>
            <StopJobButton jobId={job.id} onStop={onStopJob} withLabel />
          </span>
        )}
      </div>
      <Descriptions className={styles.facts} align="left" size="small" data={facts} />
    </div>
  );
}

export default function JobDrawer({ visible, job, task, nodes, now, fullWidth, onClose, onStopJob }: JobDrawerProps) {
  const scrollRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    scrollRef.current?.scrollTo({ top: 0 });
  }, [job?.id]);

  const jumpToLatest = useCallback(() => {
    const el = scrollRef.current;
    if (el) el.scrollTo({ top: el.scrollHeight, behavior: 'smooth' });
  }, []);

  return (
    <SideSheet
      className={styles.sheet}
      visible={visible && job !== null}
      onCancel={onClose}
      width={fullWidth ? '100%' : 720}
      closeOnEsc
      bodyStyle={{ padding: 0, overflow: 'hidden', display: 'flex', flexDirection: 'column' }}
      title={
        job === null ? null : (
          <DrawerHeader job={job} task={task} nodes={nodes} now={now} onStopJob={onStopJob} />
        )
      }
    >
      {job !== null && (
        <div ref={scrollRef} className={styles.scroll}>
          <StateBanner job={job} now={now} />
          <ConclusionCard job={job} />
          {job.usage !== null && (
            <section className={styles.section} aria-labelledby="usage-heading">
              <h3 id="usage-heading" className={styles.sectionTitle}>
                Usage
              </h3>
              <UsageSummary usage={job.usage} />
            </section>
          )}
          <section className={styles.logSection} aria-labelledby="log-heading">
            <header className={styles.logHeader}>
              <h3 id="log-heading" className={styles.sectionTitle}>
                Log <span className={styles.count}>{job.steps.length} steps</span>
              </h3>
              <Button size="small" theme="borderless" icon={<IconArrowDown />} onClick={jumpToLatest}>
                Jump to latest
              </Button>
            </header>
            <StepLog steps={job.steps} />
          </section>
        </div>
      )}
    </SideSheet>
  );
}
