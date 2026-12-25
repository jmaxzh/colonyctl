import { useEffect, useState } from 'react';
import { describe } from './useBoard';

export interface Loaded<T> {
  value: T | null;
  error: string | null;
}

/**
 * What `load` returns, fetched again whenever `key` changes; `null` for `key` fetches nothing. The
 * last value stays while a new one is on its way, unless it is of another `subject`.
 */
export function useLoaded<T>(subject: string | null, key: string | null, load: () => Promise<T>): Loaded<T> {
  const [state, setState] = useState<Loaded<T> & { subject: string | null }>({ value: null, error: null, subject: null });
  useEffect(() => {
    if (key === null) return undefined;
    let cancelled = false;
    load().then(
      (value) => {
        if (!cancelled) setState({ value, error: null, subject });
      },
      (error: unknown) => {
        if (!cancelled) setState((current) => ({ value: current.subject === subject ? current.value : null, error: describe(error), subject }));
      },
    );
    return () => {
      cancelled = true;
    };
    // `load` is a new function on every render; `key` says when there is something new.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [key, subject]);
  return state.subject === subject ? state : { value: null, error: null };
}
