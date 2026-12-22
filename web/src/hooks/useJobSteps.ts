import { useEffect, useState } from 'react';
import type { BoardApi } from '../api/client';
import type { JobId, StepView } from '../api/types';
import { describe, type StepSubscription } from './useBoard';

/** Page size of `GET /api/v1/jobs/{job}/steps` (the API's maximum). */
const PAGE = 1_000;
/** The drawer shows at most this many pages of history. */
const MAX_PAGES = 20;

export interface JobSteps {
  steps: StepView[];
  loading: boolean;
  error: string | null;
}

/** Merges steps by sequence number (a step delivered twice is kept once), in order. */
export function merge(current: readonly StepView[], incoming: readonly StepView[]): StepView[] {
  const bySeq = new Map(current.map((step) => [step.seq, step]));
  for (const step of incoming) bySeq.set(step.seq, step);
  return [...bySeq.values()].sort((a, b) => a.seq - b.seq);
}

/** Where to continue fetching after `steps`: the highest sequence number, or `null`. */
export function lastSeq(steps: readonly StepView[]): number | null {
  return steps.reduce<number | null>((max, step) => (max === null || step.seq > max ? step.seq : max), null);
}

/**
 * The steps of a job's latest attempt: its history from the API plus the new steps the
 * event stream delivers while the job is focused. When the stream reconnects (or the hub
 * resends a snapshot because the board fell behind), the steps after the last one fetched
 * are fetched again: the hub does not resend steps that arrived meanwhile.
 */
export function useJobSteps(
  api: BoardApi,
  jobId: JobId | null,
  attempt: number,
  onStep: StepSubscription,
): JobSteps {
  const [state, setState] = useState<JobSteps>({ steps: [], loading: false, error: null });

  useEffect(() => {
    if (jobId === null || attempt === 0) {
      setState({ steps: [], loading: false, error: null });
      return undefined;
    }
    let cancelled = false;
    // The highest step fetched from the API: steps the stream delivered may lie beyond a
    // gap, so fetching continues from here, never from them.
    let fetched: number | null = null;
    let fetching: Promise<void> | null = null;
    let again = false;
    setState({ steps: [], loading: true, error: null });

    const add = (incoming: readonly StepView[]) => {
      setState((current) => ({ ...current, steps: merge(current.steps, incoming) }));
    };

    /** Fetches the steps after the last one fetched, page by page. */
    const catchUp = async (): Promise<void> => {
      let afterSeq = fetched;
      for (let page = 0; page < MAX_PAGES; page += 1) {
        const list = await api.getSteps(jobId, { attempt, afterSeq, limit: PAGE });
        if (cancelled) return;
        add(list.steps);
        const last = lastSeq(list.steps);
        if (last !== null && (fetched === null || last > fetched)) fetched = last;
        if (list.nextAfterSeq === null) break;
        afterSeq = list.nextAfterSeq;
      }
    };

    /** Runs `catchUp`, once more if a resync came in while it ran. */
    const fetchSteps = (): void => {
      if (fetching) {
        again = true;
        return;
      }
      fetching = (async () => {
        try {
          do {
            again = false;
            await catchUp();
          } while (again && !cancelled);
          if (!cancelled) setState((current) => ({ ...current, loading: false, error: null }));
        } catch (error) {
          if (!cancelled) setState((current) => ({ ...current, loading: false, error: describe(error) }));
        } finally {
          fetching = null;
        }
      })();
    };

    const unsubscribe = onStep(
      (step) => {
        if (cancelled || step.job !== jobId || step.attempt !== attempt) return;
        add([step]);
      },
      () => {
        if (!cancelled) fetchSteps();
      },
    );

    fetchSteps();

    return () => {
      cancelled = true;
      unsubscribe();
    };
  }, [api, jobId, attempt, onStep]);

  return state;
}
