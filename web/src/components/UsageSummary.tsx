import { Descriptions } from '@douyinfe/semi-ui-19';
import type { Usage } from '../types';
import { formatExactNumber, formatTokens, formatUsd } from '../lib/format';
import styles from './UsageSummary.module.css';

function Tokens({ value }: { value: number }) {
  return <span title={`${formatExactNumber(value)} tokens`}>{formatTokens(value)}</span>;
}

export function UsageSummary({ usage }: { usage: Usage }) {
  const data = [
    { key: 'Input', value: <Tokens value={usage.inputTokens} /> },
    { key: 'Cached', value: <Tokens value={usage.cachedInputTokens} /> },
    { key: 'Output', value: <Tokens value={usage.outputTokens} /> },
    { key: 'Reasoning', value: <Tokens value={usage.reasoningTokens} /> },
    { key: 'Est. cost', value: usage.estCostUsd === null ? '—' : formatUsd(usage.estCostUsd) },
    { key: 'Model', value: usage.model ?? 'default' },
    { key: 'Effort', value: usage.effort ?? 'default' },
  ];
  return <Descriptions className={styles.usage} row size="small" data={data} />;
}
