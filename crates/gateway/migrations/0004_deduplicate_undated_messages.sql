ALTER TABLE messages
    ADD COLUMN unparsed_device_time text NOT NULL DEFAULT '',
    ADD COLUMN inbox_removed_at timestamptz;

DROP INDEX messages_inbound_dedup;
CREATE UNIQUE INDEX messages_inbound_dedup
    ON messages (
        peer, COALESCE(device_received_at, '-infinity'::timestamp),
        unparsed_device_time, body_sha256, inbox_occurrence
    )
    WHERE direction = 'inbound'
      AND (device_received_at IS NOT NULL OR inbox_removed_at IS NULL);
