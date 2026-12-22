import { Badge, Progress, Tag, Tooltip } from '@douyinfe/semi-ui-19';
import { IconLock, IconUnlock } from '@douyinfe/semi-icons';
import type { Job, Node, RateLimit } from '../types';
import { isQuiet } from '../lib/jobs';
import { formatAgo, formatClock } from '../lib/format';
import { jobHref } from '../lib/url';
import { NodeLabel } from './NodeLabel';
import styles from './NodesPanel.module.css';

interface NodesPanelProps {
  nodes: Node[];
  jobs: Job[];
  now: number;
  onOpenJob: (id: number) => void;
}

function quotaColor(percent: number): string {
  if (percent >= 90) return 'var(--semi-color-danger)';
  if (percent >= 75) return 'var(--semi-color-warning)';
  return 'var(--semi-color-primary)';
}

function Quota({ limit }: { limit: RateLimit }) {
  const window = limit.window === 'daily' ? 'daily window' : `${limit.window} window`;
  return (
    <div className={styles.quota}>
      <div className={styles.quotaText}>
        <span className={styles.quotaName}>
          {limit.provider} {window}
        </span>
        <span className={styles.quotaValue}>
          <strong>{limit.usedPercent}%</strong> · resets {formatClock(limit.resetsAt)}
        </span>
      </div>
      <Progress
        percent={limit.usedPercent}
        stroke={quotaColor(limit.usedPercent)}
        size="small"
        aria-label={`${limit.provider} ${window} ${limit.usedPercent}% used`}
        className={styles.quotaBar}
      />
    </div>
  );
}

function NodeItem({ node, jobs, now, onOpenJob }: { node: Node; jobs: Job[]; now: number; onOpenJob: (id: number) => void }) {
  const running = jobs.filter((job) => job.node === node.name && job.status === 'running');
  const quiet = running.filter((job) => isQuiet(job, now)).length;
  const seen = formatAgo(now - Date.parse(node.lastSeenAt));

  return (
    <li className={styles.node}>
      <div className={styles.head}>
        <Tooltip content={node.online ? `Online · heartbeat ${seen}` : `Offline · last seen ${seen}`}>
          <Badge dot type={node.online ? 'success' : 'tertiary'} className={styles.dot} />
        </Tooltip>
        <NodeLabel name={node.name} />
        {!node.online && (
          <Tag size="small" color="grey" type="light">
            offline
          </Tag>
        )}
        <span className={styles.load}>
          {quiet > 0 && <span className={styles.quiet}>{quiet} quiet · </span>}
          {running.length > 0 ? (
            <span>
              <strong>{running.length}</strong>/{node.maxParallel} running
            </span>
          ) : (
            <span className={styles.idle}>idle</span>
          )}
        </span>
      </div>
      <div className={styles.meta}>
        {node.os}
        {node.isLocal ? ' · this machine · used last' : ` · priority ${node.priority}`}
      </div>
      {node.resources.length > 0 && (
        <div className={styles.resources}>
          {node.resources.map((resource) =>
            resource.heldBy === null ? (
              <span key={resource.name} className={styles.resource}>
                <IconUnlock className={styles.resourceIcon} />
                {resource.name} · free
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
        <Quota key={`${limit.provider}-${limit.window}`} limit={limit} />
      ))}
    </li>
  );
}

export function NodesPanel({ nodes, jobs, now, onOpenJob }: NodesPanelProps) {
  const online = nodes.filter((node) => node.online).length;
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
          <NodeItem key={node.name} node={node} jobs={jobs} now={now} onOpenJob={onOpenJob} />
        ))}
      </ul>
    </section>
  );
}
