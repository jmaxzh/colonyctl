-- qarig hub database, schema version 7: code and files of the dispatching machine (M3).

-- Files on their way from the dispatching machine. Complete ones move to blobs; abandoned ones are removed after a
-- day and count against the hub's disk watermark until then.
CREATE TABLE client_uploads (
    sha256         TEXT PRIMARY KEY CHECK (length(sha256) = 64),
    size           INTEGER NOT NULL CHECK (size >= 0),
    received       INTEGER NOT NULL DEFAULT 0 CHECK (received >= 0 AND received <= size),
    created_at_ms  INTEGER NOT NULL,
    updated_at_ms  INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

-- A blob the dispatching machine sent: removed like those of nodes, or after a day when no job was dispatched with it.
ALTER TABLE blobs ADD COLUMN from_client INTEGER NOT NULL DEFAULT 0 CHECK (from_client IN (0, 1));

-- What was sent along with a job.
CREATE TABLE job_files (
    job         INTEGER NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    position    INTEGER NOT NULL CHECK (position >= 0),
    -- `code` is the git bundle of jobs.local_json.
    kind        TEXT NOT NULL CHECK (kind IN ('code', 'file', 'directory')),
    name        TEXT NOT NULL,
    executable  INTEGER NOT NULL DEFAULT 0 CHECK (executable IN (0, 1)),
    sha256      TEXT NOT NULL REFERENCES blobs (sha256),
    size        INTEGER NOT NULL CHECK (size >= 0),
    PRIMARY KEY (job, position)
) STRICT, WITHOUT ROWID;

CREATE INDEX job_files_blob ON job_files (sha256);

-- The code of the dispatching machine a job tests (`LocalCode`).
ALTER TABLE jobs ADD COLUMN local_json TEXT;

-- Files of the dispatching machine expire too, and have no node.
DROP INDEX blobs_stored;
CREATE INDEX blobs_stored ON blobs (sha256) WHERE removed_at_ms IS NULL;
