import { Tag, Tooltip } from '@douyinfe/semi-ui-19';
import type { JobView } from '../api/types';
import { displayStatus, OUTCOME_LABEL, quietForMs } from '../lib/jobs';
import { formatSpan } from '../lib/format';
import { STATUS_META } from './statusMeta';
import styles from './StatusTag.module.css';

interface StatusTagProps {
  job: JobView;
  now: number;
  quietAfterS: number;
}

function hint(job: JobView, now: number, quietAfterS: number): string | null {
  switch (displayStatus(job)) {
    case 'quiet':
      return `May be stuck: still running, but no new step for ${formatSpan(quietForMs(job, now, quietAfterS))}`;
    case 'errored':
      return job.outcome === null ? null : OUTCOME_LABEL[job.outcome] ?? job.outcome;
    case 'lost':
      return job.nodeOutcome === null
        ? 'Its node went offline; how the job ended is unknown'
        : `Its node went offline; it later reported ${(OUTCOME_LABEL[job.nodeOutcome] ?? job.nodeOutcome).toLowerCase()}`;
    case 'running':
      if (job.state === 'assigned') return 'Starting on its node';
      if (job.state === 'stopping') return 'Stopping';
      return null;
    default:
      return null;
  }
}

/** The status column: where a job is, or how it ended (its outcome). */
export function StatusTag({ job, now, quietAfterS }: StatusTagProps) {
  const status = displayStatus(job);
  const meta = STATUS_META[status];
  const label = status === 'quiet' ? `Quiet ${formatSpan(quietForMs(job, now, quietAfterS))}` : meta.label;
  const tag = (
    <Tag className={styles.tag} color={meta.color} type="light" prefixIcon={meta.icon}>
      {label}
    </Tag>
  );
  const text = hint(job, now, quietAfterS);
  if (text === null) return tag;
  return (
    <Tooltip content={text} position="topLeft">
      {tag}
    </Tooltip>
  );
}
