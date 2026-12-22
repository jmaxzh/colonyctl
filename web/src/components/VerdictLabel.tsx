import type { Verdict } from '../types';
import { VERDICT_META } from './statusMeta';
import styles from './VerdictLabel.module.css';

export function VerdictLabel({ verdict }: { verdict: Verdict | null }) {
  if (verdict === null) {
    return (
      <span className={styles.none} aria-label="No verdict yet">
        —
      </span>
    );
  }
  const meta = VERDICT_META[verdict];
  return (
    <span className={styles.verdict}>
      <span className={styles.icon} style={{ color: meta.ink }} aria-hidden>
        {meta.icon}
      </span>
      {verdict}
    </span>
  );
}
