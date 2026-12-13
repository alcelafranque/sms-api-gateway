-- Deleting a message sets the message_id of its webhook deliveries to NULL.
-- Without this index, every message deleted by the retention job scans the
-- whole webhook_deliveries table.
CREATE INDEX webhook_deliveries_message_id
    ON webhook_deliveries (message_id) WHERE message_id IS NOT NULL;

-- Texts not purged yet, by age, for the retention job. A row leaves these
-- indexes once its text is purged, so later runs do not walk the rows
-- already purged.
CREATE INDEX messages_body_retention
    ON messages (created_at) WHERE body IS NOT NULL;
CREATE INDEX webhook_deliveries_text_retention
    ON webhook_deliveries (created_at) WHERE payload #>> '{data,text}' IS NOT NULL;
