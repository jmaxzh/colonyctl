-- colonyctl hub database, schema version 2: what node protocol 1.1 adds (M1b).
--
-- Additive only (docs/data-model.md §1): new nullable columns and a new table. Tables are not rebuilt to change CHECK
-- constraints. Conventions as in 0001_init.sql.

-- Whether the vendor still allows requests in the window (`rate_limit.snapshot.status`); NULL when not reported or
-- reported with a value of a later protocol version.
ALTER TABLE rate_limits ADD COLUMN status TEXT CHECK (status IN ('allowed', 'allowed_warning', 'rejected'));

-- The `callId` of the tool call that started the subagent a step belongs to (`step.parentCallId`); NULL for the main
-- agent's steps.
ALTER TABLE steps ADD COLUMN parent_call_id TEXT;

-- Usage sources a node reported complete for an attempt (`usage_summary`): it sent `records` usage records of the source
-- and had to drop `dropped` more. Lifecycle events overtake telemetry, so the records may arrive after this row;
-- reconciliation waits until usage_requests holds `records` rows of the source (docs/data-model.md §4).
CREATE TABLE usage_sources (
    job             INTEGER NOT NULL,
    attempt         INTEGER NOT NULL,
    source          TEXT NOT NULL CHECK (source IN ('codex_rollout', 'claude_stream', 'claude_transcript', 'otel',
                                                    'acp')),
    records         INTEGER NOT NULL CHECK (records >= 0),
    dropped         INTEGER NOT NULL CHECK (dropped >= 0),
    received_at_ms  INTEGER NOT NULL,
    PRIMARY KEY (job, attempt, source),
    FOREIGN KEY (job, attempt) REFERENCES attempts (job, attempt) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;
