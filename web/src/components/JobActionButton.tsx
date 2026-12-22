import type { MouseEvent } from 'react';
import { Button, Popconfirm } from '@douyinfe/semi-ui-19';
import { IconStop } from '@douyinfe/semi-icons';
import styles from './StopJobButton.module.css';

interface StopJobButtonProps {
  jobId: number;
  onStop: (jobId: number) => void;
  /** Show the word "Stop" next to the icon (drawer header). */
  withLabel?: boolean;
}

// Keep clicks on the button from also opening the job drawer via the table row.
const stopPropagation = (event: MouseEvent) => event.stopPropagation();

export function StopJobButton({ jobId, onStop, withLabel = false }: StopJobButtonProps) {
  return (
    <span className={styles.wrap} onClick={stopPropagation}>
      <Popconfirm
        title="Stop this job?"
        content={`#${jobId} is interrupted now. Its worktree is kept.`}
        okText="Stop job"
        okType="danger"
        cancelText="Cancel"
        position="bottomRight"
        onConfirm={() => onStop(jobId)}
      >
        <Button
          className={withLabel ? undefined : styles.iconButton}
          size="small"
          type={withLabel ? 'danger' : 'tertiary'}
          theme={withLabel ? 'light' : 'outline'}
          icon={<IconStop />}
          aria-label={`Stop job #${jobId}`}
          title={withLabel ? undefined : 'Stop'}
        >
          {withLabel ? 'Stop' : undefined}
        </Button>
      </Popconfirm>
    </span>
  );
}
