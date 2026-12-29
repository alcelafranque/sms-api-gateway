-- Messages an app may have accepted over the last 24 hours. NULL follows
-- outbound.daily_quota; 0 means unlimited.
ALTER TABLE apps ADD COLUMN daily_quota integer CHECK (daily_quota >= 0);
