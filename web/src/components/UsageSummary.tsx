import { Descriptions } from '@douyinfe/semi-ui-19';
import type { TokenCounts } from '../api/types';
import { formatExactNumber, formatTokens } from '../lib/format';
import styles from './UsageSummary.module.css';

function Tokens({ value }: { value: number }) {
  return <span title={`${formatExactNumber(value)} tokens`}>{formatTokens(value)}</span>;
}

/** A job's token use over all attempts (api.md §3.2). */
export function UsageSummary({ tokens, model }: { tokens: TokenCounts; model: string | null }) {
  const data = [
    { key: 'Input', value: <Tokens value={tokens.inputUncached} /> },
    { key: 'Cache read', value: <Tokens value={tokens.cacheRead} /> },
    { key: 'Cache write', value: <Tokens value={tokens.cacheWrite} /> },
    { key: 'Output', value: <Tokens value={tokens.output} /> },
    { key: 'Reasoning', value: tokens.reasoning === null ? '—' : <Tokens value={tokens.reasoning} /> },
    { key: 'Model', value: model ?? 'default' },
  ];
  return <Descriptions className={styles.usage} row size="small" data={data} />;
}
