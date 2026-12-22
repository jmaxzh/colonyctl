import { useEffect, useState } from 'react';
import type { BoardApi } from '../api/client';
import type { JobId, StepView } from '../api/types';
import { describe } from './useBoard';

/** Page size of `GET /api/v1/jobs/{job}/steps` (the API's maximum). */
const PAGE = 1_000;
/** The drawer shows at most this many pages of history. */
const MAX_PAGES = 20;

export interface JobSteps {
  steps: StepView[];
  loading: boolean;
  error: string | null;
}

function merge(current: readonly StepView[], incoming: readonly StepView[]): StepView[] {
  const bySeq = new Map(current.map((step) => [step.seq, step]));
  for (const step of incoming) bySeq.set(step.seq, step);
  return [...bySeq.values()].sort((a, b) => a.seq - b.seq);
}

/**
 * The steps of a job's latest attempt: its history from the API plus the new steps the
 * event stream delivers while the job is focused.
 */
export function useJobSteps(
  api: BoardApi,
  jobId: JobId | null,
  attempt: number,
  onStep: (listener: (step: StepView) => void) => () => void,
): JobSteps {
  const [state, setState] = useState<JobSteps>({ steps: [], loading: false, error: null });

  useEffect(() => {
    if (jobId === null || attempt === 0) {
      setState({ steps: [], loading: false, error: null });
      return undefined;
    }
    let cancelled = false;
    setState({ steps: [], loading: true, error: null });

    const unsubscribe = onStep((step) => {
      if (cancelled || step.job !== jobId || step.attempt !== attempt) return;
      setState((current) => ({ ...current, steps: merge(current.steps, [step]) }));
    });

    void (async () => {
      try {
        let afterSeq: number | null = null;
        for (let page = 0; page < MAX_PAGES; page += 1) {
          const list = await api.getSteps(jobId, { attempt, afterSeq, limit: PAGE });
          if (cancelled) return;
          setState((current) => ({ ...current, steps: merge(current.steps, list.steps) }));
          if (list.nextAfterSeq === null) break;
          afterSeq = list.nextAfterSeq;
        }
        if (!cancelled) setState((current) => ({ ...current, loading: false }));
      } catch (error) {
        if (!cancelled) setState((current) => ({ ...current, loading: false, error: describe(error) }));
      }
    })();

    return () => {
      cancelled = true;
      unsubscribe();
    };
  }, [api, jobId, attempt, onStep]);

  return state;
}
