-- Dev announcements v2: structured release metadata, pinned comments, and threaded replies.

ALTER TABLE dev_announcements
    ADD COLUMN IF NOT EXISTS version_tag TEXT,
    ADD COLUMN IF NOT EXISTS highlights JSONB NOT NULL DEFAULT '[]'::jsonb;

ALTER TABLE dev_announcement_comments
    ADD COLUMN IF NOT EXISTS pinned BOOLEAN NOT NULL DEFAULT FALSE,
    ADD COLUMN IF NOT EXISTS reply_to_comment_id BIGINT REFERENCES dev_announcement_comments(id) ON DELETE SET NULL;

CREATE INDEX IF NOT EXISTS idx_dev_announcement_comments_pinned
    ON dev_announcement_comments (announcement_id, pinned DESC, created_at ASC)
    WHERE deleted_at IS NULL;
