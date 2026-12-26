import { Badge, Progress, Tag, Tooltip } from '@douyinfe/semi-ui-19';
import { IconLock, IconUnlock } from '@douyinfe/semi-icons';
import type { JobId, JobView, NodeView, RateLimitSnapshot } from '../api/types';
import { nodeBadges, runtimeLabel, runtimeSummary } from '../lib/board';
import { displayStatus } from '../lib/jobs';
import { formatAgo, formatClock } from '../lib/format';
import { jobHref } from '../lib/url';
import { NodeLabel } from './NodeLabel';
import styles from './NodesPanel.module.css';

interface NodesPanelProps {
  nodes: readonly NodeView[];
  jobs: Iterable<JobView>;
  now: number;
  onOpenJob: (id: JobId) => void;
}

function quotaColor(percent: number): string {
  if (percent >= 90) return 'var(--semi-color-danger)';
  if (percent >= 75) return 'var(--semi-color-warning)';
  return 'var(--semi-color-primary)';
}

/** `300` → `5h window`, `1440` → `daily window`. */
function windowLabel(minutes: number | null): string {
  if (minutes === null) return 'quota';
  if (minutes === 1_440) return 'daily window';
  if (minutes === 10_080) return 'weekly window';
  if (minutes % 60 === 0) return `${minutes / 60}h window`;
  return `${minutes}m window`;
}

function Quota({ limit }: { limit: RateLimitSnapshot }) {
  if (limit.usedPercent === null) return null;
  const percent = Math.round(limit.usedPercent);
  const name = `${runtimeLabel(limit.runtime)} ${windowLabel(limit.windowMinutes)}`;
  return (
    <div className={styles.quota}>
      <div className={styles.quotaText}>
        <span className={styles.quotaName}>{name}</span>
        <span className={styles.quotaValue}>
          <strong>{percent}%</strong>
          {limit.resetsAt !== null && <> · resets {formatClock(limit.resetsAt)}</>}
        </span>
      </div>
      <Progress
        percent={percent}
        stroke={quotaColor(percent)}
        size="small"
        aria-label={`${name} ${percent}% used`}
        className={styles.quotaBar}
      />
    </div>
  );
}

function NodeItem({
  node,
  quiet,
  now,
  onOpenJob,
}: {
  node: NodeView;
  quiet: number;
  now: number;
  onOpenJob: (id: JobId) => void;
}) {
  const seen = node.lastSeenAt === null ? 'never' : formatAgo(now - Date.parse(node.lastSeenAt));

  return (
    <li className={styles.node}>
      <div className={styles.head}>
        <Tooltip content={node.online ? `Online · heartbeat ${seen}` : `Offline · last seen ${seen}`}>
          <Badge dot type={node.online ? 'success' : 'tertiary'} className={styles.dot} />
        </Tooltip>
        <NodeLabel name={node.name} />
        {nodeBadges(node, now).map(({ text, color, detail }) => {
          const tag = (
            <Tag key={text} size="small" color={color} type="light">
              {text}
            </Tag>
          );
          return detail === null ? (
            tag
          ) : (
            <Tooltip key={text} content={detail}>
              {tag}
            </Tooltip>
          );
        })}
        <span className={styles.load}>
          {quiet > 0 && <span className={styles.quiet}>{quiet} quiet · </span>}
          {node.running > 0 ? (
            <span>
              <strong>{node.running}</strong>/{node.maxParallel} running
            </span>
          ) : (
            <span className={styles.idle}>idle</span>
          )}
        </span>
      </div>
      <div className={styles.meta}>
        {node.os ?? node.platform ?? 'Unknown system'}
        {node.local ? ' · this machine · used last' : ` · priority ${node.priority}`}
      </div>
      {node.runtimes.some((runtime) => runtime.installed) && (
        <div className={styles.resources}>
          {node.runtimes
            .filter((runtime) => runtime.installed)
            .map((runtime) => (
              <span
                key={runtime.runtime}
                className={runtime.loggedIn === false ? styles.loggedOut : styles.resource}
              >
                {runtimeSummary(runtime)}
              </span>
            ))}
        </div>
      )}
      {node.resources.length > 0 && (
        <div className={styles.resources}>
          {node.resources.map((resource) =>
            resource.heldBy === null ? (
              <span key={resource.name} className={styles.resource}>
                <IconUnlock className={styles.resourceIcon} />
                {resource.name} · {resource.locked ? 'locked, somebody has to unlock it' : resource.state}
              </span>
            ) : (
              <span key={resource.name} className={`${styles.resource} ${styles.held}`}>
                <IconLock className={styles.resourceIcon} />
                {resource.name} · held by{' '}
                <a
                  href={jobHref(resource.heldBy)}
                  onClick={(event) => {
                    event.preventDefault();
                    if (resource.heldBy !== null) onOpenJob(resource.heldBy);
                  }}
                >
                  #{resource.heldBy}
                </a>
              </span>
            ),
          )}
        </div>
      )}
      {node.rateLimits.map((limit) => (
        <Quota key={`${limit.runtime}-${limit.limitId}`} limit={limit} />
      ))}
    </li>
  );
}

export function NodesPanel({ nodes, jobs, now, onOpenJob }: NodesPanelProps) {
  const online = nodes.filter((node) => node.online).length;
  const quietByNode = new Map<string, number>();
  for (const job of jobs) {
    if (job.node !== null && displayStatus(job) === 'quiet') {
      quietByNode.set(job.node, (quietByNode.get(job.node) ?? 0) + 1);
    }
  }
  return (
    <section className={styles.panel} aria-labelledby="nodes-heading">
      <header className={styles.panelHeader}>
        <h2 id="nodes-heading" className={styles.heading}>
          Nodes
        </h2>
        <span className={styles.summary}>
          {online}/{nodes.length} online
        </span>
      </header>
      <ul className={styles.list}>
        {nodes.map((node) => (
          <NodeItem
            key={node.name}
            node={node}
            quiet={quietByNode.get(node.name) ?? 0}
            now={now}
            onOpenJob={onOpenJob}
          />
        ))}
      </ul>
    </section>
  );
}
