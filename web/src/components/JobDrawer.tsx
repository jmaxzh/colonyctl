import { useCallback, useEffect, useMemo, useRef, type ReactNode } from 'react';
import { Banner, Button, Descriptions, SideSheet, Spin, Typography } from '@douyinfe/semi-ui-19';
import { IconArrowDown } from '@douyinfe/semi-icons';
import type { BoardApi } from '../api/client';
import type { JobView, NodeView, StepView, TaskView } from '../api/types';
import { useLoaded } from '../hooks/useReport';
import { jobHref } from '../lib/url';
import type { JobSteps } from '../hooks/useJobSteps';
import {
  displayStatus,
  elapsedMs,
  isWaiting,
  OUTCOME_LABEL,
  quietForMs,
  stopRequester,
  waitingText,
} from '../lib/jobs';
import { versionText } from '../lib/checks';
import { buildLog, latestMessage } from '../lib/steps';
import { formatClock, formatClockSeconds, formatDuration, formatSpan } from '../lib/format';
import { ChecksCard } from './ChecksCard';
import { JobActionButton, type JobAction } from './JobActionButton';
import { Markdown } from './Markdown';
import { NodeLabel } from './NodeLabel';
import { StatusTag } from './StatusTag';
import { StepLog } from './StepLog';
import { UsageSummary } from './UsageSummary';
import { ResultLabel } from './ResultLabel';
import styles from './JobDrawer.module.css';

export interface JobDrawerProps {
  api: BoardApi;
  visible: boolean;
  /** The job to show. Stays set while the drawer animates closed. */
  job: JobView | null;
  task: TaskView | null;
  nodes: ReadonlyMap<string, NodeView>;
  now: number;
  quietAfterS: number;
  receivedAt: number;
  steps: JobSteps;
  fullWidth: boolean;
  onClose: () => void;
  onAction: (job: JobView, action: JobAction) => void;
}

function timing(job: JobView, now: number, receivedAt: number): string {
  const elapsed = elapsedMs(job, now, receivedAt);
  const span = elapsed === null ? '' : formatDuration(elapsed);
  const queued = `Queued ${formatClockSeconds(job.queuedAt)}`;
  if (isWaiting(job)) return `${queued} · waiting ${span}`;
  const started = job.startedAt === null ? '' : ` · started ${formatClockSeconds(job.startedAt)}`;
  if (job.state !== 'finished') return `${queued}${started}${span === '' ? '' : ` · running ${span}`}`;
  const ended = job.finishedAt === null ? '' : ` · ended ${formatClockSeconds(job.finishedAt)}`;
  return `${queued}${started}${ended}${span === '' ? '' : ` · ran ${span}`}`;
}

function lastOutputLine(output: string): string {
  const lines = output.trimEnd().split('\n');
  return lines[lines.length - 1] ?? '';
}

function QuietDetail({ job, steps }: { job: JobView; steps: readonly StepView[] }) {
  const since = job.lastActivityAt === null ? '' : `Silent since ${formatClock(job.lastActivityAt)}. `;
  const advice = 'Stop the job if it is waiting on something that will not come.';
  const last = steps[steps.length - 1]?.untrusted;
  if (last?.kind !== 'tool_result' && last?.kind !== 'tool_call') {
    return (
      <>
        {since}
        {advice}
      </>
    );
  }
  const call = [...steps].reverse().find((step) => step.untrusted.kind === 'tool_call')?.untrusted;
  const output = last.kind === 'tool_result' ? lastOutputLine(last.output) : '';
  return (
    <>
      {since}
      {call?.kind === 'tool_call' && (
        <>
          Last step: <code className={styles.inlineCode}>{call.title}</code>
        </>
      )}
      {output !== '' && (
        <>
          , last output <code className={styles.inlineCode}>{output}</code>
        </>
      )}
      . {advice}
    </>
  );
}

function StateBanner({ job, now, quietAfterS, steps }: { job: JobView; now: number; quietAfterS: number; steps: readonly StepView[] }) {
  const status = displayStatus(job);
  const banner = (type: 'warning' | 'info' | 'danger', description: ReactNode, title?: ReactNode) => (
    <Banner
      className={styles.banner}
      type={type}
      fullMode={false}
      closeIcon={null}
      title={title}
      description={description}
    />
  );
  switch (status) {
    case 'asking': {
      const question = job.question;
      if (question === null) return null;
      const command = `qarig answer ${job.id} --question ${question.question} "..."`;
      const left = Math.max(0, Date.parse(question.expiresAt) - now);
      // Both texts are the agent's: plain text only.
      return banner(
        'warning',
        <>
          <p className={styles.question}>{question.untrustedText}</p>
          {question.untrustedTried !== null && <p className={styles.tried}>Tried: {question.untrustedTried}</p>}
          Whoever waits for the job was told. You can answer too:{' '}
          <Typography.Text copyable={{ content: command }} size="small">
            <code className={styles.inlineCode}>{command}</code>
          </Typography.Text>
        </>,
        `Question at ${formatClock(question.askedAt)} · without an answer the job ends in ${formatSpan(left)}`,
      );
    }
    case 'quiet':
      return banner(
        'warning',
        <QuietDetail job={job} steps={steps} />,
        `May be stuck: no new step for ${formatSpan(quietForMs(job, now, quietAfterS))}`,
      );
    case 'queued': {
      const rejection = job.lastRejection;
      const rejected =
        rejection === null
          ? ''
          : ` Last rejected by ${rejection.node} (${rejection.reason}${rejection.detail === null ? '' : `: ${rejection.detail}`}) at ${formatClock(rejection.at)}.`;
      return banner('info', `${waitingText(job.waitingFor)}. Starts automatically when a node can take it.${rejected}`);
    }
    case 'lost':
      // The hub gives a reason when it is not the node being offline: a restore, a
      // forgotten node.
      if (job.untrusted.error !== null) return banner('warning', job.untrusted.error, OUTCOME_LABEL.lost);
      return banner(
        'warning',
        job.nodeOutcome === null
          ? `${job.node ?? 'Its node'} stayed offline, so the hub ended the job as lost. How it really ended is unknown.`
          : `${job.node ?? 'Its node'} stayed offline, so the hub ended the job as lost. The node later reported: ${OUTCOME_LABEL[job.nodeOutcome] ?? job.nodeOutcome}.`,
      );
    case 'errored': {
      const label = job.outcome === null ? 'Errored' : (OUTCOME_LABEL[job.outcome] ?? job.outcome);
      // Agent error text is untrusted: plain text only.
      return banner('danger', job.untrusted.error ?? 'No error message was reported.', label);
    }
    default:
      return null;
  }
}

function ConclusionCard({ job, steps }: { job: JobView; steps: readonly StepView[] }) {
  const finished = job.state === 'finished';
  const live = latestMessage(steps);
  const markdown = finished ? (job.untrusted.finalMessage ?? live?.markdown ?? null) : (live?.markdown ?? job.untrusted.finalMessage);
  if (markdown !== null && markdown !== undefined) {
    return (
      <section className={styles.card} aria-labelledby="conclusion-heading">
        <header className={styles.cardHeader}>
          <h3 id="conclusion-heading" className={styles.sectionTitle}>
            {finished ? 'Final report' : 'Latest message'}
          </h3>
          <span className={styles.cardMeta}>
            {finished ? (
              <>
                Result <ResultLabel job={job} />
              </>
            ) : (
              <>
                {live === null ? '' : `${formatClockSeconds(live.step.nodeTime)} · `}the final report appears when the job
                finishes
              </>
            )}
          </span>
        </header>
        <Markdown source={markdown} />
        {finished && job.untrusted.finalMessageTruncated && (
          <Typography.Text type="tertiary" size="small">
            Shortened; the full text is in the log.
          </Typography.Text>
        )}
      </section>
    );
  }
  const status = displayStatus(job);
  return (
    <section className={`${styles.card} ${styles.emptyCard}`}>
      <Typography.Text type="tertiary">
        {status === 'stopped'
          ? 'Stopped before the agent wrote a report.'
          : status === 'queued'
            ? 'No report yet: the job has not started.'
            : finished
              ? 'The agent did not write a report.'
              : 'No report yet: the agent has not posted a message.'}
      </Typography.Text>
    </section>
  );
}

type DrawerHeaderProps = Pick<JobDrawerProps, 'task' | 'nodes' | 'now' | 'quietAfterS' | 'receivedAt' | 'onAction'> & {
  job: JobView;
};

function DrawerHeader({ job, task, nodes, now, quietAfterS, receivedAt, onAction }: DrawerHeaderProps) {
  const node = job.node === null ? undefined : nodes.get(job.node);
  const held = node?.resources.filter((r) => r.heldBy === job.id).map((r) => r.name) ?? [];
  const agent = [job.runtime, job.model].filter(Boolean).join(' · ');

  const facts: { key: string; value: ReactNode }[] = [
    { key: 'Task', value: task?.title ?? job.task },
    {
      key: 'Agent',
      value: (
        <span>
          {job.agent} <span className={styles.subtle}>· {agent}</span>
        </span>
      ),
    },
    {
      key: 'Node',
      value: (
        <span className={styles.nodeValue}>
          <NodeLabel name={job.node} />
          {job.targetNode !== null && job.targetNode !== job.node && (
            <span className={styles.subtle}>· only on {job.targetNode}</span>
          )}
          {held.length > 0 && <span className={styles.subtle}>· holds {held.join(', ')}</span>}
          {job.attempts > 1 && <span className={styles.subtle}>· attempt {job.attempts}</span>}
        </span>
      ),
    },
    ...(job.workingDirectory === null
      ? []
      : [
          {
            key: 'Directory',
            value: (
              <span>
                <code className={styles.inlineCode}>{job.workingDirectory}</code>
                {job.commit !== null && <span className={styles.subtle}> · {job.commit.slice(0, 10)}</span>}
              </span>
            ),
          },
        ]),
    ...(job.local === null
      ? []
      : [
          {
            key: 'Code',
            value: (
              <span title={job.local.changedFiles.join('\n') || undefined}>
                Not pushed: <code className={styles.inlineCode}>{versionText(job.local.base, job.local)}</code>
                <span className={styles.subtle}>
                  {job.local.branch !== null && ` · ${job.local.branch}`}
                  {job.local.unpushedCommits > 0 &&
                    ` · ${job.local.unpushedCommits} unpushed ${job.local.unpushedCommits === 1 ? 'commit' : 'commits'}`}
                </span>
              </span>
            ),
          },
        ]),
    ...(job.files.length === 0
      ? []
      : [{ key: 'Files', value: <span>{job.files.map((file) => file.name).join(', ')}</span> }]),
    ...(job.continues === null
      ? []
      : [
          {
            key: 'Continues',
            value: (
              <span>
                <a className={styles.link} href={jobHref(job.continues.job)}>#{job.continues.job}</a>
                <span className={styles.subtle}>
                  {job.continues.newSession ? ' · in a new session' : ' · its agent remembers it'}
                </span>
              </span>
            ),
          },
        ]),
    { key: 'Timing', value: <span className={styles.numeric}>{timing(job, now, receivedAt)}</span> },
  ];
  if (job.stop !== null) {
    facts.push({
      key: 'Stop',
      value: (
        <span>
          Requested by {stopRequester(job.stop.requestedBy)} at {formatClockSeconds(job.stop.requestedAt)}
          {job.stop.reason !== null && <span className={styles.subtle}> · {job.stop.reason}</span>}
        </span>
      ),
    });
  }

  return (
    <div className={styles.header}>
      <div className={styles.titleRow}>
        <StatusTag job={job} now={now} quietAfterS={quietAfterS} />
        <h2 className={styles.title}>{job.title}</h2>
        <span className={styles.jobId}>#{job.id}</span>
        <span className={styles.headerAction}>
          <JobActionButton job={job} onAction={onAction} withLabel />
        </span>
      </div>
      <Descriptions className={styles.facts} align="left" size="small" data={facts} />
    </div>
  );
}

export default function JobDrawer({
  api,
  visible,
  job,
  task,
  nodes,
  now,
  quietAfterS,
  receivedAt,
  steps,
  fullWidth,
  onClose,
  onAction,
}: JobDrawerProps) {
  const scrollRef = useRef<HTMLDivElement>(null);
  const checks = job?.checks ?? null;
  const report = useLoaded(
    job === null ? null : String(job.id),
    !visible || job === null || checks === null ? null : `${job.id} ${job.state} ${checks.revision}`,
    () => api.getJobReport(job?.id ?? 0),
  );
  const items = useMemo(() => buildLog(steps.steps), [steps.steps]);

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
          <DrawerHeader
            job={job}
            task={task}
            nodes={nodes}
            now={now}
            quietAfterS={quietAfterS}
            receivedAt={receivedAt}
            onAction={onAction}
          />
        )
      }
    >
      {job !== null && (
        <div ref={scrollRef} className={styles.scroll}>
          <StateBanner job={job} now={now} quietAfterS={quietAfterS} steps={steps.steps} />
          {checks !== null && <ChecksCard key={job.id} report={report.value} error={report.error} fileUrl={api.fileUrl} />}
          <ConclusionCard job={job} steps={steps.steps} />
          {job.tokens !== null && (
            <section className={styles.section} aria-labelledby="usage-heading">
              <h3 id="usage-heading" className={styles.sectionTitle}>
                Usage
              </h3>
              <UsageSummary tokens={job.tokens} model={job.model} usage={job.usage} />
            </section>
          )}
          <section className={styles.logSection} aria-labelledby="log-heading">
            <header className={styles.logHeader}>
              <h3 id="log-heading" className={styles.sectionTitle}>
                Log <span className={styles.count}>{items.length} steps</span>
                {job.attempts > 1 && <span className={styles.count}> · attempt {job.attempts}</span>}
              </h3>
              <Button size="small" theme="borderless" icon={<IconArrowDown />} onClick={jumpToLatest}>
                Jump to latest
              </Button>
            </header>
            {steps.error !== null && (
              <Banner className={styles.banner} type="danger" fullMode={false} closeIcon={null} description={`Could not load the steps: ${steps.error}`} />
            )}
            {steps.loading && steps.steps.length === 0 ? <Spin /> : <StepLog items={items} />}
          </section>
        </div>
      )}
    </SideSheet>
  );
}
