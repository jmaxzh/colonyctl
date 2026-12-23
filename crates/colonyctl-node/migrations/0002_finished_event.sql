-- colonyctl node database, schema version 2.
--
-- The `job_finished` event of an ended attempt exactly as it was committed (verdict summary, error and duration
-- included), so that a repeated `start_job` for an ended attempt sends the same report again with a new sequence
-- number (docs/protocol.md §7.3).
ALTER TABLE launches ADD COLUMN finished_json TEXT CHECK (finished_json IS NULL OR json_valid(finished_json));
