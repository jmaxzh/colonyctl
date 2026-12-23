import { Tooltip } from '@douyinfe/semi-ui-19';
import type { JobView, TaskCounts } from '../api/types';
import { segmentMeta } from './statusMeta';
import styles from './JobSegments.module.css';

/**
 * One segment per listed job, coloured by verdict or status, so a failed or quiet job
 * is visible in the task header even when the group is collapsed. The count covers all
 * of the task's jobs. Semi's Progress has no segmented variant, hence this component.
 */
export function JobSegments({ jobs, counts }: { jobs: readonly JobView[]; counts: TaskCounts }) {
  const label = `${counts.finished} of ${counts.total} jobs finished`;
  return (
    <span className={styles.wrap}>
      <span className={styles.bar} role="img" aria-label={label}>
        {jobs.map((job) => {
          const meta = segmentMeta(job);
          return (
            <Tooltip key={job.id} content={`#${job.id} ${job.title} · ${meta.label}`}>
              <span className={styles.segment} style={{ backgroundColor: meta.mark }} />
            </Tooltip>
          );
        })}
      </span>
      <span className={styles.count}>
        {counts.finished}/{counts.total}
      </span>
    </span>
  );
}
