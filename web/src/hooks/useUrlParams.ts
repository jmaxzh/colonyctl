import { useCallback, useEffect, useState } from 'react';
import type { JobId, TaskId } from '../api/types';

/** The board's deep links: `?job=<id>` opens a job, `?task=<id>` (legacy: `?s=<session>`) shows a task. */
export interface UrlParams {
  job: JobId | null;
  task: TaskId | null;
  /** The legacy `?s=<session>` link: the dispatching session whose latest task to show. */
  session: string | null;
}

export function parseJobId(raw: string | null): JobId | null {
  if (raw === null) return null;
  const text = raw.trim().replace(/^#/, '');
  if (!/^\d+$/.test(text)) return null;
  const id = Number(text);
  return Number.isSafeInteger(id) ? id : null;
}

export function readUrlParams(search: string): UrlParams {
  const params = new URLSearchParams(search);
  const task = params.get('task');
  const session = params.get('s');
  return {
    job: parseJobId(params.get('job')),
    task: task === null || task === '' ? null : task,
    session: session === null || session === '' ? null : session,
  };
}

function write(changes: Partial<Record<'job' | 'task' | 's', string | null>>): void {
  const url = new URL(window.location.href);
  for (const [key, value] of Object.entries(changes)) {
    if (value === null || value === undefined) url.searchParams.delete(key);
    else url.searchParams.set(key, value);
  }
  window.history.replaceState(window.history.state, '', url);
}

/** The deep-link parameters, kept in sync with the address bar (other parameters such as `theme` stay). */
export function useUrlParams(): {
  params: UrlParams;
  openJob: (id: JobId) => void;
  closeJob: () => void;
  setTask: (id: TaskId | null) => void;
} {
  const [params, setParams] = useState<UrlParams>(() => readUrlParams(window.location.search));

  useEffect(() => {
    const onPopState = () => setParams(readUrlParams(window.location.search));
    window.addEventListener('popstate', onPopState);
    return () => window.removeEventListener('popstate', onPopState);
  }, []);

  const openJob = useCallback((id: JobId) => {
    write({ job: String(id) });
    setParams((current) => ({ ...current, job: id }));
  }, []);

  const closeJob = useCallback(() => {
    write({ job: null });
    setParams((current) => ({ ...current, job: null }));
  }, []);

  // A resolved `?s=` link becomes a `?task=` link.
  const setTask = useCallback((id: TaskId | null) => {
    write({ task: id, s: null });
    setParams((current) => ({ ...current, task: id, session: null }));
  }, []);

  return { params, openJob, closeJob, setTask };
}
