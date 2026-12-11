-- The start of the actual outbound attempt, including the last retry.
ALTER TABLE messages ADD COLUMN send_attempted_at timestamptz;

-- A legacy in-flight row still has its claim time in updated_at.
UPDATE messages SET send_attempted_at = updated_at
WHERE direction = 'outbound' AND status = 'sending';

DROP INDEX messages_reply_correlation;
CREATE INDEX messages_reply_correlation
    ON messages (peer, COALESCE(send_attempted_at, sent_at))
    WHERE direction = 'outbound'
      AND status IN ('sent', 'submitted', 'unknown', 'sending');
