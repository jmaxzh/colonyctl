import { Tooltip } from '@douyinfe/semi-ui-19';
import type { TaskSummary } from '../lib/jobs';
import { STATE_META } from './statusMeta';
import styles from './JobSegments.module.css';

/**
 * One segment per job, coloured by state, so a failed or quiet job is
 * visible in the task header even when the group is collapsed.
 * Semi's Progress has no segmented variant, hence this small component.
 */
export function JobSegments({ summary }: { summary: TaskSummary }) {
  const label = `${summary.finished} of ${summary.total} jobs finished`;
  return (
    <span className={styles.wrap}>
      <span className={styles.bar} role="img" aria-label={label}>
        {summary.states.map((job) => (
          <Tooltip key={job.id} content={`#${job.id} ${job.title} · ${STATE_META[job.state].label}`}>
            <span className={styles.segment} style={{ backgroundColor: STATE_META[job.state].mark }} />
          </Tooltip>
        ))}
      </span>
      <span className={styles.count}>
        {summary.finished}/{summary.total}
      </span>
    </span>
  );
}
