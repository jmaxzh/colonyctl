import { Tag, Tooltip } from '@douyinfe/semi-ui-19';
import type { DisplayState } from '../lib/jobs';
import { formatSpan } from '../lib/format';
import { STATE_META } from './statusMeta';
import styles from './StatusTag.module.css';

interface StatusTagProps {
  state: DisplayState;
  /** For `quiet`: how long since the last step. */
  quietMs?: number;
}

export function StatusTag({ state, quietMs = 0 }: StatusTagProps) {
  const meta = STATE_META[state];
  const label = state === 'quiet' ? `Quiet ${formatSpan(quietMs)}` : meta.label;
  const tag = (
    <Tag className={styles.tag} color={meta.color} type="light" prefixIcon={meta.icon}>
      {label}
    </Tag>
  );
  if (state !== 'quiet') return tag;
  return (
    <Tooltip content={`Still running, but no new step for ${formatSpan(quietMs)}`} position="topLeft">
      {tag}
    </Tooltip>
  );
}
