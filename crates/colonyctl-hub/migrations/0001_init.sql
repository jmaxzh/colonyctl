-- colonyctl hub database, schema version 1.
--
-- This schema is a public contract (docs/data-model.md, ADR 0016): analysts query it directly with DuckDB, pandas
-- or Polars. Changes come as new numbered migrations; the version is PRAGMA user_version.
--
-- Conventions
-- * Every table is STRICT. Enumerations are TEXT with CHECK constraints; booleans are INTEGER 0/1.
-- * Times are INTEGER milliseconds since the Unix epoch, UTC, in columns ending in `_ms`. Columns starting with
--   `node_` hold the node's clock; all others hold the hub's clock.
-- * JSON is TEXT checked with json_valid(); JSON field names are camelCase as in the node protocol and the API.
-- * Text written by agents (step payloads, verdict summaries, agent error messages) is untrusted.
-- * Nodes are referenced by name, tasks by their text id, jobs by number, attempts by (job, attempt). On the wire an
--   attempt is also identified by its lease epoch, which is unique per node.
-- * No credentials are stored here: node keys and the account HMAC key live in user-only files under
--   `<data dir>/secrets/` (docs/data-model.md §1), because this database is meant to be copied and analysed.

-- ---------------------------------------------------------------------------------------------------------------
-- Hub

-- Key-value facts about this hub installation: `instance_id` (UUID, sent to nodes in `challenge`),
-- `created_at_ms`, `state_lost_at_ms`. Restoring this database from a backup restores `instance_id` too, so the hub
-- does not rely on it to notice a restore: when a node reports, in `authenticate`, an `ackedSeq`, `highestLeaseEpoch`
-- or `highestJobId` above the hub's records, the hub has lost state; it replaces `instance_id` with a new UUID, sets
-- `state_lost_at_ms`, raises hub_counters above the reported values and reconciles (docs/protocol.md §7.1).
CREATE TABLE hub_meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
) STRICT;

-- Persistent counters: `job` (the next job id) and `lease_epoch` (the next lease epoch, shared by all jobs, so an
-- epoch is never given out twice). Raised above what nodes report after the hub lost state.
CREATE TABLE hub_counters (
    name  TEXT PRIMARY KEY CHECK (name IN ('job', 'lease_epoch')),
    next  INTEGER NOT NULL CHECK (next >= 1)
) STRICT;

INSERT INTO hub_counters (name, next) VALUES ('job', 1), ('lease_epoch', 1);

-- ---------------------------------------------------------------------------------------------------------------
-- Nodes

CREATE TABLE nodes (
    name              TEXT PRIMARY KEY,
    description       TEXT,
    local             INTEGER NOT NULL DEFAULT 0 CHECK (local IN (0, 1)),
    enabled           INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    -- The node's installation instance and boot as last seen in `hello`.
    instance_id       TEXT,
    boot_id           TEXT,
    protocol_version  TEXT,
    software_version  TEXT,
    accepts_new_work  INTEGER NOT NULL DEFAULT 0 CHECK (accepts_new_work IN (0, 1)),
    paused_reason     TEXT CHECK (paused_reason IN ('incompatible_version', 'reconciling', 'draining', 'disabled')),
    -- The latest `node_info` (NodeInfo JSON); history is in node_snapshots.
    info_json         TEXT CHECK (info_json IS NULL OR json_valid(info_json)),
    -- Node clock minus hub clock, estimated from heartbeats.
    clock_skew_ms     INTEGER,
    online_since_ms   INTEGER,
    last_seen_at_ms   INTEGER,
    created_at_ms     INTEGER NOT NULL,
    CHECK (accepts_new_work = 0 OR paused_reason IS NULL)
) STRICT;

-- Node tokens: which token id belongs to which node, and when it was created and revoked. The derived key
-- K = SHA-256("colonyctl node auth key v1" || 0x00 || secret) is a credential and is kept outside this database,
-- in the user-only file `<data dir>/secrets/node-keys` (docs/protocol.md §3); the token itself is never stored.
CREATE TABLE node_tokens (
    token_id       TEXT PRIMARY KEY CHECK (length(token_id) = 16),
    node           TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
    created_at_ms  INTEGER NOT NULL,
    revoked_at_ms  INTEGER
) STRICT;

CREATE UNIQUE INDEX node_tokens_one_active ON node_tokens (node) WHERE revoked_at_ms IS NULL;

-- What a node offered at a point in time (OS, runtimes and their versions, resources, labels, policy). A row is
-- added whenever `node_info` changes.
CREATE TABLE node_snapshots (
    id                   INTEGER PRIMARY KEY,
    node                 TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
    taken_at_ms          INTEGER NOT NULL,
    software_version     TEXT,
    os_platform          TEXT CHECK (os_platform IN ('windows', 'macos', 'linux')),
    os_name              TEXT,
    os_version           TEXT,
    arch                 TEXT,
    interactive_session  INTEGER CHECK (interactive_session IN (0, 1)),
    info_json            TEXT NOT NULL CHECK (json_valid(info_json))
) STRICT;

CREATE INDEX node_snapshots_node ON node_snapshots (node, taken_at_ms);

-- ---------------------------------------------------------------------------------------------------------------
-- Inbound progress: node event streams (docs/protocol.md §6)

CREATE TABLE node_streams (
    node                TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
    stream_id           TEXT NOT NULL,
    -- Connections with a lower generation are rejected with `stale_generation`.
    highest_generation  INTEGER NOT NULL CHECK (highest_generation >= 1),
    -- The cumulative ack: every event with seq <= acked_seq is committed or recorded as lost (node_stream_gaps).
    acked_seq           INTEGER NOT NULL DEFAULT 0 CHECK (acked_seq >= 0),
    -- The highest seq received on this stream. A node that reports a lower `authenticate.highestSeq` had its outbox
    -- restored or copied: it is rejected with `stale_stream` and starts a new stream.
    highest_seq         INTEGER NOT NULL DEFAULT 0 CHECK (highest_seq >= acked_seq),
    created_at_ms       INTEGER NOT NULL,
    updated_at_ms       INTEGER NOT NULL,
    PRIMARY KEY (node, stream_id)
) STRICT, WITHOUT ROWID;

-- Every event received from a node, committed in the same transaction as the state it changes, before the ack.
-- Sequence numbers are never reused within a stream, across generations too, so (node, stream_id, seq) is the
-- deduplication key: a resent event, even under a newer generation, is ignored (INSERT ... ON CONFLICT DO NOTHING).
-- A resent event whose content hash differs from the stored one means the node reused sequence numbers; the hub
-- treats it like a restored outbox (`stale_stream`). An event the node moved from an earlier stream carries its
-- original position (origin_*) and is ignored if that position is already here.
--
-- Each event is applied inside its own SAVEPOINT. An event that cannot be read (an unknown enum value, a schema
-- mismatch) or not applied (a constraint violation) is rolled back alone and stored here with applied = 0, its body
-- and the error; it is acknowledged like any other and raises a notice. No single event ever stops the stream.
CREATE TABLE node_events (
    id                INTEGER PRIMARY KEY,
    node              TEXT NOT NULL,
    stream_id         TEXT NOT NULL,
    seq               INTEGER NOT NULL CHECK (seq >= 1),
    -- The generation of the connection that delivered the event first.
    generation        INTEGER NOT NULL CHECK (generation >= 1),
    kind              TEXT NOT NULL,
    -- 0 for kinds this hub does not know; they are archived, never rejected.
    known             INTEGER NOT NULL CHECK (known IN (0, 1)),
    -- No foreign key: events about attempts not assigned to the node (matched by job, attempt and lease epoch)
    -- are kept for audit but change no state.
    job               INTEGER,
    attempt           INTEGER,
    lease_epoch       INTEGER,
    node_time_ms      INTEGER NOT NULL,
    boot_id           TEXT NOT NULL,
    received_at_ms    INTEGER NOT NULL,
    -- Whether the event changed state (0 for duplicates of facts, late events, events of other nodes, events that
    -- could not be read or applied, and every event of a node whose protocol major version differs).
    applied           INTEGER NOT NULL CHECK (applied IN (0, 1)),
    -- Why the event could not be read or applied; NULL otherwise.
    error             TEXT,
    -- SHA-256 of the event's canonical JSON (docs/protocol.md "Canonical JSON"), hex.
    event_sha256      TEXT NOT NULL CHECK (length(event_sha256) = 64),
    -- Where the node first committed the event, if it moved it from an earlier stream.
    origin_stream_id  TEXT,
    origin_seq        INTEGER,
    -- The event as received. Kept for unknown kinds, invalid events and events that changed no state; may be NULL
    -- for events whose content lives in a derived table (steps, usage_requests, ...).
    body_json         TEXT CHECK (body_json IS NULL OR json_valid(body_json)),
    UNIQUE (node, stream_id, seq),
    FOREIGN KEY (node, stream_id) REFERENCES node_streams (node, stream_id) ON DELETE CASCADE,
    CHECK (known = 1 OR body_json IS NOT NULL),
    CHECK (error IS NULL OR (applied = 0 AND body_json IS NOT NULL)),
    CHECK ((origin_stream_id IS NULL) = (origin_seq IS NULL))
) STRICT;

CREATE INDEX node_events_job ON node_events (job, attempt) WHERE job IS NOT NULL;
CREATE INDEX node_events_origin ON node_events (node, origin_stream_id, origin_seq) WHERE origin_stream_id IS NOT NULL;
CREATE INDEX node_events_errors ON node_events (received_at_ms) WHERE error IS NOT NULL;

-- Sequence numbers that are lost for good. The only way the hub learns of such a loss is `authenticate.ackedSeq`
-- above the hub's `acked_seq`: the node already deleted (acked_seq, ackedSeq] because a hub acknowledged them, so the
-- hub lost them (for example it was restored from a backup). Gaps above ackedSeq are events still in flight (the
-- node sends lifecycle events first) and are only waited for, never recorded here.
CREATE TABLE node_stream_gaps (
    node            TEXT NOT NULL,
    stream_id       TEXT NOT NULL,
    from_seq        INTEGER NOT NULL CHECK (from_seq >= 1),
    to_seq          INTEGER NOT NULL CHECK (to_seq >= from_seq),
    detected_at_ms  INTEGER NOT NULL,
    PRIMARY KEY (node, stream_id, from_seq),
    FOREIGN KEY (node, stream_id) REFERENCES node_streams (node, stream_id) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;

-- ---------------------------------------------------------------------------------------------------------------
-- Tasks, definitions, jobs, attempts

CREATE TABLE tasks (
    id                   TEXT PRIMARY KEY,
    title                TEXT,
    dispatcher_kind      TEXT CHECK (dispatcher_kind IN ('claude-code', 'codex', 'cli', 'other')),
    dispatcher_session   TEXT,
    dispatcher_turn      TEXT,
    created_at_ms        INTEGER NOT NULL,
    last_activity_at_ms  INTEGER
) STRICT;

CREATE INDEX tasks_activity ON tasks (last_activity_at_ms DESC);

-- Immutable definition snapshots (AgentDefSnapshot.definition), keyed by their content hash. Append-only: the same
-- content always has the same hash, so a definition is stored once however often it is used.
CREATE TABLE agent_defs (
    hash             TEXT PRIMARY KEY CHECK (length(hash) = 64),
    runtime          TEXT NOT NULL,
    model            TEXT,
    effort           TEXT,
    permissions      TEXT NOT NULL CHECK (permissions IN ('read-only', 'workspace-write', 'full-access')),
    verdict_mode     TEXT NOT NULL CHECK (verdict_mode IN ('none', 'structured')),
    definition_json  TEXT NOT NULL CHECK (json_valid(definition_json)),
    first_used_at_ms INTEGER NOT NULL
) STRICT;

CREATE TRIGGER agent_defs_append_only BEFORE UPDATE ON agent_defs
BEGIN
    SELECT RAISE(ABORT, 'agent_defs is append-only');
END;

CREATE TABLE jobs (
    id                       INTEGER PRIMARY KEY CHECK (id >= 1),
    task                     TEXT NOT NULL REFERENCES tasks (id),
    title                    TEXT NOT NULL,
    -- The definition's name and the snapshot it ran with.
    agent                    TEXT NOT NULL,
    agent_def                TEXT NOT NULL REFERENCES agent_defs (hash),
    inline_definition        INTEGER NOT NULL DEFAULT 0 CHECK (inline_definition IN (0, 1)),
    runtime                  TEXT NOT NULL,
    model                    TEXT,
    prompt                   TEXT NOT NULL,
    workspace_json           TEXT NOT NULL CHECK (json_valid(workspace_json)),
    -- Requirements after dispatch overrides were merged.
    requires_json            TEXT NOT NULL CHECK (json_valid(requires_json)),
    timeout_s                INTEGER CHECK (timeout_s IS NULL OR timeout_s > 0),
    dispatcher_kind          TEXT CHECK (dispatcher_kind IN ('claude-code', 'codex', 'cli', 'other')),
    dispatcher_session       TEXT,
    dispatcher_turn          TEXT,
    state                    TEXT NOT NULL CHECK (state IN ('queued', 'assigned', 'running', 'stopping', 'finished')),
    -- Decided by the hub; set exactly when the job is finished.
    outcome                  TEXT CHECK (outcome IN ('completed', 'agent_error', 'infra_error', 'quota_exhausted',
                                                     'timeout', 'stopped', 'lost')),
    -- The agent's own structured report, independent of the outcome. Summary and error are untrusted.
    verdict                  TEXT CHECK (verdict IN ('passed', 'failed', 'blocked')),
    verdict_summary          TEXT,
    error                    TEXT,
    attempts                 INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    queued_at_ms             INTEGER NOT NULL,
    node_started_at_ms       INTEGER,
    finished_at_ms           INTEGER,
    -- Node time of the latest step.
    node_last_activity_ms    INTEGER,
    -- Since when the running job counts as quiet (hub clock): no activity for `[hub] quiet_after_s`, counting only
    -- time while the node is online. NULL while it is not quiet or not running.
    quiet_since_ms           INTEGER,
    CHECK ((state = 'finished') = (outcome IS NOT NULL)),
    CHECK ((state = 'finished') = (finished_at_ms IS NOT NULL)),
    CHECK (verdict IS NULL OR state = 'finished')
) STRICT;

-- Board: unfinished jobs; per task, the latest finished ones; wait: a task's unfinished jobs.
CREATE INDEX jobs_unfinished ON jobs (state, id) WHERE state <> 'finished';
CREATE INDEX jobs_task ON jobs (task, id DESC);
CREATE INDEX jobs_task_unfinished ON jobs (task) WHERE state <> 'finished';
CREATE INDEX jobs_finished ON jobs (finished_at_ms DESC) WHERE state = 'finished';

-- Idempotent dispatch: a repeated `clientRequestId` returns the first job; the same key with a different request is a
-- conflict. `request_sha256` = SHA-256("colonyctl dispatch v1" || 0x00 || canonical JSON of the request as received,
-- without dispatcher.turnId) (docs/api.md §3.1). Keys are global.
CREATE TABLE client_requests (
    client_request_id  TEXT PRIMARY KEY,
    request_sha256     TEXT NOT NULL CHECK (length(request_sha256) = 64),
    job                INTEGER NOT NULL UNIQUE REFERENCES jobs (id) ON DELETE CASCADE,
    created_at_ms      INTEGER NOT NULL
) STRICT;

-- One execution of a job on a node. A retry, and a new assignment after a rejection, is a new attempt with a new
-- lease epoch from hub_counters. Epochs are unique per node (after a restore, a node that has not reconnected yet may
-- still report an epoch the hub has given out again elsewhere).
--
-- A rejected attempt keeps the node away from the job: for temporary reasons (resource_busy, capacity, draining,
-- disk_full) until the node's next heartbeat or probe result and, from the second such rejection by the same node in
-- a row, a wait of 15 s doubling up to 10 minutes (protocol §7.3); for the others until the node's next
-- node_snapshots row.
CREATE TABLE attempts (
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
                                                        'unknown')),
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
    PRIMARY KEY (job, attempt),
    UNIQUE (node, lease_epoch),
    CHECK ((pid IS NULL) = (process_start_time IS NULL)),
    CHECK ((phase = 'rejected') = (reject_reason IS NOT NULL)),
    CHECK (phase NOT IN ('ended', 'lost') OR outcome IS NOT NULL)
) STRICT, WITHOUT ROWID;

CREATE INDEX attempts_active ON attempts (node, phase)
    WHERE phase IN ('assigned', 'launching', 'running', 'stopping');

-- Exclusive resources held by attempts. The hub's lease is intent; the node is authoritative and re-probes on
-- `start_job`. At most one unreleased lease per resource.
CREATE TABLE leases (
    id              INTEGER PRIMARY KEY,
    node            TEXT NOT NULL REFERENCES nodes (name),
    resource        TEXT NOT NULL,
    job             INTEGER NOT NULL,
    attempt         INTEGER NOT NULL,
    lease_epoch     INTEGER NOT NULL CHECK (lease_epoch >= 1),
    acquired_at_ms  INTEGER NOT NULL,
    released_at_ms  INTEGER,
    release_reason  TEXT CHECK (release_reason IN ('finished', 'rejected', 'stopped', 'lost', 'revoked')),
    FOREIGN KEY (job, attempt) REFERENCES attempts (job, attempt) ON DELETE CASCADE,
    CHECK ((released_at_ms IS NULL) = (release_reason IS NULL))
) STRICT;

CREATE UNIQUE INDEX leases_held ON leases (node, resource) WHERE released_at_ms IS NULL;
CREATE INDEX leases_attempt ON leases (job, attempt);

-- Stop and cancel requests, recorded separately from how the job ended: when a stop and a finish race, the
-- node's report wins and the request stays here.
CREATE TABLE stop_requests (
    id               INTEGER PRIMARY KEY,
    job              INTEGER NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    attempt          INTEGER,
    action           TEXT NOT NULL CHECK (action IN ('stop', 'cancel')),
    reason_code      TEXT NOT NULL CHECK (reason_code IN ('requested', 'timeout', 'lease_revoked')),
    -- `board`, `timeout`, or the dispatcher as `<kind>:<session id>`.
    requested_by     TEXT NOT NULL,
    reason           TEXT,
    requested_at_ms  INTEGER NOT NULL,
    -- When `stop_job` was last sent to the node (it is re-sent while the node reports stopRequested = false).
    sent_at_ms       INTEGER,
    resolved_at_ms   INTEGER,
    effect           TEXT CHECK (effect IN ('stopped', 'cancelled', 'already_finished', 'no_change')),
    CHECK ((resolved_at_ms IS NULL) = (effect IS NULL))
) STRICT;

CREATE INDEX stop_requests_open ON stop_requests (job) WHERE resolved_at_ms IS NULL;

-- The hub's own append-only log of state changes. The id is the server-sent event id of the board stream.
CREATE TABLE events (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    at_ms      INTEGER NOT NULL,
    entity     TEXT NOT NULL CHECK (entity IN ('job', 'task', 'node', 'attempt', 'lease')),
    entity_id  TEXT NOT NULL,
    kind       TEXT NOT NULL,
    data_json  TEXT CHECK (data_json IS NULL OR json_valid(data_json))
) STRICT;

CREATE INDEX events_entity ON events (entity, entity_id, id);

-- ---------------------------------------------------------------------------------------------------------------
-- Blobs and artifacts

-- Content-addressed blobs whose digest was verified (skill bundles, raw archives, transcripts); the bytes live in
-- files under the data directory named after the digest. `node`, `job` and `attempt` record the first upload (NULL
-- for blobs the hub added itself, such as skill bundles).
CREATE TABLE blobs (
    sha256           TEXT PRIMARY KEY CHECK (length(sha256) = 64),
    size             INTEGER NOT NULL CHECK (size >= 0),
    node             TEXT,
    job              INTEGER,
    attempt          INTEGER,
    created_at_ms    INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

-- Resumable uploads in progress, per node: a node's partial upload never affects another node's upload of the same
-- content. An upload names the attempt it belongs to, which must be assigned to the uploading node; bytes are counted
-- against the job's and the node's budgets. Verified uploads move to blobs; abandoned ones are removed after a
-- timeout and count against the hub's disk watermark until then.
CREATE TABLE blob_uploads (
    node             TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
    sha256           TEXT NOT NULL CHECK (length(sha256) = 64),
    job              INTEGER NOT NULL,
    attempt          INTEGER NOT NULL,
    lease_epoch      INTEGER NOT NULL CHECK (lease_epoch >= 1),
    size             INTEGER NOT NULL CHECK (size >= 0),
    received         INTEGER NOT NULL DEFAULT 0 CHECK (received >= 0 AND received <= size),
    created_at_ms    INTEGER NOT NULL,
    updated_at_ms    INTEGER NOT NULL,
    PRIMARY KEY (node, sha256),
    FOREIGN KEY (job, attempt) REFERENCES attempts (job, attempt) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;

CREATE INDEX blob_uploads_job ON blob_uploads (job);

CREATE TABLE artifacts (
    id             INTEGER PRIMARY KEY,
    job            INTEGER NOT NULL,
    attempt        INTEGER NOT NULL,
    node           TEXT NOT NULL REFERENCES nodes (name),
    kind           TEXT NOT NULL CHECK (kind IN ('raw_output', 'transcript', 'otel', 'file')),
    -- A display name (one path component, never used as a file name; files are named after sha256).
    name           TEXT NOT NULL,
    sha256         TEXT NOT NULL REFERENCES blobs (sha256),
    size           INTEGER NOT NULL CHECK (size >= 0),
    media_type     TEXT,
    created_at_ms  INTEGER NOT NULL,
    FOREIGN KEY (job, attempt) REFERENCES attempts (job, attempt) ON DELETE CASCADE,
    UNIQUE (job, attempt, kind, name, sha256)
) STRICT;

-- ---------------------------------------------------------------------------------------------------------------
-- Sessions, turns, steps

-- Agent sessions. `dispatched` sessions belong to an attempt; `observed` sessions were collected from a node with
-- the opt-in switches of architecture §9.7 and have no job. `transcript_path` and `model` come from job_started;
-- `account_hmac` is computed on the node with the key sent in welcome (M1b). A session continued by a later attempt
-- (Runtime::resume, M3) will need a link table from attempts to sessions; this table keeps the first attempt.
CREATE TABLE sessions (
    id               INTEGER PRIMARY KEY,
    runtime          TEXT NOT NULL,
    session_id       TEXT NOT NULL,
    origin           TEXT NOT NULL CHECK (origin IN ('dispatched', 'observed')),
    node             TEXT REFERENCES nodes (name),
    job              INTEGER,
    attempt          INTEGER,
    cli_version      TEXT,
    billing_mode     TEXT CHECK (billing_mode IN ('subscription', 'api')),
    -- HMAC-SHA256 of the account id with a per-installation key, hex; never the account id itself.
    account_hmac     TEXT CHECK (account_hmac IS NULL OR length(account_hmac) = 64),
    model            TEXT,
    transcript_path  TEXT,
    node_started_at_ms INTEGER,
    node_ended_at_ms   INTEGER,
    UNIQUE (runtime, session_id),
    FOREIGN KEY (job, attempt) REFERENCES attempts (job, attempt) ON DELETE CASCADE,
    CHECK ((origin = 'dispatched') = (job IS NOT NULL AND attempt IS NOT NULL))
) STRICT;

CREATE INDEX sessions_attempt ON sessions (job, attempt) WHERE job IS NOT NULL;

-- Turns, created from turn_ended events and from the turnId of steps.
CREATE TABLE turns (
    id                  INTEGER PRIMARY KEY,
    session             INTEGER NOT NULL REFERENCES sessions (id) ON DELETE CASCADE,
    turn_index          INTEGER NOT NULL CHECK (turn_index >= 1),
    turn_id             TEXT,
    -- NULL while the turn runs.
    status              TEXT CHECK (status IN ('completed', 'interrupted', 'failed', 'quota_exhausted')),
    error               TEXT,
    node_started_at_ms  INTEGER,
    node_ended_at_ms    INTEGER,
    UNIQUE (session, turn_index)
) STRICT;

-- Steps of an attempt, numbered from 1 without gaps. Derived from the raw archive: `source_offset` and
-- `source_length` point into protocol.ndjson and `parser_version` names the parser, so `colonyctl reprocess`
-- can rebuild them. The payload (StepPayload JSON) is untrusted.
CREATE TABLE steps (
    job             INTEGER NOT NULL,
    attempt         INTEGER NOT NULL,
    seq             INTEGER NOT NULL CHECK (seq >= 1),
    turn            INTEGER REFERENCES turns (id) ON DELETE SET NULL,
    kind            TEXT NOT NULL CHECK (kind IN ('thinking', 'message', 'tool_call', 'tool_result', 'file_change',
                                                  'plan', 'usage', 'error', 'lifecycle')),
    node_time_ms    INTEGER NOT NULL,
    received_at_ms  INTEGER NOT NULL,
    source_offset   INTEGER CHECK (source_offset IS NULL OR source_offset >= 0),
    source_length   INTEGER CHECK (source_length IS NULL OR source_length >= 0),
    parser_version  TEXT NOT NULL,
    truncated       INTEGER NOT NULL DEFAULT 0 CHECK (truncated IN (0, 1)),
    payload_json    TEXT NOT NULL CHECK (json_valid(payload_json)),
    PRIMARY KEY (job, attempt, seq),
    FOREIGN KEY (job, attempt) REFERENCES attempts (job, attempt) ON DELETE CASCADE,
    CHECK ((source_offset IS NULL) = (source_length IS NULL))
) STRICT, WITHOUT ROWID;

-- ---------------------------------------------------------------------------------------------------------------
-- Usage, quota, telemetry (architecture §9.2)

-- One row per API request, deduplicated by (source, request_id). Token classes are normalised:
-- input_uncached + cache_read + cache_write are the input, `output` includes `reasoning`.
-- `role` says how a row counts: `authoritative` rows are the usage of record (Codex: rollout token_usage_record);
-- `cross_check` rows matched an authoritative row (Codex telemetry; `matches` points to it) and are used for
-- latency and checking only; `auxiliary` rows matched nothing and are not billed to the job.
CREATE TABLE usage_requests (
    id               INTEGER PRIMARY KEY,
    source           TEXT NOT NULL CHECK (source IN ('codex_rollout', 'claude_stream', 'claude_transcript', 'otel',
                                                     'acp')),
    request_id       TEXT NOT NULL,
    role             TEXT NOT NULL CHECK (role IN ('authoritative', 'cross_check', 'auxiliary')),
    matches          INTEGER REFERENCES usage_requests (id) ON DELETE SET NULL,
    job              INTEGER,
    attempt          INTEGER,
    node             TEXT REFERENCES nodes (name),
    session_id       TEXT,
    turn_id          TEXT,
    node_at_ms       INTEGER,
    model_requested  TEXT,
    model_served     TEXT,
    input_uncached   INTEGER NOT NULL CHECK (input_uncached >= 0),
    cache_read       INTEGER NOT NULL CHECK (cache_read >= 0),
    cache_write      INTEGER NOT NULL CHECK (cache_write >= 0),
    output           INTEGER NOT NULL CHECK (output >= 0),
    reasoning        INTEGER CHECK (reasoning IS NULL OR (reasoning >= 0 AND reasoning <= output)),
    raw_usage_json   TEXT NOT NULL CHECK (json_valid(raw_usage_json)),
    parser_version   TEXT,
    source_offset    INTEGER,
    received_at_ms   INTEGER NOT NULL,
    UNIQUE (source, request_id),
    FOREIGN KEY (job, attempt) REFERENCES attempts (job, attempt) ON DELETE CASCADE,
    CHECK (matches IS NULL OR role = 'cross_check')
) STRICT;

CREATE INDEX usage_requests_attempt ON usage_requests (job, attempt) WHERE job IS NOT NULL;
CREATE INDEX usage_requests_session ON usage_requests (session_id);

-- Cumulative totals reported by a runtime (Codex protocol totals). For reconciliation only: they must equal the
-- sum of the attempt's authoritative usage_requests.
CREATE TABLE usage_totals (
    id               INTEGER PRIMARY KEY,
    job              INTEGER NOT NULL,
    attempt          INTEGER NOT NULL,
    runtime          TEXT NOT NULL,
    session_id       TEXT,
    node_at_ms       INTEGER NOT NULL,
    input_uncached   INTEGER NOT NULL CHECK (input_uncached >= 0),
    cache_read       INTEGER NOT NULL CHECK (cache_read >= 0),
    cache_write      INTEGER NOT NULL CHECK (cache_write >= 0),
    output           INTEGER NOT NULL CHECK (output >= 0),
    reasoning        INTEGER CHECK (reasoning IS NULL OR reasoning >= 0),
    raw_usage_json   TEXT NOT NULL CHECK (json_valid(raw_usage_json)),
    received_at_ms   INTEGER NOT NULL,
    FOREIGN KEY (job, attempt) REFERENCES attempts (job, attempt) ON DELETE CASCADE
) STRICT;

CREATE INDEX usage_totals_attempt ON usage_totals (job, attempt, node_at_ms);

-- Quota snapshots of agent accounts as seen on nodes. History of account state, so purging a job keeps them.
CREATE TABLE rate_limits (
    id              INTEGER PRIMARY KEY,
    node            TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
    runtime         TEXT NOT NULL,
    account_hmac    TEXT CHECK (account_hmac IS NULL OR length(account_hmac) = 64),
    limit_id        TEXT NOT NULL,
    plan            TEXT,
    window_minutes  INTEGER CHECK (window_minutes IS NULL OR window_minutes > 0),
    used            INTEGER CHECK (used IS NULL OR used >= 0),
    limit_units     INTEGER CHECK (limit_units IS NULL OR limit_units >= 0),
    used_percent    REAL CHECK (used_percent IS NULL OR used_percent >= 0),
    resets_at_ms    INTEGER,
    node_observed_at_ms INTEGER NOT NULL,
    received_at_ms  INTEGER NOT NULL,
    job             INTEGER,
    attempt         INTEGER,
    FOREIGN KEY (job, attempt) REFERENCES attempts (job, attempt) ON DELETE SET NULL
) STRICT;

CREATE INDEX rate_limits_window ON rate_limits (node, runtime, limit_id, node_observed_at_ms);

-- Agent OpenTelemetry records, attributed by the per-job receiver endpoint. Only allow-listed attributes are kept.
CREATE TABLE otel_events (
    id               INTEGER PRIMARY KEY,
    job              INTEGER,
    attempt          INTEGER,
    node             TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
    signal           TEXT NOT NULL CHECK (signal IN ('logs', 'metrics', 'traces')),
    name             TEXT,
    node_at_ms       INTEGER,
    attributes_json  TEXT NOT NULL CHECK (json_valid(attributes_json)),
    body_json        TEXT CHECK (body_json IS NULL OR json_valid(body_json)),
    received_at_ms   INTEGER NOT NULL,
    FOREIGN KEY (job, attempt) REFERENCES attempts (job, attempt) ON DELETE CASCADE
) STRICT;

CREATE INDEX otel_events_attempt ON otel_events (job, attempt, node_at_ms) WHERE job IS NOT NULL;

-- ---------------------------------------------------------------------------------------------------------------
-- Evaluations and experiments (architecture §9.4)

-- Judgements of a job (or one attempt) by a person, a script or an LLM judge, against a versioned rubric.
-- Append-only: a correction is a new row that `supersedes` the old one.
CREATE TABLE evaluations (
    id              INTEGER PRIMARY KEY,
    job             INTEGER NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    attempt         INTEGER,
    evaluator_kind  TEXT NOT NULL CHECK (evaluator_kind IN ('human', 'script', 'llm_judge')),
    evaluator       TEXT NOT NULL,
    rubric          TEXT NOT NULL,
    rubric_version  TEXT NOT NULL,
    verdict         TEXT CHECK (verdict IN ('passed', 'failed', 'blocked')),
    score           REAL,
    label           TEXT,
    notes           TEXT,
    details_json    TEXT CHECK (details_json IS NULL OR json_valid(details_json)),
    supersedes      INTEGER REFERENCES evaluations (id),
    created_at_ms   INTEGER NOT NULL,
    FOREIGN KEY (job, attempt) REFERENCES attempts (job, attempt) ON DELETE CASCADE,
    CHECK (verdict IS NOT NULL OR score IS NOT NULL OR label IS NOT NULL)
) STRICT;

CREATE INDEX evaluations_job ON evaluations (job);

CREATE TRIGGER evaluations_append_only BEFORE UPDATE ON evaluations
BEGIN
    SELECT RAISE(ABORT, 'evaluations is append-only');
END;

-- Reusable test cases that experiments run.
CREATE TABLE cases (
    id                INTEGER PRIMARY KEY,
    name              TEXT NOT NULL UNIQUE,
    description       TEXT,
    prompt            TEXT NOT NULL,
    workspace_json    TEXT CHECK (workspace_json IS NULL OR json_valid(workspace_json)),
    requires_json     TEXT CHECK (requires_json IS NULL OR json_valid(requires_json)),
    expected_verdict  TEXT CHECK (expected_verdict IN ('passed', 'failed', 'blocked')),
    created_at_ms     INTEGER NOT NULL
) STRICT;

-- Experiments are created before anything runs: hypothesis, primary metric, guardrails, planned sample size.
CREATE TABLE experiments (
    id                   INTEGER PRIMARY KEY,
    name                 TEXT NOT NULL UNIQUE,
    hypothesis           TEXT NOT NULL,
    primary_metric       TEXT NOT NULL,
    guardrails_json      TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(guardrails_json)),
    planned_sample_size  INTEGER NOT NULL CHECK (planned_sample_size > 0),
    ordering             TEXT NOT NULL CHECK (ordering IN ('randomized', 'abba')),
    seed                 INTEGER,
    -- An A/A experiment (both arms identical), to check the measurement itself.
    is_aa                INTEGER NOT NULL DEFAULT 0 CHECK (is_aa IN (0, 1)),
    status               TEXT NOT NULL CHECK (status IN ('planned', 'running', 'stopped', 'completed')),
    created_at_ms        INTEGER NOT NULL,
    started_at_ms        INTEGER,
    ended_at_ms          INTEGER
) STRICT;

-- The variants of an experiment.
CREATE TABLE experiment_arms (
    experiment      INTEGER NOT NULL REFERENCES experiments (id) ON DELETE CASCADE,
    arm             TEXT NOT NULL,
    agent           TEXT NOT NULL,
    agent_def       TEXT REFERENCES agent_defs (hash),
    overrides_json  TEXT CHECK (overrides_json IS NULL OR json_valid(overrides_json)),
    PRIMARY KEY (experiment, arm)
) STRICT, WITHOUT ROWID;

-- Assignments are generated and persisted before dispatching. Variants of a case run on the same node in blocks,
-- in the order given by `position`; deviations are recorded with a reason.
CREATE TABLE assignments (
    id                INTEGER PRIMARY KEY,
    experiment        INTEGER NOT NULL REFERENCES experiments (id) ON DELETE CASCADE,
    case_id           INTEGER NOT NULL REFERENCES cases (id),
    arm               TEXT NOT NULL,
    block             INTEGER NOT NULL CHECK (block >= 1),
    position          INTEGER NOT NULL CHECK (position >= 1),
    node              TEXT REFERENCES nodes (name),
    planned_at_ms     INTEGER NOT NULL,
    job               INTEGER UNIQUE REFERENCES jobs (id) ON DELETE SET NULL,
    status            TEXT NOT NULL CHECK (status IN ('planned', 'dispatched', 'finished', 'deviated', 'excluded')),
    deviation_reason  TEXT,
    FOREIGN KEY (experiment, arm) REFERENCES experiment_arms (experiment, arm),
    UNIQUE (experiment, block, position),
    CHECK (status NOT IN ('deviated', 'excluded') OR deviation_reason IS NOT NULL)
) STRICT;

CREATE INDEX assignments_experiment ON assignments (experiment, status);

-- Dated model prices for client-side cost estimates. Reasoning tokens are part of `output` and priced with it.
-- Validity ranges of one model and token class must not overlap; close the open range before adding a new one.
CREATE TABLE price_book (
    id               INTEGER PRIMARY KEY,
    provider         TEXT NOT NULL,
    model            TEXT NOT NULL,
    token_class      TEXT NOT NULL CHECK (token_class IN ('input_uncached', 'cache_read', 'cache_write', 'output')),
    usd_per_million  REAL NOT NULL CHECK (usd_per_million >= 0),
    valid_from_ms    INTEGER NOT NULL,
    valid_to_ms      INTEGER,
    version          TEXT NOT NULL,
    source           TEXT,
    CHECK (valid_to_ms IS NULL OR valid_to_ms > valid_from_ms),
    UNIQUE (model, token_class, valid_from_ms)
) STRICT;

CREATE TRIGGER price_book_no_overlap BEFORE INSERT ON price_book
WHEN EXISTS (
    SELECT 1 FROM price_book AS p
    WHERE p.model = NEW.model
      AND p.token_class = NEW.token_class
      AND (p.valid_to_ms IS NULL OR p.valid_to_ms > NEW.valid_from_ms)
      AND (NEW.valid_to_ms IS NULL OR NEW.valid_to_ms > p.valid_from_ms)
)
BEGIN
    SELECT RAISE(ABORT, 'price_book validity ranges overlap');
END;

CREATE TRIGGER price_book_no_overlap_on_update BEFORE UPDATE ON price_book
WHEN EXISTS (
    SELECT 1 FROM price_book AS p
    WHERE p.id <> NEW.id
      AND p.model = NEW.model
      AND p.token_class = NEW.token_class
      AND (p.valid_to_ms IS NULL OR p.valid_to_ms > NEW.valid_from_ms)
      AND (NEW.valid_to_ms IS NULL OR NEW.valid_to_ms > p.valid_from_ms)
)
BEGIN
    SELECT RAISE(ABORT, 'price_book validity ranges overlap');
END;
