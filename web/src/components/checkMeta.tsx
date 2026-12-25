import type { ReactNode } from 'react';
import { IconAlertTriangle, IconClear, IconClock, IconMinusCircleStroked, IconTickCircle } from '@douyinfe/semi-icons';
import type { CheckState } from '../lib/checks';

export interface CheckMeta {
  label: string;
  icon: ReactNode;
  /** CSS colour of the icon. */
  ink: string;
}

export const CHECK_META: Record<CheckState, CheckMeta> = {
  passed: { label: 'passed', icon: <IconTickCircle />, ink: 'var(--semi-color-success)' },
  failed: { label: 'failed', icon: <IconClear />, ink: 'var(--semi-color-danger)' },
  failed_before: { label: 'failed before too', icon: <IconClear />, ink: 'var(--semi-color-text-3)' },
  blocked: { label: 'blocked', icon: <IconAlertTriangle />, ink: 'var(--semi-color-warning)' },
  not_tested: { label: 'not tested', icon: <IconMinusCircleStroked />, ink: 'var(--semi-color-text-3)' },
  none: { label: 'no result', icon: <IconClock />, ink: 'var(--semi-color-text-3)' },
};
