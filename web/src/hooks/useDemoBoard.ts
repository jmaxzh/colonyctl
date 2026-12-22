import { useCallback, useEffect, useState } from 'react';
import { DEMO_NOW, demoSnapshot } from '../fixtures/demo';
import type { BoardSnapshot } from '../types';

const TICK_MS = 1_000;
/** How often the mock pretends to receive a fresh snapshot. */
const SYNC_EVERY_MS = 5_000;

export interface Board {
  snapshot: BoardSnapshot;
  /** Board clock in epoch ms. Starts at the fixture's time and advances in real time. */
  now: number;
  /** When the last snapshot arrived (epoch ms, board clock). */
  syncedAt: number;
  stopJob: (id: number) => void;
}

/**
 * Data source for the design mock: the static fixture plus a ticking clock.
 * The real app swaps this for a hook backed by the scheduler's API with the
 * same return shape.
 */
export function useDemoBoard(): Board {
  const [snapshot, setSnapshot] = useState<BoardSnapshot>(demoSnapshot);
  const [mountedAt] = useState(() => Date.now());
  const [now, setNow] = useState(() => Date.parse(DEMO_NOW));
  const [syncedAt, setSyncedAt] = useState(() => Date.parse(demoSnapshot.generatedAt));

  useEffect(() => {
    const epoch = Date.parse(DEMO_NOW);
    const tick = window.setInterval(() => setNow(epoch + (Date.now() - mountedAt)), TICK_MS);
    return () => window.clearInterval(tick);
  }, [mountedAt]);

  useEffect(() => {
    const epoch = Date.parse(DEMO_NOW);
    const sync = window.setInterval(() => setSyncedAt(epoch + (Date.now() - mountedAt)), SYNC_EVERY_MS);
    return () => window.clearInterval(sync);
  }, [mountedAt]);

  const stopJob = useCallback(
    (id: number) => {
      const stoppedAt = new Date(Date.parse(DEMO_NOW) + (Date.now() - mountedAt)).toISOString();
      setSnapshot((current) => ({
        ...current,
        jobs: current.jobs.map((job) =>
          job.id === id && job.status === 'running'
            ? {
                ...job,
                status: 'stopped',
                finishedAt: stoppedAt,
                lastEventAt: stoppedAt,
                stoppedBy: 'you',
                steps: [
                  ...job.steps,
                  { id: `${id}-stop`, at: stoppedAt, kind: 'lifecycle', text: 'Stopped by you · worktree kept' },
                ],
              }
            : job,
        ),
        nodes: current.nodes.map((node) => ({
          ...node,
          resources: node.resources.map((r) => (r.heldBy === id ? { ...r, heldBy: null } : r)),
        })),
      }));
    },
    [mountedAt],
  );

  return { snapshot, now, syncedAt, stopJob };
}
