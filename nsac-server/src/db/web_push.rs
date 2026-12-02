//! PostgreSQL repository for multi-device W3C Web Push subscriptions.

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{FromRow, PgPool};

use crate::error::ServerError;

/// Maximum number of active browser push subscriptions retained per student account (LRU eviction).
pub const MAX_WEB_PUSH_SUBSCRIPTIONS_PER_ACCOUNT: i64 = 10;

#[derive(Debug, Clone, FromRow)]
pub struct WebPushSubscriptionRecord {
    pub id: i64,
    pub account_id: i64,
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
    pub device_label: String,
    pub browser_family: String,
    pub is_mobile: bool,
    pub is_standalone: bool,
    pub supports_declarative: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub last_success_at: Option<DateTime<Utc>>,
    pub consecutive_failures: i32,
}

/// Safe public summary returned to the Settings UI (never exposes `p256dh` or `auth`).
#[derive(Debug, Clone, Serialize)]
pub struct WebPushSubscriptionSummary {
    pub id: i64,
    pub endpoint_hash: String,
    pub device_label: String,
    pub browser_family: String,
    pub is_mobile: bool,
    pub is_standalone: bool,
    pub supports_declarative: bool,
    pub updated_at: String,
    pub last_success_at: Option<String>,
}

impl WebPushSubscriptionRecord {
    pub fn to_summary(&self) -> WebPushSubscriptionSummary {
        WebPushSubscriptionSummary {
            id: self.id,
            endpoint_hash: crate::db::auth::sha256_hex(&self.endpoint),
            device_label: self.device_label.clone(),
            browser_family: self.browser_family.clone(),
            is_mobile: self.is_mobile,
            is_standalone: self.is_standalone,
            supports_declarative: self.supports_declarative,
            updated_at: self.updated_at.to_rfc3339(),
            last_success_at: self.last_success_at.map(|ts| ts.to_rfc3339()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct UpsertWebPushSubscription<'a> {
    pub account_id: i64,
    pub endpoint: &'a str,
    pub p256dh: &'a str,
    pub auth: &'a str,
    pub device_label: &'a str,
    pub browser_family: &'a str,
    pub is_mobile: bool,
    pub is_standalone: bool,
    pub supports_declarative: bool,
    pub now: DateTime<Utc>,
}

#[derive(Clone)]
pub struct WebPushRepo {
    pool: PgPool,
}

impl WebPushRepo {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub async fn upsert_subscription(
        &self,
        input: UpsertWebPushSubscription<'_>,
    ) -> Result<WebPushSubscriptionRecord, ServerError> {
        let rec = sqlx::query_as::<_, WebPushSubscriptionRecord>(
            r#"
            INSERT INTO web_push_subscriptions (
                account_id,
                endpoint,
                p256dh,
                auth,
                device_label,
                browser_family,
                is_mobile,
                is_standalone,
                supports_declarative,
                created_at,
                updated_at,
                consecutive_failures
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $10, 0)
            ON CONFLICT (endpoint) DO UPDATE SET
                account_id = EXCLUDED.account_id,
                p256dh = EXCLUDED.p256dh,
                auth = EXCLUDED.auth,
                device_label = EXCLUDED.device_label,
                browser_family = EXCLUDED.browser_family,
                is_mobile = EXCLUDED.is_mobile,
                is_standalone = EXCLUDED.is_standalone,
                supports_declarative = EXCLUDED.supports_declarative,
                updated_at = EXCLUDED.updated_at,
                consecutive_failures = 0
            RETURNING
                id, account_id, endpoint, p256dh, auth,
                device_label, browser_family, is_mobile, is_standalone, supports_declarative,
                created_at, updated_at, last_success_at, consecutive_failures
            "#,
        )
        .bind(input.account_id)
        .bind(input.endpoint)
        .bind(input.p256dh)
        .bind(input.auth)
        .bind(input.device_label)
        .bind(input.browser_family)
        .bind(input.is_mobile)
        .bind(input.is_standalone)
        .bind(input.supports_declarative)
        .bind(input.now)
        .fetch_one(&self.pool)
        .await?;

        // Enforce bounded LRU cap per account.
        sqlx::query(
            r#"
            DELETE FROM web_push_subscriptions
            WHERE account_id = $1
              AND id NOT IN (
                  SELECT id
                  FROM web_push_subscriptions
                  WHERE account_id = $1
                  ORDER BY updated_at DESC, id DESC
                  LIMIT $2
              )
            "#,
        )
        .bind(input.account_id)
        .bind(MAX_WEB_PUSH_SUBSCRIPTIONS_PER_ACCOUNT)
        .execute(&self.pool)
        .await?;

        Ok(rec)
    }

    pub async fn list_for_account(
        &self,
        account_id: i64,
    ) -> Result<Vec<WebPushSubscriptionRecord>, ServerError> {
        let rows = sqlx::query_as::<_, WebPushSubscriptionRecord>(
            r#"
            SELECT
                id, account_id, endpoint, p256dh, auth,
                device_label, browser_family, is_mobile, is_standalone, supports_declarative,
                created_at, updated_at, last_success_at, consecutive_failures
            FROM web_push_subscriptions
            WHERE account_id = $1
            ORDER BY updated_at DESC, id DESC
            "#,
        )
        .bind(account_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    pub async fn delete_by_endpoint(
        &self,
        account_id: i64,
        endpoint: &str,
    ) -> Result<bool, ServerError> {
        let res = sqlx::query(
            r#"
            DELETE FROM web_push_subscriptions
            WHERE account_id = $1 AND endpoint = $2
            "#,
        )
        .bind(account_id)
        .bind(endpoint)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn delete_by_id(&self, account_id: i64, id: i64) -> Result<bool, ServerError> {
        let res = sqlx::query(
            r#"
            DELETE FROM web_push_subscriptions
            WHERE account_id = $1 AND id = $2
            "#,
        )
        .bind(account_id)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn delete_by_endpoint_any(&self, endpoint: &str) -> Result<bool, ServerError> {
        let res = sqlx::query("DELETE FROM web_push_subscriptions WHERE endpoint = $1")
            .bind(endpoint)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn mark_delivery_success(
        &self,
        subscription_id: i64,
        now: DateTime<Utc>,
    ) -> Result<(), ServerError> {
        sqlx::query(
            r#"
            UPDATE web_push_subscriptions
            SET last_success_at = $2, consecutive_failures = 0
            WHERE id = $1
            "#,
        )
        .bind(subscription_id)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn mark_delivery_failure(&self, subscription_id: i64) -> Result<(), ServerError> {
        sqlx::query(
            r#"
            UPDATE web_push_subscriptions
            SET consecutive_failures = consecutive_failures + 1
            WHERE id = $1
            "#,
        )
        .bind(subscription_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Lists Web Push subscriptions for all active students in `class_code` (excluding `exclude_account_id`)
    /// whose `announcements_enabled` preference is TRUE (default).
    pub async fn list_announcement_targets(
        &self,
        class_code: &str,
        exclude_account_id: i64,
    ) -> Result<Vec<WebPushSubscriptionRecord>, ServerError> {
        let rows = sqlx::query_as::<_, WebPushSubscriptionRecord>(
            r#"
            SELECT
                s.id, s.account_id, s.endpoint, s.p256dh, s.auth,
                s.device_label, s.browser_family, s.is_mobile, s.is_standalone, s.supports_declarative,
                s.created_at, s.updated_at, s.last_success_at, s.consecutive_failures
            FROM web_push_subscriptions s
            INNER JOIN accounts a ON a.id = s.account_id
            LEFT JOIN account_notification_preferences p ON p.account_id = a.id
            WHERE a.active = TRUE
              AND UPPER(a.class_code) = UPPER($1)
              AND a.id <> $2
              AND COALESCE(p.announcements_enabled, TRUE) = TRUE
            "#,
        )
        .bind(class_code)
        .bind(exclude_account_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Lists Web Push subscriptions for classmates eligible for room chat / off-topic push.
    pub async fn list_room_chat_targets(
        &self,
        class_code: &str,
        exclude_account_id: i64,
        channel_kind: &str,
        reply_target_account_id: Option<i64>,
    ) -> Result<Vec<WebPushSubscriptionRecord>, ServerError> {
        let rows = sqlx::query_as::<_, WebPushSubscriptionRecord>(
            r#"
            SELECT
                s.id, s.account_id, s.endpoint, s.p256dh, s.auth,
                s.device_label, s.browser_family, s.is_mobile, s.is_standalone, s.supports_declarative,
                s.created_at, s.updated_at, s.last_success_at, s.consecutive_failures
            FROM web_push_subscriptions s
            INNER JOIN accounts a ON a.id = s.account_id
            LEFT JOIN account_notification_preferences p ON p.account_id = a.id
            WHERE a.active = TRUE
              AND UPPER(a.class_code) = UPPER($1)
              AND a.id <> $2
              AND (
                  ($3 = 'off_topic' AND (
                      COALESCE(p.room_offtopic_mode, 'muted') = 'all'
                      OR (COALESCE(p.room_offtopic_mode, 'muted') = 'mentions' AND a.id = $4)
                  ))
                  OR
                  ($3 <> 'off_topic' AND (
                      COALESCE(p.room_chat_mode, 'mentions') = 'all'
                      OR (COALESCE(p.room_chat_mode, 'mentions') = 'mentions' AND a.id = $4)
                  ))
              )
            "#,
        )
        .bind(class_code)
        .bind(exclude_account_id)
        .bind(channel_kind)
        .bind(reply_target_account_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Lists Web Push subscriptions for all active students (excluding `exclude_account_id`)
    /// whose `dev_announcements_enabled` preference is TRUE (for developer announcements).
    pub async fn list_dev_announcement_targets(
        &self,
        exclude_account_id: i64,
    ) -> Result<Vec<WebPushSubscriptionRecord>, ServerError> {
        let rows = sqlx::query_as::<_, WebPushSubscriptionRecord>(
            r#"
            SELECT
                s.id, s.account_id, s.endpoint, s.p256dh, s.auth,
                s.device_label, s.browser_family, s.is_mobile, s.is_standalone, s.supports_declarative,
                s.created_at, s.updated_at, s.last_success_at, s.consecutive_failures
            FROM web_push_subscriptions s
            INNER JOIN accounts a ON a.id = s.account_id
            LEFT JOIN account_notification_preferences p ON p.account_id = a.id
            WHERE a.active = TRUE
              AND a.id <> $1
              AND COALESCE(p.dev_announcements_enabled, TRUE) = TRUE
            "#,
        )
        .bind(exclude_account_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }
}
