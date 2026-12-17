DROP INDEX IF EXISTS idx_delete_intent_user_state_expiry;
ALTER TABLE delete_intent DROP COLUMN decided_at;
