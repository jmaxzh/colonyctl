import { ApiRequestError, queryString, type BoardApi, type StreamHandlers, type StreamOptions } from './client';
import { parseBoardEvent, SseParser } from './sse';
import type {
  ApiError,
  BoardSnapshot,
  JobActionResponse,
  JobId,
  JobList,
  JobReport,
  JobView,
  ListJobsQuery,
  ListTasksQuery,
  StepList,
  StepsQuery,
  StopRequest,
  TaskId,
  TaskList,
  TaskReport,
  TaskView,
} from './types';

/** Reconnect delays after a dropped stream; the last one repeats. */
const RECONNECT_DELAYS_MS = [1_000, 2_000, 5_000, 10_000, 15_000];
/** How often to try again while the hub wants a login. */
const UNAUTHORIZED_RETRY_MS = 5_000;
/** The hub sends a comment every 15 s; a stream silent for this long is treated as dead. */
const STREAM_IDLE_MS = 45_000;

async function readError(response: Response): Promise<ApiRequestError> {
  let body: ApiError | null = null;
  try {
    const value: unknown = await response.json();
    if (typeof value === 'object' && value !== null && 'code' in value && 'message' in value) {
      body = value as ApiError;
    }
  } catch {
    // Not JSON: keep the status only.
  }
  return new ApiRequestError(response.status, body, `${response.status} ${response.statusText}`.trim());
}

async function request<T>(path: string, init: RequestInit = {}): Promise<T> {
  const headers: Record<string, string> = { Accept: 'application/json' };
  if (init.body !== undefined) headers['Content-Type'] = 'application/json';
  // The `qarig_board` cookie authenticates the board; the browser adds `Origin` to
  // POSTs, which the hub requires for state changes made with the cookie (api.md §2).
  const response = await fetch(path, { credentials: 'same-origin', cache: 'no-store', ...init, headers });
  if (!response.ok) throw await readError(response);
  return (await response.json()) as T;
}

/** The board's stop and cancel requests; the hub records them as `board` (api.md §3.3). */
const BOARD_STOP: StopRequest = { reason: null, by: null };

function post<T>(path: string, body: unknown): Promise<T> {
  return request<T>(path, { method: 'POST', body: JSON.stringify(body) });
}

/** Reads one event stream response until it ends, fails, is aborted or goes silent. */
async function readStream(
  body: ReadableStream<Uint8Array>,
  controller: AbortController,
  onMessage: (event: string, data: string, id: string | null) => void,
): Promise<void> {
  const reader = body.getReader();
  const decoder = new TextDecoder();
  const parser = new SseParser();
  let idle = window.setTimeout(() => controller.abort(), STREAM_IDLE_MS);
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) return;
      window.clearTimeout(idle);
      idle = window.setTimeout(() => controller.abort(), STREAM_IDLE_MS);
      for (const message of parser.push(decoder.decode(value, { stream: true }))) {
        onMessage(message.event, message.data, message.id);
      }
    }
  } finally {
    window.clearTimeout(idle);
    reader.releaseLock();
  }
}

function subscribe(options: StreamOptions, handlers: StreamHandlers): () => void {
  let stopped = false;
  let controller: AbortController | null = null;
  let wake: (() => void) | null = null;
  let timer = 0;
  let lastEventId: string | null = null;

  const sleep = (ms: number) =>
    new Promise<void>((resolve) => {
      wake = resolve;
      timer = window.setTimeout(resolve, ms);
    });

  const url = `/api/v1/events${queryString({ job: options.job })}`;

  const run = async () => {
    let failures = 0;
    let everConnected = false;
    while (!stopped) {
      controller = new AbortController();
      let delay: number;
      try {
        const headers: Record<string, string> = { Accept: 'text/event-stream' };
        if (lastEventId !== null) headers['Last-Event-ID'] = lastEventId;
        const response = await fetch(url, {
          credentials: 'same-origin',
          cache: 'no-store',
          headers,
          signal: controller.signal,
        });
        if (response.status === 401) {
          handlers.onStatus('unauthorized');
          delay = UNAUTHORIZED_RETRY_MS;
        } else if (!response.ok || response.body === null) {
          throw new Error(`event stream: HTTP ${response.status}`);
        } else {
          handlers.onStatus('live');
          everConnected = true;
          failures = 0;
          await readStream(response.body, controller, (event, data, id) => {
            if (id !== null) lastEventId = id;
            const parsed = parseBoardEvent({ event, data, id });
            if (parsed !== null) handlers.onEvent(parsed);
          });
          delay = RECONNECT_DELAYS_MS[0] ?? 1_000;
          if (!stopped) handlers.onStatus('reconnecting');
        }
      } catch {
        if (stopped) return;
        delay = RECONNECT_DELAYS_MS[Math.min(failures, RECONNECT_DELAYS_MS.length - 1)] ?? 15_000;
        failures += 1;
        handlers.onStatus(everConnected ? 'reconnecting' : 'connecting');
      }
      if (stopped) return;
      await sleep(delay);
    }
  };

  handlers.onStatus('connecting');
  void run();

  return () => {
    stopped = true;
    controller?.abort();
    window.clearTimeout(timer);
    wake?.();
  };
}

/** The real API on the hub the board was served from. */
export const httpApi: BoardApi = {
  mode: 'hub',
  now: () => Date.now(),
  getBoard: () => request<BoardSnapshot>('/api/v1/board'),
  subscribe,
  getJob: (id: JobId) => request<JobView>(`/api/v1/jobs/${id}`),
  getSteps: (id: JobId, query: Partial<StepsQuery>) =>
    request<StepList>(`/api/v1/jobs/${id}/steps${queryString(query)}`),
  getTask: (id: TaskId) => request<TaskView>(`/api/v1/tasks/${encodeURIComponent(id)}`),
  listTasks: (query: Partial<ListTasksQuery>) => request<TaskList>(`/api/v1/tasks${queryString(query)}`),
  listJobs: (query: Partial<ListJobsQuery>) => request<JobList>(`/api/v1/jobs${queryString(query)}`),
  getJobReport: (id: JobId) => request<JobReport>(`/api/v1/jobs/${id}/report`),
  getTaskReport: (id: TaskId) => request<TaskReport>(`/api/v1/tasks/${encodeURIComponent(id)}/report`),
  fileUrl: (sha256: string) => `/api/v1/files/${sha256}`,
  stopJob: (id: JobId) => post<JobActionResponse>(`/api/v1/jobs/${id}/stop`, BOARD_STOP),
  cancelJob: (id: JobId) => post<JobActionResponse>(`/api/v1/jobs/${id}/cancel`, BOARD_STOP),
};
