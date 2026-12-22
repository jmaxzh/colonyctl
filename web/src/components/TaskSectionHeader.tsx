import type { Task } from '../types';
import type { DisplayState, TaskSummary } from '../lib/jobs';
import { formatStarted } from '../lib/format';
import { JobSegments } from './JobSegments';
import { STATE_META } from './statusMeta';
import styles from './TaskSectionHeader.module.css';

/** States worth calling out in a task header, in order of urgency. */
const CALL_OUT: DisplayState[] = ['failed', 'quiet', 'blocked', 'running', 'queued'];

interface TaskSectionHeaderProps {
  task: Task;
  summary: TaskSummary;
  now: number;
}

export function TaskSectionHeader({ task, summary, now }: TaskSectionHeaderProps) {
  const callOuts = CALL_OUT.filter((state) => summary.counts[state] > 0);
  return (
    <div className={styles.header}>
      <div className={styles.main}>
        <span className={styles.title} title={task.title}>
          {task.title}
        </span>
        <span className={styles.meta}>
          {task.orchestrator.label} · started {formatStarted(task.startedAt, now)}
        </span>
      </div>
      <div className={styles.side}>
        {callOuts.length > 0 && (
          <span className={styles.counts}>
            {callOuts.map((state) => (
              <span key={state} className={styles.count} data-state={state}>
                <span className={styles.countIcon} style={{ color: STATE_META[state].ink }} aria-hidden>
                  {STATE_META[state].icon}
                </span>
                {summary.counts[state]} {STATE_META[state].label.toLowerCase()}
              </span>
            ))}
          </span>
        )}
        <JobSegments summary={summary} />
      </div>
    </div>
  );
}
