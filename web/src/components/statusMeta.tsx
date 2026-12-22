import type { ComponentProps, ReactNode } from 'react';
import type { Tag } from '@douyinfe/semi-ui-19';
import {
  IconAlertTriangle,
  IconClear,
  IconClock,
  IconHourglassStroked,
  IconMinusCircleStroked,
  IconPlayCircle,
  IconTickCircle,
} from '@douyinfe/semi-icons';
import type { DisplayState } from '../lib/jobs';
import type { Verdict } from '../types';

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

/** GitLab-style status vocabulary with Feishu colour meaning. */
export const STATE_META: Record<DisplayState, StateMeta> = {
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
  quiet: {
    label: 'Quiet',
    color: 'orange',
    icon: <IconHourglassStroked />,
    mark: 'var(--semi-color-warning)',
    ink: 'var(--semi-color-warning)',
  },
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
  stopped: {
    label: 'Stopped',
    color: 'grey',
    icon: <IconMinusCircleStroked />,
    mark: 'var(--semi-color-text-3)',
    ink: 'var(--semi-color-text-3)',
  },
};

export const VERDICT_META: Record<Verdict, StateMeta> = {
  passed: STATE_META.passed,
  failed: STATE_META.failed,
  blocked: STATE_META.blocked,
};
