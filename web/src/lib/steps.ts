import type { StepView } from '../api/types';

/** One line of the job log: a step, or a tool call shown together with its result. */
export type LogItem =
  | { kind: 'step'; key: string; step: StepView }
  | { kind: 'tool'; key: string; call: StepView | null; result: StepView | null };

/**
 * Pairs each `tool_call` with its `tool_result` (by `callId`) at the call's position;
 * a result without a call stands alone.
 */
export function buildLog(steps: readonly StepView[]): LogItem[] {
  const items: LogItem[] = [];
  const calls = new Map<string, Extract<LogItem, { kind: 'tool' }>>();
  for (const step of steps) {
    const payload = step.untrusted;
    const key = `${step.attempt}:${step.seq}`;
    if (payload.kind === 'tool_call') {
      const item: Extract<LogItem, { kind: 'tool' }> = { kind: 'tool', key, call: step, result: null };
      calls.set(payload.callId, item);
      items.push(item);
    } else if (payload.kind === 'tool_result') {
      const item = calls.get(payload.callId);
      if (item !== undefined) item.result = step;
      else items.push({ kind: 'tool', key, call: null, result: step });
    } else {
      items.push({ kind: 'step', key, step });
    }
  }
  return items;
}

/** The latest agent message of the steps, if any. */
export function latestMessage(steps: readonly StepView[]): { step: StepView; markdown: string } | null {
  for (let i = steps.length - 1; i >= 0; i -= 1) {
    const step = steps[i];
    if (step?.untrusted.kind === 'message') return { step, markdown: step.untrusted.markdown };
  }
  return null;
}
