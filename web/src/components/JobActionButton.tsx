import type { MouseEvent } from 'react';
import { Button, Popconfirm } from '@douyinfe/semi-ui-19';
import { IconClose, IconStop } from '@douyinfe/semi-icons';
import type { JobView } from '../api/types';
import { jobAction } from '../lib/jobs';
import styles from './JobActionButton.module.css';

export type JobAction = 'stop' | 'cancel';

interface JobActionButtonProps {
  job: JobView;
  onAction: (job: JobView, action: JobAction) => void;
  /** Show the word next to the icon (drawer header). */
  withLabel?: boolean;
}

const COPY: Record<JobAction, { title: string; content: (id: number) => string; ok: string; label: string }> = {
  stop: {
    title: 'Stop this job?',
    content: (id) => `#${id} is interrupted and its processes are ended. This cannot be undone.`,
    ok: 'Stop job',
    label: 'Stop',
  },
  cancel: {
    title: 'Cancel this queued job?',
    content: (id) => `#${id} finishes as stopped without running.`,
    ok: 'Cancel job',
    label: 'Cancel',
  },
};

// Keep clicks on the button from also opening the job drawer via the table row.
const stopPropagation = (event: MouseEvent) => event.stopPropagation();

/** Stop for placed and running jobs, cancel for queued ones, each after a confirmation (api.md §3.3). */
export function JobActionButton({ job, onAction, withLabel = false }: JobActionButtonProps) {
  const action = jobAction(job);
  if (action === null) return null;
  const copy = COPY[action];
  return (
    <span className={styles.wrap} onClick={stopPropagation}>
      <Popconfirm
        title={copy.title}
        content={copy.content(job.id)}
        okText={copy.ok}
        okType="danger"
        cancelText="Keep"
        position="bottomRight"
        onConfirm={() => onAction(job, action)}
      >
        <Button
          className={withLabel ? undefined : styles.iconButton}
          size="small"
          type={withLabel ? 'danger' : 'tertiary'}
          theme={withLabel ? 'light' : 'outline'}
          icon={action === 'stop' ? <IconStop /> : <IconClose />}
          aria-label={`${copy.label} job #${job.id}`}
          title={withLabel ? undefined : copy.label}
        >
          {withLabel ? copy.label : undefined}
        </Button>
      </Popconfirm>
    </span>
  );
}
