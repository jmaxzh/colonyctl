-- colonyctl hub database, schema version 4: several machines (M2, node protocol 1.2).
--
-- Additive (docs/data-model.md §1): new nullable columns, columns with a default, one more enum value and indexes.
-- `attempts` is rebuilt for the enum value, as docs/data-model.md §1 describes. Conventions as in 0001_init.sql.
--
-- `hub_meta` gets a key, which needs no change here: `restore_cutoff_job`, the highest job id in use when the hub
-- started with a database restored from a backup, as a decimal number. Jobs up to it may have run although this
-- database does not know; absent when the database was never restored.

-- The node the dispatch named (`DispatchRequest.node`): only that node may run the job. NULL: the hub chooses.
ALTER TABLE jobs ADD COLUMN target_node TEXT REFERENCES nodes (name);

-- Which job this is, whatever its number: 128 random bits as 32 hexadecimal characters, set for every job. A hub
-- restored from a backup can give a job id out twice; the nodes report the key with a job's attempts (protocol 1.2), so
-- an old attempt is never taken for the new job. Not shown by the API.
ALTER TABLE jobs ADD COLUMN job_key TEXT CHECK (job_key IS NULL OR length(job_key) = 32);
UPDATE jobs SET job_key = lower(hex(randomblob(16)));

-- 1 while the node is draining (`node drain`): it gets no new jobs, also after a restart of the hub. Apart from
-- `enabled` (the node may not connect) and `paused_reason` (reset with every connection).
ALTER TABLE nodes ADD COLUMN draining INTEGER NOT NULL DEFAULT 0 CHECK (draining IN (0, 1));
-- When the node was forgotten (`node forget`): its token is revoked and it gets no more jobs; the row stays because its
-- history refers to it. NULL for a registered node, also one registered again.
ALTER TABLE nodes ADD COLUMN forgotten_at_ms INTEGER;

-- When the blob's file was removed to free space; NULL while it is stored. The row stays because artifacts refer to it.
-- A removed blob counts against no budget, reads as missing, and is stored again when it is uploaded again.
ALTER TABLE blobs ADD COLUMN removed_at_ms INTEGER;
-- When a node was last told that the hub has the blob (its upload was completed, or a status or an upload was answered
-- "complete"); its `artifact` event may still be on the way, so the file stays for a day after. NULL before version 4.
ALTER TABLE blobs ADD COLUMN held_at_ms INTEGER;
-- The files that may be removed, and the attempts a file belongs to.
CREATE INDEX blobs_stored ON blobs (sha256) WHERE removed_at_ms IS NULL AND node IS NOT NULL;
CREATE INDEX artifacts_blob ON artifacts (sha256);
-- The bytes stored per node and per job, summed for every upload.
CREATE INDEX blobs_node ON blobs (node);
CREATE INDEX blobs_job ON blobs (job);

-- What else the vendor says about the account (`RateLimitSnapshot`, protocol 1.2); NULL when not reported.
-- Whether the account has credits beyond its plan, and whether they are unlimited (`credits`).
ALTER TABLE rate_limits ADD COLUMN has_credits INTEGER CHECK (has_credits IN (0, 1));
ALTER TABLE rate_limits ADD COLUMN unlimited_credits INTEGER CHECK (unlimited_credits IN (0, 1));
-- Whether the account reached its spending limit (`spendLimitReached`).
ALTER TABLE rate_limits ADD COLUMN spend_limit_reached INTEGER CHECK (spend_limit_reached IN (0, 1));
-- 1 for a window of the account's main limit, 0 for one of a limit of its own, such as a single model's (`main`).
ALTER TABLE rate_limits ADD COLUMN main_limit INTEGER CHECK (main_limit IN (0, 1));

-- One execution of a job on a node (0001_init.sql), rebuilt for the reject reason `repo_unavailable`, a temporary one
-- like `disk_full`, and with `git_commit`.
CREATE TABLE attempts_new (
    job                   INTEGER NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    attempt               INTEGER NOT NULL CHECK (attempt >= 1),
    node                  TEXT NOT NULL REFERENCES nodes (name),
    lease_epoch           INTEGER NOT NULL CHECK (lease_epoch >= 1),
    -- assigned: start_job sent (the node may report it as preparing); rejected: job_rejected; launching:
    -- job_accepted; running: job_started; stopping: stop_job sent; ended: job_finished; lost: the end is unknown.
    phase                 TEXT NOT NULL CHECK (phase IN ('assigned', 'rejected', 'launching', 'running', 'stopping',
                                                         'ended', 'lost')),
    -- 'unknown' for a reason of a later protocol version.
    reject_reason         TEXT CHECK (reject_reason IN ('resource_busy', 'resource_missing', 'runtime_unavailable',
                                                        'runtime_not_logged_in', 'policy_denied', 'unsupported_option',
                                                        'stale_epoch', 'capacity', 'draining',
                                                        'workspace_unavailable', 'disk_full', 'invalid_request',
                                                        'repo_unavailable', 'unknown')),
    reject_detail         TEXT,
    assigned_at_ms        INTEGER NOT NULL,
    accepted_at_ms        INTEGER,
    ended_at_ms           INTEGER,
    node_started_at_ms    INTEGER,
    node_ended_at_ms      INTEGER,
    duration_ms           INTEGER CHECK (duration_ms IS NULL OR duration_ms >= 0),
    session_id            TEXT,
    pid                   INTEGER,
    process_start_time    INTEGER,
    runtime_version       TEXT,
    working_directory     TEXT,
    -- How the hub decided the attempt ended: from job_finished, or `lost` when the node stayed offline or reported
    -- nothing. Once set it does not change.
    outcome               TEXT CHECK (outcome IN ('completed', 'agent_error', 'infra_error', 'quota_exhausted',
                                                  'timeout', 'stopped', 'lost')),
    -- How the node reported the attempt ended (`job_finished`), also when the report came after the hub had decided
    -- `lost`; NULL if the node never reported.
    node_outcome          TEXT CHECK (node_outcome IN ('completed', 'agent_error', 'infra_error', 'quota_exhausted',
                                                       'timeout', 'stopped', 'lost')),
    -- 0 when the node gave up ending the process tree (job_finished.treeGone = false).
    tree_gone             INTEGER CHECK (tree_gone IN (0, 1)),
    verdict               TEXT CHECK (verdict IN ('passed', 'failed', 'blocked')),
    verdict_summary       TEXT,
    exit_code             INTEGER,
    exit_signal           TEXT,
    process_end           TEXT CHECK (process_end IN ('exited', 'interrupted', 'killed', 'not_started', 'unknown')),
    error                 TEXT,
    stop_requested        INTEGER NOT NULL DEFAULT 0 CHECK (stop_requested IN (0, 1)),
    -- Confounders (architecture §9.6): environment fingerprint hash and its parts, quota at start and end, and how
    -- many other jobs used the same agent account at the start.
    env_fingerprint       TEXT CHECK (env_fingerprint IS NULL OR length(env_fingerprint) = 64),
    env_fingerprint_json  TEXT CHECK (env_fingerprint_json IS NULL OR json_valid(env_fingerprint_json)),
    quota_start_json      TEXT CHECK (quota_start_json IS NULL OR json_valid(quota_start_json)),
    quota_end_json        TEXT CHECK (quota_end_json IS NULL OR json_valid(quota_end_json)),
    concurrent_jobs       INTEGER CHECK (concurrent_jobs IS NULL OR concurrent_jobs >= 0),
    -- Usage reconciliation (docs/data-model.md §4): NULL not checked yet, 1 the latest usage_totals equal the sum of
    -- the authoritative usage_requests class by class, 0 they differ (the difference is in usage_mismatch_json).
    usage_reconciled      INTEGER CHECK (usage_reconciled IN (0, 1)),
    usage_mismatch_json   TEXT CHECK (usage_mismatch_json IS NULL OR json_valid(usage_mismatch_json)),
    -- The commit the node checked out for a `git_worktree` workspace (`job_started.commit`), a full object id; NULL for
    -- other workspaces. The repository is in jobs.workspace_json.
    git_commit            TEXT,
    PRIMARY KEY (job, attempt),
    UNIQUE (node, lease_epoch),
    CHECK ((pid IS NULL) = (process_start_time IS NULL)),
    CHECK ((phase = 'rejected') = (reject_reason IS NOT NULL)),
    CHECK (phase NOT IN ('ended', 'lost') OR outcome IS NOT NULL)
) STRICT, WITHOUT ROWID;

INSERT INTO attempts_new (
    job, attempt, node, lease_epoch, phase, reject_reason, reject_detail, assigned_at_ms, accepted_at_ms,
    ended_at_ms, node_started_at_ms, node_ended_at_ms, duration_ms, session_id, pid, process_start_time,
    runtime_version, working_directory, outcome, node_outcome, tree_gone, verdict, verdict_summary, exit_code,
    exit_signal, process_end, error, stop_requested, env_fingerprint, env_fingerprint_json, quota_start_json,
    quota_end_json, concurrent_jobs, usage_reconciled, usage_mismatch_json
)
SELECT
    job, attempt, node, lease_epoch, phase, reject_reason, reject_detail, assigned_at_ms, accepted_at_ms,
    ended_at_ms, node_started_at_ms, node_ended_at_ms, duration_ms, session_id, pid, process_start_time,
    runtime_version, working_directory, outcome, node_outcome, tree_gone, verdict, verdict_summary, exit_code,
    exit_signal, process_end, error, stop_requested, env_fingerprint, env_fingerprint_json, quota_start_json,
    quota_end_json, concurrent_jobs, usage_reconciled, usage_mismatch_json
FROM attempts;

DROP TABLE attempts;
ALTER TABLE attempts_new RENAME TO attempts;

CREATE INDEX attempts_active ON attempts (node, phase)
    WHERE phase IN ('assigned', 'launching', 'running', 'stopping');
