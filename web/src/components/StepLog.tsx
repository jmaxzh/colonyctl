import { useLayoutEffect, useRef, useState, type ComponentProps, type ReactNode } from 'react';
import { Button, Collapsible, Tag, Timeline } from '@douyinfe/semi-ui-19';
import {
  IconAlertCircle,
  IconBulb,
  IconChecklistStroked,
  IconComment,
  IconFile,
  IconHistogram,
  IconInfoCircle,
  IconTerminal,
  IconWrench,
} from '@douyinfe/semi-icons';
import type { StepPayload, StepView } from '../api/types';
import { formatClockSeconds, formatDuration, formatTokens, lineCount } from '../lib/format';
import type { LogItem } from '../lib/steps';
import { Markdown } from './Markdown';
import styles from './StepLog.module.css';

type ItemType = NonNullable<ComponentProps<typeof Timeline.Item>['type']>;
type Payload<K extends StepPayload['kind']> = Extract<StepPayload, { kind: K }>;

const PREVIEW_LINES = 3;
const LINE_HEIGHT = 18;
const OUTPUT_PADDING_TOP = 6;

function ToolOutput({ output, live }: { output: string; live: boolean }) {
  const lines = lineCount(output);
  const collapsible = lines > PREVIEW_LINES;
  // The command in progress stays open: it is what the agent is doing right now.
  const [open, setOpen] = useState(live);
  if (lines === 0) return null;
  return (
    <div className={styles.output}>
      <Collapsible
        isOpen={open || !collapsible}
        collapseHeight={OUTPUT_PADDING_TOP + PREVIEW_LINES * LINE_HEIGHT}
        keepDOM
      >
        <pre className={styles.pre}>
          {output}
          {live && <span className={styles.cursor} aria-label="output continues" />}
        </pre>
      </Collapsible>
      {collapsible && (
        <Button
          className={styles.toggle}
          size="small"
          theme="borderless"
          type="tertiary"
          onClick={() => setOpen((value) => !value)}
          aria-expanded={open}
        >
          {open ? 'Collapse output' : `Show all ${lines} lines`}
        </Button>
      )}
    </div>
  );
}

function ToolBadge({ status, exitCode }: { status: Payload<'tool_call'>['status']; exitCode: number | null }) {
  if (exitCode !== null) {
    return (
      <Tag size="small" color={exitCode === 0 ? 'green' : 'red'} type="light">
        exit {exitCode}
      </Tag>
    );
  }
  switch (status) {
    case 'pending':
    case 'in_progress':
      return (
        <Tag size="small" color="blue" type="light">
          running
        </Tag>
      );
    case 'completed':
      return (
        <Tag size="small" color="green" type="light">
          done
        </Tag>
      );
    case 'failed':
      return (
        <Tag size="small" color="red" type="light">
          failed
        </Tag>
      );
    default:
      return null;
  }
}

const CHANGE_VERB = { added: 'Added', modified: 'Modified', deleted: 'Deleted', renamed: 'Renamed' } as const;

function ToolBody({ item, isLast }: { item: Extract<LogItem, { kind: 'tool' }>; isLast: boolean }) {
  const call = item.call?.untrusted.kind === 'tool_call' ? item.call.untrusted : null;
  const result = item.result?.untrusted.kind === 'tool_result' ? item.result.untrusted : null;
  const status = result?.status ?? call?.status ?? 'completed';
  const live = isLast && (status === 'in_progress' || status === 'pending');
  const command = call === null || call.toolKind === 'command';
  const title = call?.title ?? 'Tool result';
  return (
    <div className={styles.command}>
      <div className={styles.commandHead}>
        {command ? (
          <code className={styles.commandText}>
            <span className={styles.prompt} aria-hidden>
              $
            </span>
            {title}
          </code>
        ) : (
          <span className={styles.toolTitle}>
            {call?.mcpServer !== null && call?.mcpServer !== undefined && (
              <span className={styles.muted}>{call.mcpServer} · </span>
            )}
            {title}
          </span>
        )}
        <span className={styles.commandMeta}>
          {result?.durationMs !== null && result?.durationMs !== undefined && (
            <span className={styles.duration}>{formatDuration(result.durationMs)}</span>
          )}
          <ToolBadge status={status} exitCode={result?.exitCode ?? null} />
        </span>
      </div>
      {result !== null && <ToolOutput output={result.output} live={live} />}
    </div>
  );
}

/**
 * A thinking step, cut to two lines with a "more" toggle. The cut is plain CSS (line
 * clamp) and the overflow check reads layout only: Semi's JS ellipsis copies styles
 * with `setAttribute('style', ...)`, which the board's CSP blocks, so it measured the
 * text unstyled and cut it in the wrong place.
 */
function ThinkingText({ text }: { text: string }) {
  const ref = useRef<HTMLDivElement>(null);
  const [expanded, setExpanded] = useState(false);
  const [overflows, setOverflows] = useState(false);
  useLayoutEffect(() => {
    const element = ref.current;
    if (element === null || expanded) return undefined;
    const measure = () => setOverflows(element.scrollHeight > element.clientHeight + 1);
    measure();
    if (typeof ResizeObserver === 'undefined') return undefined;
    const observer = new ResizeObserver(measure);
    observer.observe(element);
    return () => observer.disconnect();
  }, [text, expanded]);
  return (
    <div className={styles.thinking}>
      <div ref={ref} className={expanded ? undefined : styles.clamped}>
        {text}
      </div>
      {(overflows || expanded) && (
        <button type="button" className={styles.toggle} onClick={() => setExpanded((value) => !value)}>
          {expanded ? 'less' : 'more'}
        </button>
      )}
    </div>
  );
}

function StepBody({ step }: { step: StepView }): ReactNode {
  const payload = step.untrusted;
  switch (payload.kind) {
    case 'lifecycle':
      return <span className={styles.muted}>{payload.text ?? payload.event}</span>;
    case 'thinking':
      return <ThinkingText text={payload.text} />;
    case 'message':
      return (
        <div className={styles.message}>
          <Markdown source={payload.markdown} />
        </div>
      );
    case 'file_change':
      return (
        <span className={styles.fileChange}>
          <span className={styles.muted}>{CHANGE_VERB[payload.change] ?? payload.change}</span>
          {payload.previousPath !== null && <code className={styles.path}>{payload.previousPath} →</code>}
          <code className={styles.path}>{payload.path}</code>
          {payload.additions !== null && <span className={styles.additions}>+{payload.additions}</span>}
          {payload.deletions !== null && <span className={styles.deletions}>−{payload.deletions}</span>}
        </span>
      );
    case 'plan':
      return (
        <ul className={styles.plan}>
          {payload.entries.map((entry, index) => (
            <li key={index} data-status={entry.status}>
              {entry.content}
            </li>
          ))}
        </ul>
      );
    case 'usage': {
      const t = payload.tokens;
      return (
        <span className={styles.muted}>
          Usage so far: {formatTokens(t.inputUncached + t.cacheRead)} input ({formatTokens(t.cacheRead)} cached) ·{' '}
          {formatTokens(t.output)} output
        </span>
      );
    }
    case 'error':
      return (
        <span className={styles.error}>
          {payload.message}
          {payload.code !== null && <span className={styles.muted}> · {payload.code}</span>}
        </span>
      );
    default:
      // tool_call and tool_result are shown as pairs; unknown kinds of later versions are skipped.
      return null;
  }
}

function stepIcon(item: LogItem): { dot: ReactNode; type: ItemType } {
  if (item.kind === 'tool') {
    const call = item.call?.untrusted.kind === 'tool_call' ? item.call.untrusted : null;
    const result = item.result?.untrusted.kind === 'tool_result' ? item.result.untrusted : null;
    const status = result?.status ?? call?.status;
    const type: ItemType =
      status === 'failed' || (result?.exitCode ?? 0) !== 0
        ? 'error'
        : status === 'in_progress' || status === 'pending'
          ? 'ongoing'
          : 'default';
    const dot = call === null || call.toolKind === 'command' ? <IconTerminal /> : <IconWrench />;
    return { dot, type };
  }
  switch (item.step.untrusted.kind) {
    case 'thinking':
      return { dot: <IconBulb />, type: 'default' };
    case 'message':
      return { dot: <IconComment />, type: 'ongoing' };
    case 'file_change':
      return { dot: <IconFile />, type: 'default' };
    case 'plan':
      return { dot: <IconChecklistStroked />, type: 'default' };
    case 'usage':
      return { dot: <IconHistogram />, type: 'default' };
    case 'error':
      return { dot: <IconAlertCircle />, type: 'error' };
    default:
      return { dot: <IconInfoCircle />, type: 'default' };
  }
}

/** Job log in GitLab's spirit: one line per step, oldest first, newest at the bottom. All of it is agent output. */
export function StepLog({ items }: { items: readonly LogItem[] }) {
  return (
    <Timeline className={styles.log}>
      {items.map((item, index) => {
        const { dot, type } = stepIcon(item);
        const first = item.kind === 'tool' ? (item.call ?? item.result) : item.step;
        if (first === null) return null;
        const isError = item.kind === 'step' && item.step.untrusted.kind === 'error';
        return (
          <Timeline.Item
            key={item.key}
            dot={dot}
            type={type}
            className={`${styles.item} ${isError ? styles.errorItem : ''}`}
          >
            <time className={styles.time} dateTime={first.nodeTime}>
              {formatClockSeconds(first.nodeTime)}
            </time>
            {item.kind === 'tool' ? (
              <ToolBody item={item} isLast={index === items.length - 1} />
            ) : (
              <StepBody step={item.step} />
            )}
            {(item.kind === 'step' ? item.step.truncated : (item.result?.truncated ?? item.call?.truncated)) && (
              <span className={styles.muted}> (cut)</span>
            )}
          </Timeline.Item>
        );
      })}
    </Timeline>
  );
}
