import { describe, expect, it } from 'vitest';
import type { StepView } from '../api/types';
import { lastSeq, merge } from './useJobSteps';

function step(seq: number): StepView {
  return { seq } as StepView;
}

describe('job steps', () => {
  it('merges by sequence number and keeps the order', () => {
    const merged = merge([step(1), step(3)], [step(2), step(3), step(5)]);
    expect(merged.map((s) => s.seq)).toEqual([1, 2, 3, 5]);
  });

  it('continues after the highest step', () => {
    expect(lastSeq([])).toBeNull();
    expect(lastSeq([step(4), step(9), step(7)])).toBe(9);
  });
});
