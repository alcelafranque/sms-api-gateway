-- Existing rows represent the first occurrence of their fingerprint, and
-- all of them carry a parsed device time.
ALTER TABLE messages
    ADD COLUMN inbox_occurrence integer NOT NULL DEFAULT 1,
    ADD COLUMN unparsed_device_time text NOT NULL DEFAULT '',
    ADD COLUMN inbox_removed_at timestamptz;

-- A message without a readable device time is identified by the raw value
-- the device reported, and only while it is in the device inbox: once it
-- is removed, a new SMS can carry the same fingerprint.
DROP INDEX messages_inbound_dedup;
CREATE UNIQUE INDEX messages_inbound_dedup
    ON messages (
        peer, COALESCE(device_received_at, '-infinity'::timestamp),
        unparsed_device_time, body_sha256, inbox_occurrence
    )
    WHERE direction = 'inbound'
      AND (device_received_at IS NOT NULL OR inbox_removed_at IS NULL);

-- Every inbox scan releases the undated occurrences it no longer lists.
-- They are few, unlike the inbound messages kept for months.
CREATE INDEX messages_inbound_undated
    ON messages (peer, unparsed_device_time, body_sha256, inbox_occurrence)
    WHERE direction = 'inbound' AND device_received_at IS NULL
      AND inbox_removed_at IS NULL;
