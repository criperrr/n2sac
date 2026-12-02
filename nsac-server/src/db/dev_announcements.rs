//! Global developer announcements repository (posts, author identity, changelog metadata,
//! reactions, polls, and threaded/pinned comments).

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{FromRow, PgPool};

use crate::db::ranking::AccountTagBadge;
use crate::error::ServerError;

#[derive(Debug, Clone, Serialize)]
pub struct DevAnnouncementReaction {
    pub emoji: String,
    pub count: i64,
    pub reacted_by_me: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DevAnnouncementPollOption {
    pub id: i64,
    pub label: String,
    pub votes: i64,
    pub voted_by_me: bool,
}

#[derive(Debug, Clone, FromRow)]
struct DevAnnouncementCommentSqlRow {
    id: i64,
    announcement_id: i64,
    account_id: i64,
    author_name: String,
    author_role: String,
    avatar_version: Option<i64>,
    can_open_profile: bool,
    body: String,
    pinned: bool,
    reply_to_comment_id: Option<i64>,
    reply_to_author_name: Option<String>,
    reply_to_preview: Option<String>,
    is_mine: bool,
    created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DevAnnouncementComment {
    pub id: i64,
    pub announcement_id: i64,
    pub account_id: i64,
    pub author_name: String,
    pub author_avatar_url: Option<String>,
    pub author_role: String,
    pub author_tags: Vec<AccountTagBadge>,
    pub author_can_open_profile: bool,
    pub body: String,
    pub pinned: bool,
    pub reply_to_comment_id: Option<i64>,
    pub reply_to_author_name: Option<String>,
    pub reply_to_preview: Option<String>,
    pub is_mine: bool,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow)]
struct DevAnnouncementBaseRow {
    id: i64,
    author_account_id: i64,
    author_name: String,
    author_role: String,
    avatar_version: Option<i64>,
    can_open_profile: bool,
    title: String,
    body: String,
    tag: String,
    version_tag: Option<String>,
    highlights: sqlx::types::Json<Vec<String>>,
    pinned: bool,
    image_data_url: Option<String>,
    read_by_me: bool,
    read_count: i64,
    comment_count: i64,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DevAnnouncementRow {
    pub id: i64,
    pub author_account_id: i64,
    pub author_name: String,
    pub author_avatar_url: Option<String>,
    pub author_role: String,
    pub author_tags: Vec<AccountTagBadge>,
    pub author_can_open_profile: bool,
    pub title: String,
    pub body: String,
    pub tag: String,
    pub version_tag: Option<String>,
    pub highlights: Vec<String>,
    pub pinned: bool,
    pub image_data_url: Option<String>,
    pub read_by_me: bool,
    pub read_count: i64,
    pub comment_count: i64,
    pub reactions: Vec<DevAnnouncementReaction>,
    pub poll_options: Vec<DevAnnouncementPollOption>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct UpdateDevAnnouncementParams<'a> {
    pub title: Option<&'a str>,
    pub body: Option<&'a str>,
    pub tag: Option<&'a str>,
    pub version_tag: Option<Option<&'a str>>,
    pub highlights: Option<Vec<String>>,
    pub pinned: Option<bool>,
    pub image_data_url: Option<Option<&'a str>>,
}

#[derive(FromRow)]
struct AccountTagRow {
    account_id: i64,
    slug: String,
    label: String,
    description: String,
    color_hex: String,
    priority: i16,
}

fn format_avatar_url(account_id: i64, avatar_version: Option<i64>) -> Option<String> {
    avatar_version.map(|v| format!("/api/v1/profiles/{account_id}/avatar?v={v}"))
}

#[derive(Clone)]
pub struct DevAnnouncementRepo {
    pool: PgPool,
}

impl DevAnnouncementRepo {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub async fn get_platform_role(&self, account_id: i64) -> Result<String, ServerError> {
        let role: Option<String> = sqlx::query_scalar(
            "SELECT platform_role FROM accounts WHERE id = $1",
        )
        .bind(account_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| ServerError::internal(format!("DB error: {e}")))?;

        Ok(role.unwrap_or_else(|| "user".to_string()))
    }

    pub async fn fetch_tags_for_accounts(
        &self,
        account_ids: &[i64],
    ) -> Result<HashMap<i64, Vec<AccountTagBadge>>, ServerError> {
        if account_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let rows = sqlx::query_as::<_, AccountTagRow>(
            r#"
            SELECT
                at.account_id,
                td.slug,
                td.label,
                td.description,
                td.color_hex,
                td.priority
            FROM account_tags at
            JOIN tag_definitions td ON td.slug = at.tag_slug
            WHERE at.account_id = ANY($1)
            ORDER BY td.priority DESC, td.slug ASC
            "#,
        )
        .bind(account_ids)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| ServerError::internal(format!("DB error: {e}")))?;

        let mut map: HashMap<i64, Vec<AccountTagBadge>> = HashMap::new();
        for row in rows {
            map.entry(row.account_id).or_default().push(AccountTagBadge {
                slug: row.slug,
                label: row.label,
                description: row.description,
                color_hex: row.color_hex,
                priority: row.priority,
            });
        }
        Ok(map)
    }

    pub async fn list_for_account(
        &self,
        account_id: i64,
        limit: i64,
    ) -> Result<Vec<DevAnnouncementRow>, ServerError> {
        let limit = limit.clamp(1, 100);
        let base_rows = sqlx::query_as::<_, DevAnnouncementBaseRow>(
            r#"
            SELECT
                da.id,
                da.author_account_id,
                COALESCE(
                    NULLIF(TRIM(ap.display_name), ''),
                    NULLIF(TRIM(a.verified_official_name), ''),
                    a.nsac_email
                ) AS author_name,
                a.platform_role AS author_role,
                CASE
                    WHEN ap.avatar_data_url IS NOT NULL
                         AND (
                             a.platform_role = 'dev'
                             OR (
                                 COALESCE(rp.invisible, FALSE) = FALSE
                                 AND COALESCE(rp.hide_name, FALSE) = FALSE
                                 AND COALESCE(rp.show_avatar, FALSE) = TRUE
                             )
                         )
                    THEN EXTRACT(EPOCH FROM ap.updated_at)::bigint
                END AS avatar_version,
                (
                    a.id = $1
                    OR COALESCE(rp.invisible, FALSE) = FALSE
                        AND (
                            (COALESCE(rp.opted_in, FALSE) = TRUE AND COALESCE(rp.hide_name, FALSE) = FALSE)
                            OR (COALESCE(rp.discoverable, FALSE) = TRUE AND COALESCE(rp.public_profile, FALSE) = TRUE)
                        )
                ) AS can_open_profile,
                da.title,
                da.body,
                da.tag,
                da.version_tag,
                da.highlights,
                da.pinned,
                da.image_data_url,
                (dar.account_id IS NOT NULL) AS read_by_me,
                (
                    SELECT COUNT(*)::BIGINT
                    FROM dev_announcement_reads r2
                    WHERE r2.announcement_id = da.id
                ) AS read_count,
                (
                    SELECT COUNT(*)::BIGINT
                    FROM dev_announcement_comments dac
                    WHERE dac.announcement_id = da.id AND dac.deleted_at IS NULL
                ) AS comment_count,
                da.created_at,
                da.updated_at
            FROM dev_announcements da
            JOIN accounts a ON a.id = da.author_account_id
            LEFT JOIN account_profiles ap ON ap.account_id = a.id
            LEFT JOIN account_ranking_preferences rp ON rp.account_id = a.id
            LEFT JOIN dev_announcement_reads dar
                ON dar.announcement_id = da.id AND dar.account_id = $1
            WHERE da.deleted_at IS NULL
            ORDER BY da.pinned DESC, da.created_at DESC
            LIMIT $2
            "#,
        )
        .bind(account_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| ServerError::internal(format!("DB error: {e}")))?;

        if base_rows.is_empty() {
            return Ok(Vec::new());
        }

        let ids: Vec<i64> = base_rows.iter().map(|r| r.id).collect();
        let author_ids: Vec<i64> = base_rows
            .iter()
            .map(|r| r.author_account_id)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();

        let (mut reactions_map, mut polls_map, tags_map) = tokio::try_join!(
            self.fetch_reactions_map(&ids, account_id),
            self.fetch_polls_map(&ids, account_id),
            self.fetch_tags_for_accounts(&author_ids),
        )?;

        Ok(base_rows
            .into_iter()
            .map(|r| DevAnnouncementRow {
                reactions: reactions_map.remove(&r.id).unwrap_or_default(),
                poll_options: polls_map.remove(&r.id).unwrap_or_default(),
                author_avatar_url: format_avatar_url(r.author_account_id, r.avatar_version),
                author_tags: tags_map.get(&r.author_account_id).cloned().unwrap_or_default(),
                author_can_open_profile: r.can_open_profile,
                id: r.id,
                author_account_id: r.author_account_id,
                author_name: r.author_name,
                author_role: r.author_role,
                title: r.title,
                body: r.body,
                tag: r.tag,
                version_tag: r.version_tag,
                highlights: r.highlights.0,
                pinned: r.pinned,
                image_data_url: r.image_data_url,
                read_by_me: r.read_by_me,
                read_count: r.read_count,
                comment_count: r.comment_count,
                created_at: r.created_at,
                updated_at: r.updated_at,
            })
            .collect())
    }

    async fn fetch_reactions_map(
        &self,
        announcement_ids: &[i64],
        account_id: i64,
    ) -> Result<HashMap<i64, Vec<DevAnnouncementReaction>>, ServerError> {
        let rows: Vec<(i64, String, i64, bool)> = sqlx::query_as(
            r#"
            SELECT
                announcement_id,
                emoji,
                COUNT(*)::BIGINT AS count,
                BOOL_OR(account_id = $2) AS reacted_by_me
            FROM dev_announcement_reactions
            WHERE announcement_id = ANY($1)
            GROUP BY announcement_id, emoji
            ORDER BY COUNT(*) DESC, emoji ASC
            "#,
        )
        .bind(announcement_ids)
        .bind(account_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| ServerError::internal(format!("DB error: {e}")))?;

        let mut map: HashMap<i64, Vec<DevAnnouncementReaction>> = HashMap::new();
        for (ann_id, emoji, count, reacted_by_me) in rows {
            map.entry(ann_id).or_default().push(DevAnnouncementReaction {
                emoji,
                count,
                reacted_by_me,
            });
        }
        Ok(map)
    }

    async fn fetch_polls_map(
        &self,
        announcement_ids: &[i64],
        account_id: i64,
    ) -> Result<HashMap<i64, Vec<DevAnnouncementPollOption>>, ServerError> {
        let rows: Vec<(i64, i64, String, i64, bool)> = sqlx::query_as(
            r#"
            SELECT
                o.announcement_id,
                o.id,
                o.label,
                COUNT(v.account_id)::BIGINT AS votes,
                COALESCE(BOOL_OR(v.account_id = $2), FALSE) AS voted_by_me
            FROM dev_announcement_poll_options o
            LEFT JOIN dev_announcement_poll_votes v ON v.option_id = o.id
            WHERE o.announcement_id = ANY($1)
            GROUP BY o.announcement_id, o.id, o.label, o.position
            ORDER BY o.position ASC, o.id ASC
            "#,
        )
        .bind(announcement_ids)
        .bind(account_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| ServerError::internal(format!("DB error: {e}")))?;

        let mut map: HashMap<i64, Vec<DevAnnouncementPollOption>> = HashMap::new();
        for (ann_id, id, label, votes, voted_by_me) in rows {
            map.entry(ann_id).or_default().push(DevAnnouncementPollOption {
                id,
                label,
                votes,
                voted_by_me,
            });
        }
        Ok(map)
    }

    pub async fn count_unread(&self, account_id: i64) -> Result<i64, ServerError> {
        let count: i64 = sqlx::query_scalar(
            r#"
            SELECT COUNT(*)
            FROM dev_announcements da
            LEFT JOIN dev_announcement_reads dar
                ON dar.announcement_id = da.id AND dar.account_id = $1
            WHERE da.deleted_at IS NULL
              AND dar.account_id IS NULL
            "#,
        )
        .bind(account_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| ServerError::internal(format!("DB error: {e}")))?;

        Ok(count)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create(
        &self,
        author_account_id: i64,
        title: &str,
        body: &str,
        tag: &str,
        version_tag: Option<&str>,
        highlights: &[String],
        pinned: bool,
        image_data_url: Option<&str>,
        poll_options: &[String],
    ) -> Result<DevAnnouncementRow, ServerError> {
        let id: i64 = sqlx::query_scalar(
            r#"
            INSERT INTO dev_announcements (
                author_account_id, title, body, tag, version_tag, highlights, pinned, image_data_url
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
            RETURNING id
            "#,
        )
        .bind(author_account_id)
        .bind(title)
        .bind(body)
        .bind(tag)
        .bind(version_tag)
        .bind(sqlx::types::Json(highlights.to_vec()))
        .bind(pinned)
        .bind(image_data_url)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| ServerError::internal(format!("DB error: {e}")))?;

        for (idx, label) in poll_options.iter().enumerate() {
            sqlx::query(
                r#"
                INSERT INTO dev_announcement_poll_options (announcement_id, label, position)
                VALUES ($1, $2, $3)
                "#,
            )
            .bind(id)
            .bind(label)
            .bind(idx as i16)
            .execute(&self.pool)
            .await
            .map_err(|e| ServerError::internal(format!("DB error: {e}")))?;
        }

        let _ = self.mark_read(id, author_account_id).await;

        self.get_by_id(id, author_account_id)
            .await?
            .ok_or_else(|| ServerError::not_found("Announcement not found after creation"))
    }

    pub async fn update(
        &self,
        id: i64,
        viewer_id: i64,
        params: UpdateDevAnnouncementParams<'_>,
    ) -> Result<Option<DevAnnouncementRow>, ServerError> {
        let exists: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM dev_announcements WHERE id = $1 AND deleted_at IS NULL",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| ServerError::internal(format!("DB error: {e}")))?;

        if exists.is_none() {
            return Ok(None);
        }

        let set_version = params.version_tag.is_some();
        let version_val = params.version_tag.flatten();
        let set_highlights = params.highlights.is_some();
        let highlights_val = sqlx::types::Json(params.highlights.unwrap_or_default());
        let set_image = params.image_data_url.is_some();
        let image_val = params.image_data_url.flatten();

        sqlx::query(
            r#"
            UPDATE dev_announcements
            SET title = COALESCE($2, title),
                body = COALESCE($3, body),
                tag = COALESCE($4, tag),
                version_tag = CASE WHEN $5 THEN $6 ELSE version_tag END,
                highlights = CASE WHEN $7 THEN $8 ELSE highlights END,
                pinned = COALESCE($9, pinned),
                image_data_url = CASE WHEN $10 THEN $11 ELSE image_data_url END,
                updated_at = NOW()
            WHERE id = $1 AND deleted_at IS NULL
            "#,
        )
        .bind(id)
        .bind(params.title)
        .bind(params.body)
        .bind(params.tag)
        .bind(set_version)
        .bind(version_val)
        .bind(set_highlights)
        .bind(highlights_val)
        .bind(params.pinned)
        .bind(set_image)
        .bind(image_val)
        .execute(&self.pool)
        .await
        .map_err(|e| ServerError::internal(format!("DB error: {e}")))?;

        self.get_by_id(id, viewer_id).await
    }

    pub async fn get_by_id(
        &self,
        id: i64,
        account_id: i64,
    ) -> Result<Option<DevAnnouncementRow>, ServerError> {
        let base = sqlx::query_as::<_, DevAnnouncementBaseRow>(
            r#"
            SELECT
                da.id,
                da.author_account_id,
                COALESCE(
                    NULLIF(TRIM(ap.display_name), ''),
                    NULLIF(TRIM(a.verified_official_name), ''),
                    a.nsac_email
                ) AS author_name,
                a.platform_role AS author_role,
                CASE
                    WHEN ap.avatar_data_url IS NOT NULL
                         AND (
                             a.platform_role = 'dev'
                             OR (
                                 COALESCE(rp.invisible, FALSE) = FALSE
                                 AND COALESCE(rp.hide_name, FALSE) = FALSE
                                 AND COALESCE(rp.show_avatar, FALSE) = TRUE
                             )
                         )
                    THEN EXTRACT(EPOCH FROM ap.updated_at)::bigint
                END AS avatar_version,
                (
                    a.id = $2
                    OR COALESCE(rp.invisible, FALSE) = FALSE
                        AND (
                            (COALESCE(rp.opted_in, FALSE) = TRUE AND COALESCE(rp.hide_name, FALSE) = FALSE)
                            OR (COALESCE(rp.discoverable, FALSE) = TRUE AND COALESCE(rp.public_profile, FALSE) = TRUE)
                        )
                ) AS can_open_profile,
                da.title,
                da.body,
                da.tag,
                da.version_tag,
                da.highlights,
                da.pinned,
                da.image_data_url,
                (dar.account_id IS NOT NULL) AS read_by_me,
                (
                    SELECT COUNT(*)::BIGINT
                    FROM dev_announcement_reads r2
                    WHERE r2.announcement_id = da.id
                ) AS read_count,
                (
                    SELECT COUNT(*)::BIGINT
                    FROM dev_announcement_comments dac
                    WHERE dac.announcement_id = da.id AND dac.deleted_at IS NULL
                ) AS comment_count,
                da.created_at,
                da.updated_at
            FROM dev_announcements da
            JOIN accounts a ON a.id = da.author_account_id
            LEFT JOIN account_profiles ap ON ap.account_id = a.id
            LEFT JOIN account_ranking_preferences rp ON rp.account_id = a.id
            LEFT JOIN dev_announcement_reads dar
                ON dar.announcement_id = da.id AND dar.account_id = $2
            WHERE da.id = $1 AND da.deleted_at IS NULL
            "#,
        )
        .bind(id)
        .bind(account_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| ServerError::internal(format!("DB error: {e}")))?;

        let Some(r) = base else {
            return Ok(None);
        };

        let ids = [r.id];
        let author_ids = [r.author_account_id];
        let (mut reactions_map, mut polls_map, tags_map) = tokio::try_join!(
            self.fetch_reactions_map(&ids, account_id),
            self.fetch_polls_map(&ids, account_id),
            self.fetch_tags_for_accounts(&author_ids),
        )?;

        Ok(Some(DevAnnouncementRow {
            reactions: reactions_map.remove(&r.id).unwrap_or_default(),
            poll_options: polls_map.remove(&r.id).unwrap_or_default(),
            author_avatar_url: format_avatar_url(r.author_account_id, r.avatar_version),
            author_tags: tags_map.get(&r.author_account_id).cloned().unwrap_or_default(),
            author_can_open_profile: r.can_open_profile,
            id: r.id,
            author_account_id: r.author_account_id,
            author_name: r.author_name,
            author_role: r.author_role,
            title: r.title,
            body: r.body,
            tag: r.tag,
            version_tag: r.version_tag,
            highlights: r.highlights.0,
            pinned: r.pinned,
            image_data_url: r.image_data_url,
            read_by_me: r.read_by_me,
            read_count: r.read_count,
            comment_count: r.comment_count,
            created_at: r.created_at,
            updated_at: r.updated_at,
        }))
    }

    pub async fn soft_delete(&self, id: i64) -> Result<bool, ServerError> {
        let res = sqlx::query(
            "UPDATE dev_announcements SET deleted_at = NOW(), updated_at = NOW() WHERE id = $1 AND deleted_at IS NULL",
        )
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(|e| ServerError::internal(format!("DB error: {e}")))?;

        Ok(res.rows_affected() > 0)
    }

    pub async fn mark_read(&self, id: i64, account_id: i64) -> Result<(), ServerError> {
        sqlx::query(
            r#"
            INSERT INTO dev_announcement_reads (announcement_id, account_id)
            VALUES ($1, $2)
            ON CONFLICT (announcement_id, account_id) DO NOTHING
            "#,
        )
        .bind(id)
        .bind(account_id)
        .execute(&self.pool)
        .await
        .map_err(|e| ServerError::internal(format!("DB error: {e}")))?;

        Ok(())
    }

    pub async fn toggle_reaction(
        &self,
        announcement_id: i64,
        account_id: i64,
        emoji: &str,
    ) -> Result<Vec<DevAnnouncementReaction>, ServerError> {
        let deleted = sqlx::query(
            r#"
            DELETE FROM dev_announcement_reactions
            WHERE announcement_id = $1 AND account_id = $2 AND emoji = $3
            "#,
        )
        .bind(announcement_id)
        .bind(account_id)
        .bind(emoji)
        .execute(&self.pool)
        .await
        .map_err(|e| ServerError::internal(format!("DB error: {e}")))?;

        if deleted.rows_affected() == 0 {
            sqlx::query(
                r#"
                INSERT INTO dev_announcement_reactions (announcement_id, account_id, emoji)
                VALUES ($1, $2, $3)
                ON CONFLICT DO NOTHING
                "#,
            )
            .bind(announcement_id)
            .bind(account_id)
            .bind(emoji)
            .execute(&self.pool)
            .await
            .map_err(|e| ServerError::internal(format!("DB error: {e}")))?;
        }

        let mut map = self.fetch_reactions_map(&[announcement_id], account_id).await?;
        Ok(map.remove(&announcement_id).unwrap_or_default())
    }

    pub async fn vote_poll(
        &self,
        announcement_id: i64,
        option_id: i64,
        account_id: i64,
    ) -> Result<Vec<DevAnnouncementPollOption>, ServerError> {
        let valid: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM dev_announcement_poll_options WHERE id = $1 AND announcement_id = $2",
        )
        .bind(option_id)
        .bind(announcement_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| ServerError::internal(format!("DB error: {e}")))?;

        if valid.is_none() {
            return Err(ServerError::not_found("Opção de enquete não encontrada."));
        }

        sqlx::query(
            r#"
            INSERT INTO dev_announcement_poll_votes (announcement_id, option_id, account_id)
            VALUES ($1, $2, $3)
            ON CONFLICT (announcement_id, account_id)
            DO UPDATE SET option_id = EXCLUDED.option_id, created_at = NOW()
            "#,
        )
        .bind(announcement_id)
        .bind(option_id)
        .bind(account_id)
        .execute(&self.pool)
        .await
        .map_err(|e| ServerError::internal(format!("DB error: {e}")))?;

        let mut map = self.fetch_polls_map(&[announcement_id], account_id).await?;
        Ok(map.remove(&announcement_id).unwrap_or_default())
    }

    pub async fn list_comments(
        &self,
        announcement_id: i64,
        account_id: i64,
    ) -> Result<Vec<DevAnnouncementComment>, ServerError> {
        let rows = sqlx::query_as::<_, DevAnnouncementCommentSqlRow>(
            r#"
            SELECT
                c.id,
                c.announcement_id,
                c.account_id,
                COALESCE(
                    NULLIF(TRIM(ap.display_name), ''),
                    NULLIF(TRIM(a.verified_official_name), ''),
                    a.nsac_email
                ) AS author_name,
                a.platform_role AS author_role,
                CASE
                    WHEN ap.avatar_data_url IS NOT NULL
                         AND (
                             a.platform_role = 'dev'
                             OR (
                                 COALESCE(rp.invisible, FALSE) = FALSE
                                 AND COALESCE(rp.hide_name, FALSE) = FALSE
                                 AND COALESCE(rp.show_avatar, FALSE) = TRUE
                             )
                         )
                    THEN EXTRACT(EPOCH FROM ap.updated_at)::bigint
                END AS avatar_version,
                (
                    a.id = $2
                    OR COALESCE(rp.invisible, FALSE) = FALSE
                        AND (
                            (COALESCE(rp.opted_in, FALSE) = TRUE AND COALESCE(rp.hide_name, FALSE) = FALSE)
                            OR (COALESCE(rp.discoverable, FALSE) = TRUE AND COALESCE(rp.public_profile, FALSE) = TRUE)
                        )
                ) AS can_open_profile,
                c.body,
                c.pinned,
                c.reply_to_comment_id,
                CASE WHEN rc.id IS NOT NULL AND rc.deleted_at IS NULL THEN
                    COALESCE(
                        NULLIF(TRIM(rap.display_name), ''),
                        NULLIF(TRIM(ra.verified_official_name), ''),
                        ra.nsac_email
                    )
                END AS reply_to_author_name,
                CASE WHEN rc.id IS NOT NULL AND rc.deleted_at IS NULL THEN
                    LEFT(rc.body, 120)
                END AS reply_to_preview,
                (c.account_id = $2) AS is_mine,
                c.created_at
            FROM dev_announcement_comments c
            JOIN accounts a ON a.id = c.account_id
            LEFT JOIN account_profiles ap ON ap.account_id = a.id
            LEFT JOIN account_ranking_preferences rp ON rp.account_id = a.id
            LEFT JOIN dev_announcement_comments rc ON rc.id = c.reply_to_comment_id
            LEFT JOIN accounts ra ON ra.id = rc.account_id
            LEFT JOIN account_profiles rap ON rap.account_id = ra.id
            WHERE c.announcement_id = $1 AND c.deleted_at IS NULL
            ORDER BY c.pinned DESC, c.created_at ASC
            LIMIT 200
            "#,
        )
        .bind(announcement_id)
        .bind(account_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| ServerError::internal(format!("DB error: {e}")))?;

        let author_ids: Vec<i64> = rows
            .iter()
            .map(|r| r.account_id)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let tags_map = self.fetch_tags_for_accounts(&author_ids).await?;

        Ok(rows
            .into_iter()
            .map(|r| DevAnnouncementComment {
                id: r.id,
                announcement_id: r.announcement_id,
                account_id: r.account_id,
                author_name: r.author_name,
                author_avatar_url: format_avatar_url(r.account_id, r.avatar_version),
                author_role: r.author_role,
                author_tags: tags_map.get(&r.account_id).cloned().unwrap_or_default(),
                author_can_open_profile: r.can_open_profile,
                body: r.body,
                pinned: r.pinned,
                reply_to_comment_id: r.reply_to_comment_id,
                reply_to_author_name: r.reply_to_author_name,
                reply_to_preview: r.reply_to_preview,
                is_mine: r.is_mine,
                created_at: r.created_at,
            })
            .collect())
    }

    pub async fn create_comment(
        &self,
        announcement_id: i64,
        account_id: i64,
        body: &str,
        reply_to_comment_id: Option<i64>,
    ) -> Result<DevAnnouncementComment, ServerError> {
        // Validate reply target belongs to same announcement if supplied.
        let valid_reply_id = if let Some(reply_id) = reply_to_comment_id {
            let exists: Option<i64> = sqlx::query_scalar(
                "SELECT id FROM dev_announcement_comments WHERE id = $1 AND announcement_id = $2 AND deleted_at IS NULL",
            )
            .bind(reply_id)
            .bind(announcement_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| ServerError::internal(format!("DB error: {e}")))?;
            exists
        } else {
            None
        };

        let id: i64 = sqlx::query_scalar(
            r#"
            INSERT INTO dev_announcement_comments (announcement_id, account_id, body, reply_to_comment_id)
            VALUES ($1, $2, $3, $4)
            RETURNING id
            "#,
        )
        .bind(announcement_id)
        .bind(account_id)
        .bind(body)
        .bind(valid_reply_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| ServerError::internal(format!("DB error: {e}")))?;

        let r = sqlx::query_as::<_, DevAnnouncementCommentSqlRow>(
            r#"
            SELECT
                c.id,
                c.announcement_id,
                c.account_id,
                COALESCE(
                    NULLIF(TRIM(ap.display_name), ''),
                    NULLIF(TRIM(a.verified_official_name), ''),
                    a.nsac_email
                ) AS author_name,
                a.platform_role AS author_role,
                CASE
                    WHEN ap.avatar_data_url IS NOT NULL
                         AND (
                             a.platform_role = 'dev'
                             OR (
                                 COALESCE(rp.invisible, FALSE) = FALSE
                                 AND COALESCE(rp.hide_name, FALSE) = FALSE
                                 AND COALESCE(rp.show_avatar, FALSE) = TRUE
                             )
                         )
                    THEN EXTRACT(EPOCH FROM ap.updated_at)::bigint
                END AS avatar_version,
                TRUE AS can_open_profile,
                c.body,
                c.pinned,
                c.reply_to_comment_id,
                CASE WHEN rc.id IS NOT NULL AND rc.deleted_at IS NULL THEN
                    COALESCE(
                        NULLIF(TRIM(rap.display_name), ''),
                        NULLIF(TRIM(ra.verified_official_name), ''),
                        ra.nsac_email
                    )
                END AS reply_to_author_name,
                CASE WHEN rc.id IS NOT NULL AND rc.deleted_at IS NULL THEN
                    LEFT(rc.body, 120)
                END AS reply_to_preview,
                (c.account_id = $2) AS is_mine,
                c.created_at
            FROM dev_announcement_comments c
            JOIN accounts a ON a.id = c.account_id
            LEFT JOIN account_profiles ap ON ap.account_id = a.id
            LEFT JOIN account_ranking_preferences rp ON rp.account_id = a.id
            LEFT JOIN dev_announcement_comments rc ON rc.id = c.reply_to_comment_id
            LEFT JOIN accounts ra ON ra.id = rc.account_id
            LEFT JOIN account_profiles rap ON rap.account_id = ra.id
            WHERE c.id = $1
            "#,
        )
        .bind(id)
        .bind(account_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| ServerError::internal(format!("DB error: {e}")))?;

        let tags_map = self.fetch_tags_for_accounts(&[r.account_id]).await?;

        Ok(DevAnnouncementComment {
            id: r.id,
            announcement_id: r.announcement_id,
            account_id: r.account_id,
            author_name: r.author_name,
            author_avatar_url: format_avatar_url(r.account_id, r.avatar_version),
            author_role: r.author_role,
            author_tags: tags_map.get(&r.account_id).cloned().unwrap_or_default(),
            author_can_open_profile: r.can_open_profile,
            body: r.body,
            pinned: r.pinned,
            reply_to_comment_id: r.reply_to_comment_id,
            reply_to_author_name: r.reply_to_author_name,
            reply_to_preview: r.reply_to_preview,
            is_mine: r.is_mine,
            created_at: r.created_at,
        })
    }

    pub async fn toggle_comment_pin(&self, comment_id: i64) -> Result<Option<bool>, ServerError> {
        let pinned: Option<bool> = sqlx::query_scalar(
            r#"
            UPDATE dev_announcement_comments
            SET pinned = NOT pinned
            WHERE id = $1 AND deleted_at IS NULL
            RETURNING pinned
            "#,
        )
        .bind(comment_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| ServerError::internal(format!("DB error: {e}")))?;

        Ok(pinned)
    }

    pub async fn delete_comment(
        &self,
        comment_id: i64,
        account_id: i64,
        is_dev: bool,
    ) -> Result<bool, ServerError> {
        let res = if is_dev {
            sqlx::query(
                "UPDATE dev_announcement_comments SET deleted_at = NOW() WHERE id = $1 AND deleted_at IS NULL",
            )
            .bind(comment_id)
            .execute(&self.pool)
            .await
        } else {
            sqlx::query(
                "UPDATE dev_announcement_comments SET deleted_at = NOW() WHERE id = $1 AND account_id = $2 AND deleted_at IS NULL",
            )
            .bind(comment_id)
            .bind(account_id)
            .execute(&self.pool)
            .await
        }
        .map_err(|e| ServerError::internal(format!("DB error: {e}")))?;

        Ok(res.rows_affected() > 0)
    }

    pub async fn list_push_tokens_for_dev_announcements(
        &self,
        exclude_account_id: i64,
    ) -> Result<Vec<(i64, String)>, ServerError> {
        let rows: Vec<(i64, String)> = sqlx::query_as(
            r#"
            SELECT a.id, a.fcm_token
            FROM accounts a
            LEFT JOIN account_notification_preferences p ON p.account_id = a.id
            WHERE a.active = TRUE
              AND a.fcm_token IS NOT NULL
              AND BTRIM(a.fcm_token) <> ''
              AND a.id <> $1
              AND COALESCE(p.dev_announcements_enabled, TRUE) = TRUE
            "#,
        )
        .bind(exclude_account_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| ServerError::internal(format!("DB error: {e}")))?;

        Ok(rows)
    }
}
