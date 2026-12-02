-- Adaptive Monet profile themes & idempotent theme copy tracking (Expand-Contract).

ALTER TABLE account_profiles
    ADD COLUMN IF NOT EXISTS theme_enabled BOOLEAN NOT NULL DEFAULT FALSE,
    ADD COLUMN IF NOT EXISTS theme_source TEXT NULL
        CHECK (theme_source IS NULL OR theme_source IN ('theme', 'banner', 'avatar')),
    ADD COLUMN IF NOT EXISTS profile_theme_json JSONB NULL,
    ADD COLUMN IF NOT EXISTS allow_theme_copy BOOLEAN NOT NULL DEFAULT TRUE,
    ADD COLUMN IF NOT EXISTS theme_copies_count INTEGER NOT NULL DEFAULT 0;

-- Backfill existing rows that already had a legacy accent_hex.
UPDATE account_profiles
SET theme_enabled = TRUE,
    theme_source = 'theme',
    profile_theme_json = jsonb_build_object(
        'v', 1,
        'seed_hex', accent_hex,
        'palette_style', 'fidelity',
        'contrast_level', 0.0,
        'chroma_scale', 1.0,
        'hue_shift', 0.0,
        'tone_shift', 0.0,
        'harmonize_grades', true
    )
WHERE accent_hex IS NOT NULL
  AND profile_theme_json IS NULL;

-- Idempotent deduplication of theme copies/adoptions (prevents counter spam).
CREATE TABLE IF NOT EXISTS profile_theme_copies (
    owner_account_id BIGINT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    copier_account_id BIGINT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    copied_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (owner_account_id, copier_account_id),
    CHECK (owner_account_id <> copier_account_id)
);

CREATE INDEX IF NOT EXISTS idx_profile_theme_copies_owner
    ON profile_theme_copies (owner_account_id);
