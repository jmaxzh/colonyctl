-- colonyctl node database, schema version 3: git worktrees for jobs, and what of a job directory was uploaded (M2).
--
-- `launches` stays as it is: it is what keeps an attempt from running twice, and its rows are not removed with the
-- directories. An attempt with `launches.accepted_at_ms` has used its worktree; one without has not.

-- Worktrees the node created for `git_worktree` workspaces. The row is written before the directory exists and deleted
-- once the directory is gone, so nothing colonyctl created is forgotten, and nothing else is ever removed: a directory
-- without a row here is not colonyctl's.
CREATE TABLE worktrees (
    -- `<worktree_root>/<repo>-<job>-<lease epoch>`, absolute, in the form the agent gets as its working directory.
    path               TEXT PRIMARY KEY,
    -- The repository's name in node.toml (`[repos.<name>]`).
    repo               TEXT NOT NULL,
    -- The attempt it was created for. Later jobs may use the directory too (as a `directory` workspace).
    lease_epoch        INTEGER NOT NULL UNIQUE CHECK (lease_epoch >= 1),
    -- The commit checked out, a full object id; NULL while it is being created.
    git_commit         TEXT,
    -- The git process that works on the directory, while one does. As for `launches`, pid and start time are only
    -- comparable within one boot. After a crash the node ends this process before it touches the directory.
    git_pid            INTEGER,
    git_start_time     INTEGER,
    boot_id            TEXT,
    -- creating: from before `git worktree add` until the commit is checked out; what is there after a crash is
    -- unfinished. ready: checked out. removing: being deleted; after a crash the deletion goes on.
    state              TEXT NOT NULL CHECK (state IN ('creating', 'ready', 'removing')),
    created_at_ms      INTEGER NOT NULL,
    ready_at_ms        INTEGER,
    removing_at_ms     INTEGER,
    -- When the node last looked whether the worktree can be removed, and why it stays although it is old enough;
    -- NULL when nothing but its age keeps it. `colonyctl doctor` lists the reasons.
    checked_at_ms      INTEGER,
    kept_reason        TEXT,
    CHECK ((git_pid IS NULL) = (git_start_time IS NULL)),
    CHECK (git_pid IS NULL OR boot_id IS NOT NULL),
    CHECK (state <> 'ready' OR (git_commit IS NOT NULL AND ready_at_ms IS NOT NULL)),
    CHECK ((state = 'removing') = (removing_at_ms IS NOT NULL))
) STRICT;

-- Per file `collect` asks for: `pending` until the hub has it, `uploaded` once it has, `nothing` when the attempt left
-- nothing of the kind to upload. A job directory is only removed early when none is pending.
ALTER TABLE job_dirs ADD COLUMN raw_output_state TEXT NOT NULL DEFAULT 'pending'
    CHECK (raw_output_state IN ('pending', 'uploaded', 'nothing'));
ALTER TABLE job_dirs ADD COLUMN transcript_state TEXT NOT NULL DEFAULT 'pending'
    CHECK (transcript_state IN ('pending', 'uploaded', 'nothing'));
ALTER TABLE job_dirs ADD COLUMN otel_state TEXT NOT NULL DEFAULT 'pending'
    CHECK (otel_state IN ('pending', 'uploaded', 'nothing'));

-- The raw archive's digest is recorded once it was uploaded.
UPDATE job_dirs SET raw_output_state = 'uploaded' WHERE raw_archive_sha256 IS NOT NULL;
