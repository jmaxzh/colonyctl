import type { ReactNode } from 'react';
import { Button, Typography } from '@douyinfe/semi-ui-19';
import type { EarlierState } from '../hooks/useBoard';
import styles from './EarlierSection.module.css';

interface EarlierSectionProps {
  /** How many Earlier tasks the board holds. */
  count: number;
  state: EarlierState;
  onLoad: () => void;
  /** The Earlier tasks' table, if any. */
  children: ReactNode;
}

/** Tasks without unfinished jobs and without activity for 3 days: paged from `GET /api/v1/tasks` on request. */
export function EarlierSection({ count, state, onLoad, children }: EarlierSectionProps) {
  const more = !state.opened || state.nextBefore !== null;
  return (
    <section className={styles.section} aria-labelledby="earlier-heading">
      <header className={styles.header}>
        <h3 id="earlier-heading" className={styles.heading}>
          Earlier
        </h3>
        <span className={styles.summary}>
          {count > 0 ? `${count} tasks · no activity for 3 days` : 'Tasks with no activity for 3 days'}
        </span>
        {state.error !== null && (
          <Typography.Text type="danger" size="small">
            {state.error}
          </Typography.Text>
        )}
        {more && (
          <Button className={styles.load} size="small" theme="borderless" loading={state.loading} onClick={onLoad}>
            {state.opened ? 'Load more' : 'Show earlier tasks'}
          </Button>
        )}
      </header>
      {children}
    </section>
  );
}
