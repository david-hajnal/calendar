ALTER TABLE delete_intent ADD COLUMN decided_at INTEGER;

CREATE INDEX IF NOT EXISTS idx_delete_intent_user_state_expiry
    ON delete_intent(user_id, confirmation_state, expires_at);
