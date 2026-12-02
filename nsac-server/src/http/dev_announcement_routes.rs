//! Global developer announcements endpoints.
//! Read-only for all authenticated users; write/edit/pin/delete strictly restricted to `platform_role = 'dev'`.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use nsac_core::error::ErrorCode;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::auth::{DualAuth, Principal};
use crate::db::dev_announcements::UpdateDevAnnouncementParams;
use crate::db::{DevAnnouncementRepo, DevAnnouncementRow};
use crate::error::ServerError;
use crate::http::envelope::ok_json;
use crate::state::AppState;

fn require_user_account_id(principal: &Principal) -> Result<i64, ServerError> {
    match principal {
        Principal::User(u) => Ok(u.account_id),
        Principal::Service(_) => Err(ServerError::unauthorized("User session required")),
    }
}

#[derive(Debug, Deserialize)]
pub struct ListDevAnnouncementsQuery {
    #[serde(default = "default_limit")]
    pub limit: i64,
}

fn default_limit() -> i64 {
    50
}

#[derive(Debug, Serialize)]
pub struct DevAnnouncementsResponse {
    pub items: Vec<DevAnnouncementRow>,
    pub unread_count: i64,
    pub can_publish: bool,
}

#[derive(Debug, Deserialize)]
pub struct CreateDevAnnouncementRequest {
    pub title: String,
    pub body: String,
    #[serde(default = "default_tag")]
    pub tag: String,
    #[serde(default)]
    pub version_tag: Option<String>,
    #[serde(default)]
    pub highlights: Vec<String>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default = "default_send_push")]
    pub send_push: bool,
    #[serde(default)]
    pub image_data_url: Option<String>,
    #[serde(default)]
    pub poll_options: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateDevAnnouncementRequest {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub version_tag: Option<String>,
    #[serde(default)]
    pub clear_version_tag: bool,
    #[serde(default)]
    pub highlights: Option<Vec<String>>,
    #[serde(default)]
    pub pinned: Option<bool>,
    #[serde(default)]
    pub image_data_url: Option<String>,
    #[serde(default)]
    pub remove_image: bool,
}

fn default_tag() -> String {
    "novidade".to_string()
}

fn default_send_push() -> bool {
    true
}

fn sanitize_highlights(raw: Vec<String>) -> Result<Vec<String>, ServerError> {
    let cleaned: Vec<String> = raw
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if cleaned.len() > 10 {
        return Err(ServerError::with_user_message(
            ErrorCode::InvalidParams,
            "Máximo de 10 destaques por anúncio.",
            "too many highlights",
        ));
    }
    for item in &cleaned {
        if item.chars().count() > 160 {
            return Err(ServerError::with_user_message(
                ErrorCode::InvalidParams,
                "Cada destaque deve ter no máximo 160 caracteres.",
                "highlight too long",
            ));
        }
    }
    Ok(cleaned)
}

/// GET /api/v1/dev-announcements/unread-count
pub async fn get_dev_announcements_unread_count(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
) -> Result<impl IntoResponse, ServerError> {
    let account_id = require_user_account_id(&principal)?;
    let repo = DevAnnouncementRepo::new(state.db.clone());
    let unread_count = repo.count_unread(account_id).await?;
    Ok(ok_json(serde_json::json!({ "unread_count": unread_count })))
}

/// GET /api/v1/dev-announcements
pub async fn list_dev_announcements(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
    Query(query): Query<ListDevAnnouncementsQuery>,
) -> Result<impl IntoResponse, ServerError> {
    let account_id = require_user_account_id(&principal)?;
    let repo = DevAnnouncementRepo::new(state.db.clone());

    let (items, unread_count, role) = tokio::try_join!(
        repo.list_for_account(account_id, query.limit),
        repo.count_unread(account_id),
        repo.get_platform_role(account_id),
    )?;

    Ok(ok_json(DevAnnouncementsResponse {
        items,
        unread_count,
        can_publish: role == "dev",
    }))
}

/// POST /api/v1/dev-announcements
pub async fn create_dev_announcement(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
    Json(req): Json<CreateDevAnnouncementRequest>,
) -> Result<impl IntoResponse, ServerError> {
    let account_id = require_user_account_id(&principal)?;
    let repo = DevAnnouncementRepo::new(state.db.clone());

    let role = repo.get_platform_role(account_id).await?;
    if role != "dev" {
        return Err(ServerError::forbidden(
            "Apenas desenvolvedores podem publicar anúncios de desenvolvimento.",
        ));
    }

    let title = req.title.trim();
    let body = req.body.trim();
    let tag = req.tag.trim();
    if title.is_empty() || title.len() > 140 {
        return Err(ServerError::with_user_message(
            ErrorCode::InvalidParams,
            "Título deve ter entre 1 e 140 caracteres.",
            "invalid dev announcement title",
        ));
    }
    if body.is_empty() || body.len() > 4000 {
        return Err(ServerError::with_user_message(
            ErrorCode::InvalidParams,
            "Conteúdo deve ter entre 1 e 4000 caracteres.",
            "invalid dev announcement body",
        ));
    }
    let clean_tag = if tag.is_empty() { "novidade" } else { tag };
    if clean_tag.len() > 32 {
        return Err(ServerError::with_user_message(
            ErrorCode::InvalidParams,
            "Tag deve ter no máximo 32 caracteres.",
            "invalid dev announcement tag",
        ));
    }

    let clean_version = req
        .version_tag
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(v) = clean_version
        && v.chars().count() > 24
    {
        return Err(ServerError::with_user_message(
            ErrorCode::InvalidParams,
            "Versão deve ter no máximo 24 caracteres.",
            "invalid version tag",
        ));
    }

    let highlights = sanitize_highlights(req.highlights)?;

    let poll_options: Vec<String> = req
        .poll_options
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if !poll_options.is_empty() && (poll_options.len() < 2 || poll_options.len() > 6) {
        return Err(ServerError::with_user_message(
            ErrorCode::InvalidParams,
            "A enquete deve ter entre 2 e 6 opções.",
            "invalid poll options count",
        ));
    }

    let clean_image = req
        .image_data_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(img) = clean_image
        && (!img.starts_with("data:image/") || img.len() > 5_000_000)
    {
        return Err(ServerError::with_user_message(
            ErrorCode::InvalidParams,
            "Imagem inválida ou muito grande (máximo ~3.5 MB).",
            "invalid dev announcement image",
        ));
    }

    let created = repo
        .create(
            account_id,
            title,
            body,
            clean_tag,
            clean_version,
            &highlights,
            req.pinned,
            clean_image,
            &poll_options,
        )
        .await?;

    info!(
        account_id,
        announcement_id = created.id,
        "Published developer announcement"
    );

    if req.send_push {
        let st = state.clone();
        let repo_bg = repo.clone();
        let ann_id = created.id;
        let author = created.author_name.clone();
        let category = created.tag.clone();
        let push_title = created.title.clone();
        let preview: String = created.body.chars().take(160).collect();

        tokio::spawn(async move {
            if st.fcm.is_enabled() {
                match repo_bg
                    .list_push_tokens_for_dev_announcements(account_id)
                    .await
                {
                    Ok(tokens) => {
                        for (_target_account_id, token) in tokens {
                            if let Err(err) = st
                                .fcm
                                .send_dev_announcement_notification(
                                    &token,
                                    ann_id,
                                    &author,
                                    &category,
                                    &push_title,
                                    &preview,
                                )
                                .await
                            {
                                warn!(?err, "Failed to send dev announcement FCM push");
                            }
                        }
                    }
                    Err(err) => {
                        warn!(?err, "Failed to list push tokens for dev announcement");
                    }
                }
            }

            if st.web_push.is_enabled()
                && let Ok(subs) = st
                    .web_push_repo()
                    .list_dev_announcement_targets(account_id)
                    .await
            {
                let now = st.clock.now();
                let wp_repo = st.web_push_repo();
                for sub in subs {
                    let target = crate::web_push::WebPushTarget {
                        endpoint: &sub.endpoint,
                        p256dh: &sub.p256dh,
                        auth: &sub.auth,
                        supports_declarative: sub.supports_declarative,
                    };
                    match st
                        .web_push
                        .send_dev_announcement_notification(
                            &target,
                            ann_id,
                            &author,
                            &category,
                            &push_title,
                            &preview,
                        )
                        .await
                    {
                        Ok(crate::web_push::WebPushDeliveryOutcome::Delivered { .. }) => {
                            let _ = wp_repo.mark_delivery_success(sub.id, now).await;
                        }
                        Ok(crate::web_push::WebPushDeliveryOutcome::Gone { .. }) => {
                            let _ = wp_repo.delete_by_endpoint_any(&sub.endpoint).await;
                        }
                        Ok(crate::web_push::WebPushDeliveryOutcome::TransientFailure { .. })
                        | Err(_) => {
                            let _ = wp_repo.mark_delivery_failure(sub.id).await;
                        }
                        Ok(crate::web_push::WebPushDeliveryOutcome::Disabled) => {}
                    }
                }
            }
        });
    }

    Ok((StatusCode::CREATED, ok_json(created)))
}

/// PATCH /api/v1/dev-announcements/{id}
pub async fn update_dev_announcement(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
    Path(id): Path<i64>,
    Json(req): Json<UpdateDevAnnouncementRequest>,
) -> Result<impl IntoResponse, ServerError> {
    let account_id = require_user_account_id(&principal)?;
    let repo = DevAnnouncementRepo::new(state.db.clone());

    let role = repo.get_platform_role(account_id).await?;
    if role != "dev" {
        return Err(ServerError::forbidden(
            "Apenas desenvolvedores podem editar anúncios de desenvolvimento.",
        ));
    }

    let title_opt = req.title.as_deref().map(str::trim);
    if let Some(t) = title_opt
        && (t.is_empty() || t.len() > 140)
    {
        return Err(ServerError::with_user_message(
            ErrorCode::InvalidParams,
            "Título deve ter entre 1 e 140 caracteres.",
            "invalid dev announcement title",
        ));
    }

    let body_opt = req.body.as_deref().map(str::trim);
    if let Some(b) = body_opt
        && (b.is_empty() || b.len() > 4000)
    {
        return Err(ServerError::with_user_message(
            ErrorCode::InvalidParams,
            "Conteúdo deve ter entre 1 e 4000 caracteres.",
            "invalid dev announcement body",
        ));
    }

    let tag_opt = req.tag.as_deref().map(str::trim).filter(|s| !s.is_empty());
    if let Some(t) = tag_opt
        && t.len() > 32
    {
        return Err(ServerError::with_user_message(
            ErrorCode::InvalidParams,
            "Tag deve ter no máximo 32 caracteres.",
            "invalid dev announcement tag",
        ));
    }

    let version_tag_opt: Option<Option<&str>> = if req.clear_version_tag {
        Some(None)
    } else if let Some(ref raw) = req.version_tag {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            Some(None)
        } else if trimmed.chars().count() > 24 {
            return Err(ServerError::with_user_message(
                ErrorCode::InvalidParams,
                "Versão deve ter no máximo 24 caracteres.",
                "invalid version tag",
            ));
        } else {
            Some(Some(trimmed))
        }
    } else {
        None
    };

    let highlights_opt = match req.highlights {
        Some(raw) => Some(sanitize_highlights(raw)?),
        None => None,
    };

    let image_opt: Option<Option<&str>> = if req.remove_image {
        Some(None)
    } else if let Some(ref raw) = req.image_data_url {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            Some(None)
        } else if !trimmed.starts_with("data:image/") || trimmed.len() > 5_000_000 {
            return Err(ServerError::with_user_message(
                ErrorCode::InvalidParams,
                "Imagem inválida ou muito grande (máximo ~3.5 MB).",
                "invalid dev announcement image",
            ));
        } else {
            Some(Some(trimmed))
        }
    } else {
        None
    };

    let updated = repo
        .update(
            id,
            account_id,
            UpdateDevAnnouncementParams {
                title: title_opt,
                body: body_opt,
                tag: tag_opt,
                version_tag: version_tag_opt,
                highlights: highlights_opt,
                pinned: req.pinned,
                image_data_url: image_opt,
            },
        )
        .await?
        .ok_or_else(|| ServerError::not_found("Anúncio não encontrado."))?;

    Ok(ok_json(updated))
}

/// DELETE /api/v1/dev-announcements/{id}
pub async fn delete_dev_announcement(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
    Path(id): Path<i64>,
) -> Result<impl IntoResponse, ServerError> {
    let account_id = require_user_account_id(&principal)?;
    let repo = DevAnnouncementRepo::new(state.db.clone());

    let role = repo.get_platform_role(account_id).await?;
    if role != "dev" {
        return Err(ServerError::forbidden(
            "Apenas desenvolvedores podem remover anúncios de desenvolvimento.",
        ));
    }

    let deleted = repo.soft_delete(id).await?;
    if !deleted {
        return Err(ServerError::not_found("Anúncio não encontrado."));
    }

    Ok(ok_json(serde_json::json!({ "deleted": true, "id": id })))
}

/// POST /api/v1/dev-announcements/{id}/read
pub async fn mark_dev_announcement_read(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
    Path(id): Path<i64>,
) -> Result<impl IntoResponse, ServerError> {
    let account_id = require_user_account_id(&principal)?;
    let repo = DevAnnouncementRepo::new(state.db.clone());
    repo.mark_read(id, account_id).await?;
    Ok(ok_json(serde_json::json!({ "read": true, "id": id })))
}

#[derive(Debug, Deserialize)]
pub struct ToggleReactionRequest {
    pub emoji: String,
}

/// POST /api/v1/dev-announcements/{id}/reaction
pub async fn toggle_dev_announcement_reaction(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
    Path(id): Path<i64>,
    Json(req): Json<ToggleReactionRequest>,
) -> Result<impl IntoResponse, ServerError> {
    let account_id = require_user_account_id(&principal)?;
    let emoji = req.emoji.trim();
    if emoji.is_empty() || emoji.chars().count() > 8 {
        return Err(ServerError::with_user_message(
            ErrorCode::InvalidParams,
            "Emoji inválido.",
            "invalid emoji",
        ));
    }
    let repo = DevAnnouncementRepo::new(state.db.clone());
    let reactions = repo.toggle_reaction(id, account_id, emoji).await?;
    Ok(ok_json(serde_json::json!({ "reactions": reactions })))
}

#[derive(Debug, Deserialize)]
pub struct VotePollRequest {
    pub option_id: i64,
}

/// POST /api/v1/dev-announcements/{id}/poll/vote
pub async fn vote_dev_announcement_poll(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
    Path(id): Path<i64>,
    Json(req): Json<VotePollRequest>,
) -> Result<impl IntoResponse, ServerError> {
    let account_id = require_user_account_id(&principal)?;
    let repo = DevAnnouncementRepo::new(state.db.clone());
    let poll_options = repo.vote_poll(id, req.option_id, account_id).await?;
    Ok(ok_json(serde_json::json!({ "poll_options": poll_options })))
}

/// GET /api/v1/dev-announcements/{id}/comments
pub async fn list_dev_announcement_comments(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
    Path(id): Path<i64>,
) -> Result<impl IntoResponse, ServerError> {
    let account_id = require_user_account_id(&principal)?;
    let repo = DevAnnouncementRepo::new(state.db.clone());
    let comments = repo.list_comments(id, account_id).await?;
    Ok(ok_json(serde_json::json!({ "comments": comments })))
}

#[derive(Debug, Deserialize)]
pub struct CreateCommentRequest {
    pub body: String,
    #[serde(default)]
    pub reply_to_comment_id: Option<i64>,
}

/// POST /api/v1/dev-announcements/{id}/comments
pub async fn create_dev_announcement_comment(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
    Path(id): Path<i64>,
    Json(req): Json<CreateCommentRequest>,
) -> Result<impl IntoResponse, ServerError> {
    let account_id = require_user_account_id(&principal)?;
    let body = req.body.trim();
    if body.is_empty() || body.len() > 1000 {
        return Err(ServerError::with_user_message(
            ErrorCode::InvalidParams,
            "Comentário deve ter entre 1 e 1000 caracteres.",
            "invalid comment body",
        ));
    }
    let repo = DevAnnouncementRepo::new(state.db.clone());
    let comment = repo
        .create_comment(id, account_id, body, req.reply_to_comment_id)
        .await?;
    Ok((StatusCode::CREATED, ok_json(comment)))
}

/// POST /api/v1/dev-announcements/comments/{comment_id}/pin
pub async fn toggle_dev_announcement_comment_pin(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
    Path(comment_id): Path<i64>,
) -> Result<impl IntoResponse, ServerError> {
    let account_id = require_user_account_id(&principal)?;
    let repo = DevAnnouncementRepo::new(state.db.clone());
    let role = repo.get_platform_role(account_id).await?;
    if role != "dev" {
        return Err(ServerError::forbidden(
            "Apenas desenvolvedores podem fixar comentários.",
        ));
    }
    let pinned = repo
        .toggle_comment_pin(comment_id)
        .await?
        .ok_or_else(|| ServerError::not_found("Comentário não encontrado."))?;
    Ok(ok_json(
        serde_json::json!({ "id": comment_id, "pinned": pinned }),
    ))
}

/// DELETE /api/v1/dev-announcements/comments/{comment_id}
pub async fn delete_dev_announcement_comment(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
    Path(comment_id): Path<i64>,
) -> Result<impl IntoResponse, ServerError> {
    let account_id = require_user_account_id(&principal)?;
    let repo = DevAnnouncementRepo::new(state.db.clone());
    let role = repo.get_platform_role(account_id).await?;
    let deleted = repo
        .delete_comment(comment_id, account_id, role == "dev")
        .await?;
    if !deleted {
        return Err(ServerError::not_found("Comentário não encontrado."));
    }
    Ok(ok_json(
        serde_json::json!({ "deleted": true, "id": comment_id }),
    ))
}
