-- colonyctl hub database, schema version 3: indexes for queries that run for every job view, every batch of usage events
-- or every second while the hub holds its only connection.

-- The last `message` step of an attempt. Without it, an attempt that wrote no message for a long time had all its steps
-- read, with their payloads, each time its view was built.
CREATE INDEX steps_messages ON steps (job, attempt, seq) WHERE kind = 'message';

-- The events of an attempt that its node had to drop, which usage reconciliation counts.
CREATE INDEX node_events_dropped ON node_events (job, attempt) WHERE kind = 'dropped';

-- The latest stop request of a job, for its view.
CREATE INDEX stop_requests_job ON stop_requests (job);
