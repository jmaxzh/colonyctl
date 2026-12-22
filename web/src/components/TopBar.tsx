import type { ReactNode } from 'react';
import { Badge, Button, Tooltip } from '@douyinfe/semi-ui-19';
import { IconMoonStroked, IconSunStroked } from '@douyinfe/semi-icons';
import type { BoardCounts } from '../lib/jobs';
import { formatAgo } from '../lib/format';
import type { ThemeMode } from '../hooks/useThemeMode';
import { STATE_META } from './statusMeta';
import styles from './TopBar.module.css';

/** Data older than this is shown as stale rather than live. */
const STALE_AFTER_MS = 15_000;

interface TopBarProps {
  counts: BoardCounts;
  syncedAgoMs: number;
  theme: ThemeMode;
  followsSystem: boolean;
  onToggleTheme: () => void;
}

interface CountProps {
  icon: ReactNode;
  ink: string;
  value: number;
  label: string;
  hint: string;
  /** Emphasise when non-zero: these need a look. */
  alert?: 'warning' | 'danger';
}

function Count({ icon, ink, value, label, hint, alert }: CountProps) {
  const active = value > 0;
  return (
    <Tooltip content={hint} position="bottom">
      <span
        className={styles.count}
        data-alert={active && alert ? alert : undefined}
        data-zero={active ? undefined : true}
        aria-label={`${value} ${label}`}
      >
        <span className={styles.countIcon} style={{ color: active ? ink : undefined }} aria-hidden>
          {icon}
        </span>
        <span className={styles.countValue}>{value}</span>
        <span className={styles.countLabel}>{label}</span>
      </span>
    </Tooltip>
  );
}

export function TopBar({ counts, syncedAgoMs, theme, followsSystem, onToggleTheme }: TopBarProps) {
  const stale = syncedAgoMs > STALE_AFTER_MS;
  const next = theme === 'dark' ? 'light' : 'dark';
  return (
    <header className={styles.bar}>
      <div className={styles.brand}>
        <span className={styles.name}>colonyctl</span>
        <span className={styles.live} aria-live="polite">
          <Badge dot type={stale ? 'warning' : 'success'} className={styles.liveDot} />
          <span className={styles.liveText}>
            {stale ? 'Reconnecting' : 'Live'}
            <span className={styles.liveAge}> · updated {formatAgo(syncedAgoMs)}</span>
          </span>
        </span>
      </div>
      <nav className={styles.counts} aria-label="Job counts">
        <Count
          icon={STATE_META.running.icon}
          ink={STATE_META.running.ink}
          value={counts.running}
          label="running"
          hint="Running and reporting steps"
        />
        <Count
          icon={STATE_META.quiet.icon}
          ink={STATE_META.quiet.ink}
          value={counts.quiet}
          label="stuck"
          alert="warning"
          hint="Running, but no new step for over 10 minutes"
        />
        <Count
          icon={STATE_META.queued.icon}
          ink={STATE_META.queued.ink}
          value={counts.queued}
          label="queued"
          hint="Waiting for a node or a locked resource"
        />
        <Count
          icon={STATE_META.failed.icon}
          ink={STATE_META.failed.ink}
          value={counts.failedToday}
          label="failed today"
          alert="danger"
          hint="Jobs that finished as failed since midnight"
        />
      </nav>
      <Tooltip
        content={`Switch to ${next} mode${followsSystem ? ' (now following the system)' : ''}`}
        position="bottomRight"
      >
        <Button
          className={styles.themeToggle}
          theme="borderless"
          type="tertiary"
          icon={theme === 'dark' ? <IconSunStroked /> : <IconMoonStroked />}
          aria-label={`Switch to ${next} mode`}
          onClick={onToggleTheme}
        />
      </Tooltip>
    </header>
  );
}
