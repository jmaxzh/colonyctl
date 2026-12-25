import type { JobView } from '../api/types';
import { VERDICT_META } from './statusMeta';
import { VerdictLabel } from './VerdictLabel';
import styles from './VerdictLabel.module.css';

/** The result column: how many checks passed when the job has checks, otherwise its verdict. */
export function ResultLabel({ job }: { job: JobView }) {
  const checks = job.checks;
  if (checks === null) return <VerdictLabel verdict={job.verdict} />;
  if (job.state !== 'finished') {
    return (
      <span className={styles.verdict}>
        {checks.reported}/{checks.total} tested
      </span>
    );
  }
  const meta = checks.verdict === null ? null : VERDICT_META[checks.verdict];
  return (
    <span className={styles.verdict} title={checks.verdict ?? 'No verdict: the job did not complete'}>
      {meta !== null && (
        <span className={styles.icon} style={{ color: meta.ink }} aria-hidden>
          {meta.icon}
        </span>
      )}
      {checks.passed}/{checks.total} passed
    </span>
  );
}
