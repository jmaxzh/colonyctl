import type { Activity } from '../lib/jobs';
import styles from './ActivityText.module.css';

/** The single "now doing" line. Agent-written text, shown as plain text only. */
export function ActivityText({ activity }: { activity: Activity }) {
  const toneClass =
    activity.tone === 'muted' ? styles.muted : activity.tone === 'danger' ? styles.danger : undefined;
  return (
    <span className={`${styles.line} ${toneClass ?? ''}`} title={activity.text}>
      {activity.text}
    </span>
  );
}
