-- Add granular notification preferences for developer announcements, direct messages, and social follows.
ALTER TABLE account_notification_preferences
    ADD COLUMN IF NOT EXISTS dev_announcements_enabled BOOLEAN NOT NULL DEFAULT TRUE,
    ADD COLUMN IF NOT EXISTS social_messages_enabled   BOOLEAN NOT NULL DEFAULT TRUE,
    ADD COLUMN IF NOT EXISTS social_follows_enabled    BOOLEAN NOT NULL DEFAULT TRUE;

-- Preserve prior opt-out state for accounts that previously disabled social notifications.
UPDATE account_notification_preferences
SET social_messages_enabled = FALSE,
    social_follows_enabled  = FALSE
WHERE social_enabled = FALSE;
