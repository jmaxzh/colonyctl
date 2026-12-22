import type { Activity } from '../lib/jobs';
import styles from './ActivityText.module.css';

/** The single "now doing" line: commands in mono with a prompt, everything else as text. */
export function ActivityText({ activity }: { activity: Activity }) {
  const toneClass =
    activity.tone === 'muted' ? styles.muted : activity.tone === 'danger' ? styles.danger : undefined;
  if (activity.kind === 'command') {
    return (
      <span className={`${styles.line} ${styles.command}`} title={activity.text}>
        <span className={styles.prompt} aria-hidden>
          $
        </span>
        {activity.text}
      </span>
    );
  }
  return (
    <span className={`${styles.line} ${toneClass ?? ''}`} title={activity.text}>
      {activity.text}
    </span>
  );
}
