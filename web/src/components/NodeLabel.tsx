import { Avatar } from '@douyinfe/semi-ui-19';
import styles from './NodeLabel.module.css';

/** `win-laptop` → `WL`, `local` → `LO`. */
function initials(name: string): string {
  const parts = name.split(/[-_.\s]+/).filter(Boolean);
  const letters = parts.length > 1 ? parts.map((p) => p[0] ?? '').join('') : name.slice(0, 2);
  return letters.slice(0, 2).toUpperCase();
}

interface NodeLabelProps {
  name: string | null;
  /** Hide the name and show only the avatar. */
  compact?: boolean;
}

export function NodeLabel({ name, compact = false }: NodeLabelProps) {
  if (name === null) return <span className={styles.none}>—</span>;
  return (
    <span className={styles.label} title={compact ? name : undefined}>
      <Avatar className={styles.avatar} size="extra-extra-small" shape="square" alt={name}>
        {initials(name)}
      </Avatar>
      {!compact && <span className={styles.name}>{name}</span>}
    </span>
  );
}
