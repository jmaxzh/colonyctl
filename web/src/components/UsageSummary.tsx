import { Descriptions, Typography } from '@douyinfe/semi-ui-19';
import type { JobUsage, TokenCounts } from '../api/types';
import { formatExactNumber, formatTokens } from '../lib/format';
import { usageNote } from '../lib/jobs';
import styles from './UsageSummary.module.css';

function Tokens({ value }: { value: number }) {
  return <span title={`${formatExactNumber(value)} tokens`}>{formatTokens(value)}</span>;
}

/**
 * A job's token use over all attempts (api.md §3.2), and a line saying where the latest
 * attempt's counts come from and whether they were reconciled.
 */
export function UsageSummary({ tokens, model, usage }: { tokens: TokenCounts; model: string | null; usage: JobUsage }) {
  const data = [
    { key: 'Input', value: <Tokens value={tokens.inputUncached} /> },
    { key: 'Cache read', value: <Tokens value={tokens.cacheRead} /> },
    { key: 'Cache write', value: <Tokens value={tokens.cacheWrite} /> },
    { key: 'Output', value: <Tokens value={tokens.output} /> },
    { key: 'Reasoning', value: tokens.reasoning === null ? '—' : <Tokens value={tokens.reasoning} /> },
    { key: 'Model', value: model ?? 'default' },
  ];
  const note = usageNote(usage);
  return (
    <>
      <Descriptions className={styles.usage} row size="small" data={data} />
      {note !== null && (
        <Typography.Text className={styles.note} type={note.mismatch ? 'warning' : 'tertiary'} size="small">
          {note.text}
        </Typography.Text>
      )}
    </>
  );
}
