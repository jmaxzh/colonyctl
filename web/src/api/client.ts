import type {
  ApiError,
  BoardEvent,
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
  TaskId,
  TaskList,
  TaskReport,
  TaskView,
} from './types';

/**
 * State of the board's event stream:
 * `connecting` before the first connection, `live` while connected,
 * `reconnecting` after a drop, `unauthorized` when the hub wants a login (api.md §2).
 */
export type ConnectionStatus = 'connecting' | 'live' | 'reconnecting' | 'unauthorized';

export interface StreamHandlers {
  onEvent: (event: BoardEvent) => void;
  onStatus: (status: ConnectionStatus) => void;
}

export interface StreamOptions {
  /** Also stream this job's new steps (`GET /api/v1/events?job=<id>`). */
  job: JobId | null;
}

/** Everything the board reads from and asks of the hub (api.md §3). */
export interface BoardApi {
  /** `hub` for the real API, `mock` for fixture data. */
  readonly mode: 'hub' | 'mock';
  /** The board clock in epoch ms. The mock's clock starts at the fixture's time. */
  now(): number;
  /** `GET /api/v1/board`. */
  getBoard(): Promise<BoardSnapshot>;
  /** `GET /api/v1/events`, reconnecting until the returned function is called. */
  subscribe(options: StreamOptions, handlers: StreamHandlers): () => void;
  /** `GET /api/v1/jobs/{job}`. */
  getJob(id: JobId): Promise<JobView>;
  /** `GET /api/v1/jobs/{job}/steps`. */
  getSteps(id: JobId, query: Partial<StepsQuery>): Promise<StepList>;
  /** `GET /api/v1/tasks/{task}`. */
  getTask(id: TaskId): Promise<TaskView>;
  /** `GET /api/v1/tasks`, most recent activity first. */
  listTasks(query: Partial<ListTasksQuery>): Promise<TaskList>;
  /** `GET /api/v1/jobs`, newest first. */
  listJobs(query: Partial<ListJobsQuery>): Promise<JobList>;
  /** `GET /api/v1/jobs/{job}/report`. */
  getJobReport(id: JobId): Promise<JobReport>;
  /** `GET /api/v1/tasks/{task}/report`. */
  getTaskReport(id: TaskId): Promise<TaskReport>;
  /** Where a file shown as evidence is: `GET /api/v1/files/{sha256}`. */
  fileUrl(sha256: string): string;
  /** `POST /api/v1/jobs/{job}/stop`: interrupt a running job. */
  stopJob(id: JobId): Promise<JobActionResponse>;
  /** `POST /api/v1/jobs/{job}/cancel`: finish a queued job without running it. */
  cancelJob(id: JobId): Promise<JobActionResponse>;
}

/** A failed API call: the HTTP status and, when the hub sent one, its `ApiError` body (api.md §4). */
export class ApiRequestError extends Error {
  readonly status: number;
  /** The error code; `other` for codes this board does not know or bodies it cannot read. */
  readonly code: ApiError['code'];
  readonly body: ApiError | null;

  constructor(status: number, body: ApiError | null, fallbackMessage: string) {
    super(body?.message ?? fallbackMessage);
    this.name = 'ApiRequestError';
    this.status = status;
    this.body = body;
    this.code = body !== null && KNOWN_CODES.has(body.code) ? body.code : 'other';
  }
}

const KNOWN_CODES: ReadonlySet<string> = new Set<ApiError['code']>([
  'invalid_request',
  'unauthorized',
  'forbidden',
  'not_found',
  'conflict',
  'unknown_agent',
  'unsatisfiable_requirements',
  'task_job_limit',
  'job_limit',
  'payload_too_large',
  'unavailable',
  'dispatch_inside_job',
  'hub_unreachable',
  'internal',
]);

/** Query string from a partial query object, leaving out `null` and `undefined` values. */
export function queryString(query: object): string {
  const params = new URLSearchParams();
  for (const [key, value] of Object.entries(query)) {
    if (value !== null && value !== undefined) params.set(key, String(value));
  }
  const text = params.toString();
  return text === '' ? '' : `?${text}`;
}
