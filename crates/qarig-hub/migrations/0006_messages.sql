-- qarig hub database, schema version 6: questions, messages and continued jobs (M3).

-- What agents asked (`question` events). A question is open until the agent got the answer or its job ended.
CREATE TABLE job_questions (
    job             INTEGER NOT NULL,
    attempt         INTEGER NOT NULL,
    question        INTEGER NOT NULL CHECK (question >= 1),
    -- Written by the agent. Untrusted.
    text            TEXT NOT NULL,
    tried           TEXT,
    asked_at_ms     INTEGER NOT NULL,
    closed_at_ms    INTEGER,
    outcome         TEXT CHECK (outcome IN ('answered', 'unanswered')),
    -- How long the attempt waited, by the node's clock: its timeout is that much later.
    waited_ms       INTEGER NOT NULL DEFAULT 0 CHECK (waited_ms >= 0),
    PRIMARY KEY (job, attempt, question),
    FOREIGN KEY (job, attempt) REFERENCES attempts (job, attempt) ON DELETE CASCADE,
    CHECK ((closed_at_ms IS NULL) = (outcome IS NULL))
) STRICT, WITHOUT ROWID;

CREATE INDEX job_questions_open ON job_questions (job) WHERE closed_at_ms IS NULL;

-- Messages for agents. Sent once; what became of them comes from the node (`message_result`).
CREATE TABLE job_messages (
    id                 TEXT PRIMARY KEY,
    job                INTEGER NOT NULL,
    attempt            INTEGER NOT NULL,
    node               TEXT NOT NULL,
    -- The question it answers.
    question           INTEGER,
    text               TEXT NOT NULL,
    state              TEXT NOT NULL CHECK (state IN ('sent', 'received', 'delivered', 'failed', 'unknown')),
    detail             TEXT,
    -- `<kind>:<session id>` or `<kind>`.
    by_whom            TEXT NOT NULL,
    client_request_id  TEXT UNIQUE,
    sent_at_ms         INTEGER NOT NULL,
    changed_at_ms      INTEGER NOT NULL,
    FOREIGN KEY (job, attempt) REFERENCES attempts (job, attempt) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;

CREATE INDEX job_messages_job ON job_messages (job);
CREATE INDEX job_messages_undecided ON job_messages (node) WHERE state IN ('sent', 'received');

-- What woke whoever waits for a job, in the order it happened: the id is the cursor of `wait`.
CREATE TABLE job_attention (
    id     INTEGER PRIMARY KEY AUTOINCREMENT,
    job    INTEGER NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    kind   TEXT NOT NULL CHECK (kind IN ('question', 'quiet', 'offline')),
    at_ms  INTEGER NOT NULL
) STRICT;

CREATE INDEX job_attention_job ON job_attention (job, id);

-- The attempt whose work a job goes on from, and how.
ALTER TABLE jobs ADD COLUMN continues_job INTEGER REFERENCES jobs (id) ON DELETE SET NULL;
ALTER TABLE jobs ADD COLUMN continues_attempt INTEGER;
ALTER TABLE jobs ADD COLUMN continues_new_session INTEGER CHECK (continues_new_session IN (0, 1));
ALTER TABLE jobs ADD COLUMN continues_ref TEXT;
