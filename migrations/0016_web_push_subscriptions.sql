-- Multi-device W3C Web Push subscriptions (Safari iOS/iPadOS/macOS, Chrome, Firefox, Edge, etc.).
-- Startup-only migration (ZERO runtime DDL — ARCH-01).

CREATE TABLE IF NOT EXISTS web_push_subscriptions (
    id BIGSERIAL PRIMARY KEY,
    account_id BIGINT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    endpoint TEXT NOT NULL UNIQUE,
    p256dh TEXT NOT NULL,
    auth TEXT NOT NULL,
    device_label TEXT NOT NULL DEFAULT '',
    browser_family TEXT NOT NULL DEFAULT 'unknown',
    is_mobile BOOLEAN NOT NULL DEFAULT FALSE,
    is_standalone BOOLEAN NOT NULL DEFAULT FALSE,
    supports_declarative BOOLEAN NOT NULL DEFAULT FALSE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    last_success_at TIMESTAMPTZ NULL,
    consecutive_failures INT NOT NULL DEFAULT 0 CHECK (consecutive_failures >= 0)
);

CREATE INDEX IF NOT EXISTS idx_web_push_subscriptions_account
    ON web_push_subscriptions (account_id, updated_at DESC);
