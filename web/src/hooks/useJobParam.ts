import { useCallback, useEffect, useState } from 'react';

const PARAM = 'job';

function readJobId(): number | null {
  const raw = new URLSearchParams(window.location.search).get(PARAM);
  if (raw === null) return null;
  const id = Number.parseInt(raw.replace(/^#/, ''), 10);
  return Number.isFinite(id) ? id : null;
}

function writeJobId(id: number | null): void {
  const url = new URL(window.location.href);
  if (id === null) url.searchParams.delete(PARAM);
  else url.searchParams.set(PARAM, String(id));
  window.history.replaceState(window.history.state, '', url);
}

/** The job shown in the drawer, mirrored to `?job=<id>` so a job can be linked directly. */
export function useJobParam(): [number | null, (id: number) => void, () => void] {
  const [jobId, setJobId] = useState<number | null>(readJobId);

  useEffect(() => {
    const onPopState = () => setJobId(readJobId());
    window.addEventListener('popstate', onPopState);
    return () => window.removeEventListener('popstate', onPopState);
  }, []);

  const open = useCallback((id: number) => {
    writeJobId(id);
    setJobId(id);
  }, []);

  const close = useCallback(() => {
    writeJobId(null);
    setJobId(null);
  }, []);

  return [jobId, open, close];
}
