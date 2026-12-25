import type { ComponentProps, ReactNode } from 'react';
import type { Tag } from '@douyinfe/semi-ui-19';
import {
  IconAlertTriangle,
  IconClear,
  IconClock,
  IconHelpCircle,
  IconHourglassStroked,
  IconMinusCircleStroked,
  IconPlayCircle,
  IconTickCircle,
} from '@douyinfe/semi-icons';
import type { JobView, Verdict } from '../api/types';
import { displayStatus, shownVerdict, type DisplayStatus } from '../lib/jobs';

export type TagColor = NonNullable<ComponentProps<typeof Tag>['color']>;

export interface StateMeta {
  label: string;
  color: TagColor;
  icon: ReactNode;
  /** CSS colour for progress segments. */
  mark: string;
  /** CSS colour for standalone icons next to text. */
  ink: string;
}

/** GitLab-style status vocabulary with Feishu colour meaning: the status column (outcomes). */
export const STATUS_META: Record<DisplayStatus, StateMeta> = {
  queued: {
    label: 'Queued',
    color: 'grey',
    icon: <IconClock />,
    mark: 'var(--board-segment-empty)',
    ink: 'var(--semi-color-text-3)',
  },
  running: {
    label: 'Running',
    color: 'blue',
    icon: <IconPlayCircle />,
    mark: 'var(--semi-color-primary)',
    ink: 'var(--semi-color-primary)',
  },
  asking: { label: 'Question', color: 'orange', icon: <IconHelpCircle />, mark: 'var(--semi-color-warning)', ink: 'var(--semi-color-warning)' },
  quiet: {
    label: 'Quiet',
    color: 'orange',
    icon: <IconHourglassStroked />,
    mark: 'var(--semi-color-warning)',
    ink: 'var(--semi-color-warning)',
  },
  done: {
    label: 'Done',
    color: 'green',
    icon: <IconTickCircle />,
    mark: 'var(--semi-color-success)',
    ink: 'var(--semi-color-success)',
  },
  errored: {
    label: 'Errored',
    color: 'red',
    icon: <IconClear />,
    mark: 'var(--semi-color-danger)',
    ink: 'var(--semi-color-danger)',
  },
  stopped: {
    label: 'Stopped',
    color: 'grey',
    icon: <IconMinusCircleStroked />,
    mark: 'var(--semi-color-text-3)',
    ink: 'var(--semi-color-text-3)',
  },
  lost: {
    label: 'Lost',
    color: 'amber',
    icon: <IconHelpCircle />,
    mark: 'var(--semi-color-warning)',
    ink: 'var(--semi-color-warning)',
  },
};

/** The verdict column: the agent's own report. */
export const VERDICT_META: Record<Verdict, StateMeta> = {
  passed: {
    label: 'Passed',
    color: 'green',
    icon: <IconTickCircle />,
    mark: 'var(--semi-color-success)',
    ink: 'var(--semi-color-success)',
  },
  failed: {
    label: 'Failed',
    color: 'red',
    icon: <IconClear />,
    mark: 'var(--semi-color-danger)',
    ink: 'var(--semi-color-danger)',
  },
  blocked: {
    label: 'Blocked',
    color: 'orange',
    icon: <IconAlertTriangle />,
    mark: 'var(--semi-color-warning)',
    ink: 'var(--semi-color-warning)',
  },
};

/** A job's progress segment: the verdict once a finished job has one, otherwise its status. */
export function segmentMeta(job: JobView): StateMeta {
  const status = displayStatus(job);
  const verdict = shownVerdict(job);
  if (status === 'done' && verdict !== null) return VERDICT_META[verdict];
  return STATUS_META[status];
}
