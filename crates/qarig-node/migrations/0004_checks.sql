-- qarig node database, schema version 4: files agents showed as evidence for checks (M3).

-- One row per file, written in the transaction that commits the `check_result` event naming it. The copy lies in the job
-- directory (`evidence/<sha256>`) until that is removed.
CREATE TABLE evidence (
    lease_epoch  INTEGER NOT NULL CHECK (lease_epoch >= 1),
    sha256       TEXT NOT NULL CHECK (length(sha256) = 64),
    -- The name reported with the `file` artifact.
    name         TEXT NOT NULL,
    media_type   TEXT,
    size         INTEGER NOT NULL CHECK (size >= 0),
    -- 1 once the hub has it.
    uploaded     INTEGER NOT NULL DEFAULT 0 CHECK (uploaded IN (0, 1)),
    PRIMARY KEY (lease_epoch, sha256, name)
) STRICT, WITHOUT ROWID;

-- As for the other files of an attempt; `nothing` until a check names one.
ALTER TABLE job_dirs ADD COLUMN evidence_state TEXT NOT NULL DEFAULT 'nothing'
    CHECK (evidence_state IN ('pending', 'uploaded', 'nothing'));
