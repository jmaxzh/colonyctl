-- qarig hub database, schema version 5: checks, their results and evidence (M3).

-- What a job was asked to find out, one by one (`DispatchRequest.checks`).
CREATE TABLE job_checks (
    job       INTEGER NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    position  INTEGER NOT NULL CHECK (position >= 0),
    check_id  TEXT NOT NULL,
    title     TEXT NOT NULL,
    PRIMARY KEY (job, check_id)
) STRICT, WITHOUT ROWID;

-- Every report of a result (`check_result` events), never changed. The latest report of a check counts: the one with the
-- highest `report`, which the node counts per attempt.
CREATE TABLE check_results (
    job             INTEGER NOT NULL,
    attempt         INTEGER NOT NULL,
    report          INTEGER NOT NULL CHECK (report >= 1),
    check_id        TEXT NOT NULL,
    -- Given for a check the agent added; NULL for one of job_checks and for later reports of an added one.
    title           TEXT,
    status          TEXT NOT NULL CHECK (status IN ('passed', 'failed', 'blocked', 'not_tested')),
    -- For a failed check: how the version before the change does.
    baseline        TEXT CHECK (baseline IN ('passed', 'failed', 'not_compared')),
    -- Written by the agent. Untrusted.
    observation     TEXT NOT NULL,
    -- The commit checked out at the time, a full object id, and whether there were changes that are not committed.
    git_commit      TEXT,
    changed_files   INTEGER CHECK (changed_files IN (0, 1)),
    node_at_ms      INTEGER NOT NULL,
    received_at_ms  INTEGER NOT NULL,
    PRIMARY KEY (job, attempt, report),
    FOREIGN KEY (job, attempt) REFERENCES attempts (job, attempt) ON DELETE CASCADE,
    CHECK (baseline IS NULL OR status = 'failed')
) STRICT, WITHOUT ROWID;

-- The files shown as evidence for a report. A file is there once `blobs` has it: it arrives after the report.
CREATE TABLE check_evidence (
    job          INTEGER NOT NULL,
    attempt      INTEGER NOT NULL,
    report       INTEGER NOT NULL,
    position     INTEGER NOT NULL CHECK (position >= 0),
    name         TEXT NOT NULL,
    -- Written by the agent. Untrusted.
    description  TEXT NOT NULL,
    sha256       TEXT NOT NULL CHECK (length(sha256) = 64),
    size         INTEGER NOT NULL CHECK (size >= 0),
    media_type   TEXT,
    PRIMARY KEY (job, attempt, report, position),
    FOREIGN KEY (job, attempt, report) REFERENCES check_results (job, attempt, report) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;

CREATE INDEX check_evidence_sha256 ON check_evidence (sha256);

-- Results changed by whoever checked them. The latest row of a check counts; the agent's result stays in check_results.
CREATE TABLE check_reviews (
    id         INTEGER PRIMARY KEY,
    job        INTEGER NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    check_id   TEXT NOT NULL,
    status     TEXT NOT NULL CHECK (status IN ('passed', 'failed', 'blocked', 'not_tested')),
    reason     TEXT NOT NULL,
    -- `<kind>:<session id>` or `<kind>`.
    by_whom    TEXT NOT NULL,
    at_ms      INTEGER NOT NULL
) STRICT;

CREATE INDEX check_reviews_job ON check_reviews (job, check_id, id);

-- Where each check stood when the node ended the attempt (`job_finished.checks`): shows a result the hub does not have,
-- for example after it was restored from a backup.
ALTER TABLE attempts ADD COLUMN checks_json TEXT CHECK (checks_json IS NULL OR json_valid(checks_json));

-- The verdict that follows from the checks with the changed results; NULL while none was changed. `verdict` stays what
-- the job ended with.
ALTER TABLE jobs ADD COLUMN reviewed_verdict TEXT CHECK (reviewed_verdict IN ('passed', 'failed', 'blocked'));
