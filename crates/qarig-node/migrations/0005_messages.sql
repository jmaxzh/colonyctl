-- qarig node database, schema version 5: messages for agents (M3).

-- The messages the node took, each written in the transaction that commits its first `message_result` event. A message
-- that comes a second time is ignored, so none reaches an agent twice.
CREATE TABLE messages (
    id              TEXT PRIMARY KEY,
    lease_epoch     INTEGER NOT NULL CHECK (lease_epoch >= 1),
    received_at_ms  INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
