/**
 * Wire types for the colonyctl board.
 *
 * Hand-written for the design mock. They will be generated from the Rust
 * structs with ts-rs later, so keep the shapes serde-friendly: camelCase
 * fields, ISO-8601 UTC timestamps as strings, `null` instead of optional
 * fields, and internally tagged unions on `kind`.
 */

/** Scheduler state of a job. Finished jobs carry the agent's verdict as their status. */
export type JobStatus = 'queued' | 'running' | 'passed' | 'failed' | 'blocked' | 'stopped';

/** What the agent itself concluded in its final report. */
export type Verdict = 'passed' | 'failed' | 'blocked';

export type Effort = 'low' | 'medium' | 'high';

/** `codex`, `claude-code`, or any Agent Client Protocol runtime such as `acp:gemini`. */
export type AgentRuntime = 'codex' | 'claude-code' | `acp:${string}`;

/** A named agent profile as configured on the scheduler. */
export interface AgentRef {
  name: string;
  runtime: AgentRuntime;
  /** `null` means the runtime's own default model. */
  model: string | null;
  effort: Effort | null;
}

/** Token accounting for one job, as reported by the agent runtime. */
export interface Usage {
  inputTokens: number;
  /** Subset of `inputTokens` served from the provider's prompt cache. */
  cachedInputTokens: number;
  outputTokens: number;
  /** Subset of `outputTokens` spent on reasoning. */
  reasoningTokens: number;
  estCostUsd: number | null;
  model: string | null;
  effort: Effort | null;
}

/** A provider quota window seen by a node, e.g. Codex' rolling 5-hour window. */
export interface RateLimit {
  provider: string;
  window: string;
  usedPercent: number;
  resetsAt: string;
}

/** An exclusive resource attached to a node (a phone, a screen, a GPU). */
export interface Resource {
  name: string;
  /** Id of the job holding the lock, if any. */
  heldBy: number | null;
}

export interface Node {
  name: string;
  os: string;
  online: boolean;
  /** The machine the scheduler itself runs on. */
  isLocal: boolean;
  /** Lower runs later; the local machine is the fallback. */
  priority: number;
  maxParallel: number;
  lastSeenAt: string;
  resources: Resource[];
  rateLimits: RateLimit[];
}

export interface Orchestrator {
  kind: 'claude-code' | 'codex' | 'cli';
  label: string;
  sessionId: string;
}

/** One orchestrator session that fans work out as jobs. */
export interface Task {
  id: string;
  title: string;
  orchestrator: Orchestrator;
  startedAt: string;
}

export type FileChangeKind = 'added' | 'modified' | 'deleted';

interface StepBase {
  id: string;
  at: string;
}

export type Step = StepBase &
  (
    | { kind: 'lifecycle'; text: string }
    | { kind: 'thinking'; text: string }
    | { kind: 'message'; markdown: string }
    | {
        kind: 'command';
        command: string;
        /** `null` while the command is still running. */
        exitCode: number | null;
        durationMs: number | null;
        output: string;
      }
    | {
        kind: 'fileChange';
        path: string;
        change: FileChangeKind;
        additions: number;
        deletions: number;
      }
    | { kind: 'usage'; usage: Usage }
    | { kind: 'error'; text: string }
  );

export type StepKind = Step['kind'];

export interface WaitingFor {
  resource: string;
  node: string;
  heldBy: number | null;
}

export interface Job {
  id: number;
  taskId: string;
  title: string;
  status: JobStatus;
  verdict: Verdict | null;
  agent: AgentRef;
  /** Assigned node; `null` while queued without a placement. */
  node: string | null;
  createdAt: string;
  startedAt: string | null;
  finishedAt: string | null;
  /** Last step or output line received from the agent. Drives the "quiet" warning. */
  lastEventAt: string;
  worktree: string | null;
  waitingFor: WaitingFor | null;
  usage: Usage | null;
  /** Final report in Markdown, present once the job has finished. */
  conclusion: string | null;
  stoppedBy: string | null;
  steps: Step[];
}

export interface BoardSnapshot {
  generatedAt: string;
  tasks: Task[];
  jobs: Job[];
  nodes: Node[];
}
