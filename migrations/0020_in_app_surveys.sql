-- Quick in-app pulse surveys (1 response per account per survey_id, with automatic theme snapshot).
CREATE TABLE IF NOT EXISTS survey_responses (
    id BIGSERIAL PRIMARY KEY,
    survey_id TEXT NOT NULL,
    account_id BIGINT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    answers_json JSONB NOT NULL,
    theme_json JSONB NOT NULL DEFAULT '{}'::jsonb,
    comment TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (survey_id, account_id)
);

CREATE INDEX IF NOT EXISTS idx_survey_responses_survey_created
    ON survey_responses (survey_id, created_at DESC);
