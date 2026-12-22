-- colonyctl node database, schema version 1 (the version is PRAGMA user_version).
--
-- The node's local state: its identity and event stream, the outbox of events not yet acknowledged by the hub
-- (ADR 0013), the launch records that make execution at most once per attempt (ADR 0015), and its job
-- directories. Opened with journal_mode = WAL and synchronous = FULL (spike S2), and only by the process that holds
-- the data directory's lock (`node.lock`), so that a second node program never touches it.
--
-- Conventions as in the hub database: STRICT tables, enumerations as TEXT with CHECK, booleans as INTEGER 0/1,
-- times as INTEGER milliseconds since the Unix epoch (UTC, node clock), JSON as TEXT checked with json_valid().

-- The node's identity and the state of its event stream. Exactly one row.
CREATE TABLE node_identity (
    id                 INTEGER PRIMARY KEY CHECK (id = 1),
    -- Created with the data directory; a new data directory is a new instance.
    instance_id        TEXT NOT NULL,
    -- The current stream (UUID). Replaced when the hub shows the outbox was restored or copied.
    stream_id          TEXT NOT NULL,
    -- Incremented every time the node program starts; the hub rejects lower generations.
    generation         INTEGER NOT NULL CHECK (generation >= 1),
    -- The sequence number the next committed event gets. Never reused within a stream.
    next_seq           INTEGER NOT NULL DEFAULT 1 CHECK (next_seq >= 1),
    -- The hub's cumulative ack for the current stream; events up to it are deleted. Reported as
    -- `authenticate.ackedSeq`, so a hub that lost them (restored from a backup) learns about the loss.
    acked_seq          INTEGER NOT NULL DEFAULT 0 CHECK (acked_seq >= 0 AND acked_seq < next_seq),
    -- The highest lease epoch and job id seen in any `start_job`, reported in `authenticate` so that a hub that lost
    -- state never hands them out again. Kept here because launch records are eventually purged.
    highest_lease_epoch  INTEGER CHECK (highest_lease_epoch IS NULL OR highest_lease_epoch >= 1),
    highest_job_id       INTEGER CHECK (highest_job_id IS NULL OR highest_job_id >= 1),
    -- The hub instance last seen in `challenge`; a different one means the hub was replaced or found it lost state.
    last_hub_instance  TEXT,
    -- Events replaced by `dropped` markers since the node program started.
    dropped_events     INTEGER NOT NULL DEFAULT 0 CHECK (dropped_events >= 0),
    created_at_ms      INTEGER NOT NULL,
    started_at_ms      INTEGER NOT NULL
) STRICT;

-- Events committed before they are sent, deleted (in chunks of at most 1,000) once acknowledged. Committed in
-- batches of up to 128 events or every 100 ms.
--
-- `priority` is the event class, which sets the sending order and what is dropped under backlog pressure:
-- 0 = lifecycle (never dropped), 1 = telemetry (replaced by `dropped` markers first), 2 = output (text cut to a
-- summary next). A dropped or cut event keeps its sequence number, so the stream has no gaps.
CREATE TABLE outbox (
    stream_id     TEXT NOT NULL,
    seq           INTEGER NOT NULL CHECK (seq >= 1),
    -- The generation in which the event was committed.
    generation    INTEGER NOT NULL CHECK (generation >= 1),
    priority      INTEGER NOT NULL CHECK (priority IN (0, 1, 2)),
    kind          TEXT NOT NULL,
    job           INTEGER,
    node_time_ms  INTEGER NOT NULL,
    boot_id       TEXT NOT NULL,
    -- The event (NodeEvent JSON, with `kind`) as it goes into the envelope.
    event_json    TEXT NOT NULL CHECK (json_valid(event_json)),
    bytes         INTEGER NOT NULL CHECK (bytes >= 0),
    -- 1 when the row was rewritten as a `dropped` marker.
    dropped       INTEGER NOT NULL DEFAULT 0 CHECK (dropped IN (0, 1)),
    -- 1 when output text was cut to a summary.
    truncated     INTEGER NOT NULL DEFAULT 0 CHECK (truncated IN (0, 1)),
    -- Where the event was first committed, when it was moved here from an earlier stream (`movedFrom`).
    moved_from_stream_id  TEXT,
    moved_from_seq        INTEGER,
    PRIMARY KEY (stream_id, seq),
    CHECK (dropped = 0 OR priority <> 0),
    CHECK ((moved_from_stream_id IS NULL) = (moved_from_seq IS NULL))
) STRICT, WITHOUT ROWID;

-- Sending order: lifecycle first, then telemetry, then output, each by sequence number.
CREATE INDEX outbox_send_order ON outbox (stream_id, priority, seq);

-- One row per attempt the node accepted, keyed by its lease epoch (job ids and attempt numbers can repeat after the
-- hub was restored from a backup; epochs cannot). `launching` is committed together with `job_accepted`, before the
-- agent is spawned; the process id and start time are recorded right after spawning. An attempt found in
-- `launching`, `running` or `stopping` after a crash is ended (its process tree killed, found by its recorded root or,
-- if the root was not recorded yet, by its marker) and reported `lost`; it is never started again. An attempt stopped
-- while it was being prepared is recorded as `ended` without `accepted_at_ms`, so a repeated `start_job` does not
-- start it. Rows are kept at least as long as the attempt's job directory.
CREATE TABLE launches (
    lease_epoch         INTEGER PRIMARY KEY CHECK (lease_epoch >= 1),
    job                 INTEGER NOT NULL,
    attempt             INTEGER NOT NULL CHECK (attempt >= 1),
    task                TEXT NOT NULL,
    runtime             TEXT NOT NULL,
    state               TEXT NOT NULL CHECK (state IN ('launching', 'running', 'stopping', 'ended', 'lost')),
    -- Resources the attempt holds (JSON array of names).
    resources_json      TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(resources_json)),
    working_dir         TEXT,
    -- The boot during which the attempt was launched: pid and start time are only comparable within one boot.
    boot_id             TEXT NOT NULL,
    -- The value of COLONYCTL_ATTEMPT in the agent's environment (`<node instance>-<lease epoch>`).
    marker              TEXT NOT NULL,
    pid                 INTEGER,
    process_start_time  INTEGER,
    session_id          TEXT,
    stop_requested      INTEGER NOT NULL DEFAULT 0 CHECK (stop_requested IN (0, 1)),
    stop_reason         TEXT CHECK (stop_reason IN ('requested', 'timeout', 'lease_revoked')),
    timeout_s           INTEGER CHECK (timeout_s IS NULL OR timeout_s > 0),
    -- NULL for an attempt that was stopped before it was accepted.
    accepted_at_ms      INTEGER,
    started_at_ms       INTEGER,
    ended_at_ms         INTEGER,
    -- How the attempt ended, as reported in `job_finished`.
    outcome             TEXT CHECK (outcome IN ('completed', 'agent_error', 'infra_error', 'quota_exhausted',
                                                'timeout', 'stopped', 'lost')),
    verdict             TEXT CHECK (verdict IN ('passed', 'failed', 'blocked')),
    exit_code           INTEGER,
    exit_signal         TEXT,
    process_end         TEXT CHECK (process_end IN ('exited', 'interrupted', 'killed', 'not_started', 'unknown')),
    error               TEXT,
    -- 0 when the node gave up ending the process tree; its resources stay busy until the processes are gone.
    tree_gone           INTEGER CHECK (tree_gone IN (0, 1)),
    -- The outbox sequence number of `job_finished`; the attempt is reported as running until it is acknowledged.
    finished_seq        INTEGER,
    CHECK (accepted_at_ms IS NOT NULL OR state = 'ended'),
    CHECK ((pid IS NULL) = (process_start_time IS NULL)),
    CHECK ((state IN ('ended', 'lost')) = (ended_at_ms IS NOT NULL)),
    CHECK (state NOT IN ('ended', 'lost') OR outcome IS NOT NULL),
    CHECK (stop_requested = 1 OR stop_reason IS NULL)
) STRICT, WITHOUT ROWID;

-- Attempts that may still have a process (checked on every start and reported in heartbeats).
CREATE INDEX launches_open ON launches (state) WHERE state IN ('launching', 'running', 'stopping');
-- The attempts of a job, and its highest known lease epoch, for rejecting stale commands.
CREATE INDEX launches_job ON launches (job, attempt, lease_epoch);

-- Job directories (`<data dir>/jobs/<job>-<attempt>-<lease epoch>/`), created while the attempt is prepared and
-- removed after their retention period (never before the attempt's launch record).
CREATE TABLE job_dirs (
    path                TEXT PRIMARY KEY,
    lease_epoch         INTEGER NOT NULL UNIQUE CHECK (lease_epoch >= 1),
    job                 INTEGER NOT NULL,
    attempt             INTEGER NOT NULL CHECK (attempt >= 1),
    created_at_ms       INTEGER NOT NULL,
    -- Size of protocol.ndjson when it was last uploaded, and its digest.
    raw_archive_bytes   INTEGER CHECK (raw_archive_bytes IS NULL OR raw_archive_bytes >= 0),
    raw_archive_sha256  TEXT CHECK (raw_archive_sha256 IS NULL OR length(raw_archive_sha256) = 64),
    keep_until_ms       INTEGER,
    removed_at_ms       INTEGER
) STRICT;
