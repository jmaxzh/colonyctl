import { useState, type ComponentProps, type ReactNode } from 'react';
import { Button, Collapsible, Tag, Timeline, Typography } from '@douyinfe/semi-ui-19';
import {
  IconAlertCircle,
  IconBulb,
  IconComment,
  IconFile,
  IconHistogram,
  IconInfoCircle,
  IconTerminal,
} from '@douyinfe/semi-icons';
import type { Step } from '../types';
import { formatClockSeconds, formatDuration, formatTokens, formatUsd, lineCount } from '../lib/format';
import { Markdown } from './Markdown';
import styles from './StepLog.module.css';

type ItemType = NonNullable<ComponentProps<typeof Timeline.Item>['type']>;

const PREVIEW_LINES = 3;
const LINE_HEIGHT = 18;
const OUTPUT_PADDING_TOP = 6;

function CommandOutput({ output, live }: { output: string; live: boolean }) {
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

function ExitBadge({ exitCode }: { exitCode: number | null }) {
  if (exitCode === null) {
    return (
      <Tag size="small" color="blue" type="light">
        running
      </Tag>
    );
  }
  return (
    <Tag size="small" color={exitCode === 0 ? 'green' : 'red'} type="light">
      exit {exitCode}
    </Tag>
  );
}

const CHANGE_VERB = { added: 'Added', modified: 'Modified', deleted: 'Deleted' } as const;

function StepBody({ step, isLast }: { step: Step; isLast: boolean }): ReactNode {
  switch (step.kind) {
    case 'lifecycle':
      return <span className={styles.muted}>{step.text}</span>;
    case 'thinking':
      return (
        <Typography.Paragraph
          className={styles.thinking}
          ellipsis={{ rows: 2, expandable: true, collapsible: true, expandText: 'more', collapseText: 'less' }}
        >
          {step.text}
        </Typography.Paragraph>
      );
    case 'message':
      return (
        <div className={styles.message}>
          <Markdown source={step.markdown} />
        </div>
      );
    case 'command': {
      const live = step.exitCode === null && isLast;
      return (
        <div className={styles.command}>
          <div className={styles.commandHead}>
            <code className={styles.commandText}>
              <span className={styles.prompt} aria-hidden>
                $
              </span>
              {step.command}
            </code>
            <span className={styles.commandMeta}>
              {step.durationMs !== null && <span className={styles.duration}>{formatDuration(step.durationMs)}</span>}
              <ExitBadge exitCode={step.exitCode} />
            </span>
          </div>
          <CommandOutput output={step.output} live={live} />
        </div>
      );
    }
    case 'fileChange':
      return (
        <span className={styles.fileChange}>
          <span className={styles.muted}>{CHANGE_VERB[step.change]}</span>
          <code className={styles.path}>{step.path}</code>
          <span className={styles.additions}>+{step.additions}</span>
          <span className={styles.deletions}>−{step.deletions}</span>
        </span>
      );
    case 'usage': {
      const u = step.usage;
      const cost = u.estCostUsd === null ? '' : ` · ${formatUsd(u.estCostUsd)}`;
      return (
        <span className={styles.muted}>
          Usage so far: {formatTokens(u.inputTokens)} input ({formatTokens(u.cachedInputTokens)} cached) ·{' '}
          {formatTokens(u.outputTokens)} output{cost}
        </span>
      );
    }
    case 'error':
      return <span className={styles.error}>{step.text}</span>;
  }
}

function stepIcon(step: Step): { dot: ReactNode; type: ItemType } {
  switch (step.kind) {
    case 'lifecycle':
      return { dot: <IconInfoCircle />, type: 'default' };
    case 'thinking':
      return { dot: <IconBulb />, type: 'default' };
    case 'message':
      return { dot: <IconComment />, type: 'ongoing' };
    case 'command':
      return {
        dot: <IconTerminal />,
        type: step.exitCode === null ? 'ongoing' : step.exitCode === 0 ? 'default' : 'error',
      };
    case 'fileChange':
      return { dot: <IconFile />, type: 'default' };
    case 'usage':
      return { dot: <IconHistogram />, type: 'default' };
    case 'error':
      return { dot: <IconAlertCircle />, type: 'error' };
  }
}

/** Job log in GitLab's spirit: one line per step, oldest first, newest at the bottom. */
export function StepLog({ steps }: { steps: Step[] }) {
  return (
    <Timeline className={styles.log}>
      {steps.map((step, index) => {
        const { dot, type } = stepIcon(step);
        return (
          <Timeline.Item
            key={step.id}
            dot={dot}
            type={type}
            className={`${styles.item} ${step.kind === 'error' ? styles.errorItem : ''}`}
          >
            <time className={styles.time} dateTime={step.at}>
              {formatClockSeconds(step.at)}
            </time>
            <StepBody step={step} isLast={index === steps.length - 1} />
          </Timeline.Item>
        );
      })}
    </Timeline>
  );
}
