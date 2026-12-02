-- Profile customization v2 + Instagram-style followers/following list privacy toggles.

ALTER TABLE account_profiles
    ADD COLUMN IF NOT EXISTS accent_hex TEXT;

ALTER TABLE account_ranking_preferences
    ADD COLUMN IF NOT EXISTS show_followers_list BOOLEAN NOT NULL DEFAULT TRUE,
    ADD COLUMN IF NOT EXISTS show_following_list BOOLEAN NOT NULL DEFAULT TRUE;
