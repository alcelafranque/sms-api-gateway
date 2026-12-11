-- Existing rows represent the first occurrence of their fingerprint.
ALTER TABLE messages ADD COLUMN inbox_occurrence integer NOT NULL DEFAULT 1;

DROP INDEX messages_inbound_dedup;
CREATE UNIQUE INDEX messages_inbound_dedup
    ON messages (peer, device_received_at, body_sha256, inbox_occurrence)
    WHERE direction = 'inbound';
