//! Quick in-app pulse survey endpoints.

use std::collections::{BTreeMap, HashSet};

use axum::Json;
use axum::extract::{Path, State};
use axum::response::IntoResponse;
use nsac_core::error::ErrorCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::auth::{DualAuth, Principal};
use crate::db::DevAnnouncementRepo;
use crate::error::ServerError;
use crate::fcm::FcmDeliveryOutcome;
use crate::http::envelope::ok_json;
use crate::state::AppState;
use crate::web_push::{WebPushDeliveryOutcome, WebPushTarget};

const ALLOWED_SCORE_KEYS: &[&str] = &[
    "design",
    "theme_satisfaction",
    "boletim",
    "ranking",
    "social_turma",
    "performance",
];

const ALLOWED_MATERIAL_YOU_USAGE: &[&str] = &[
    "always",
    "tried_prefer_default",
    "never_tried",
];

fn require_user_account_id(principal: &Principal) -> Result<i64, ServerError> {
    match principal {
        Principal::User(u) => Ok(u.account_id),
        Principal::Service(_) => Err(ServerError::unauthorized("User session required")),
    }
}

fn validate_survey_id(raw: &str) -> Result<String, ServerError> {
    let trimmed = raw.trim();
    let valid = !trimmed.is_empty()
        && trimmed.len() <= 64
        && trimmed
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if !valid {
        return Err(ServerError::with_user_message(
            ErrorCode::InvalidParams,
            "Identificador de pesquisa inválido.",
            "Invalid survey_id format",
        ));
    }
    Ok(trimmed.to_string())
}

#[derive(Debug, Deserialize)]
pub struct SubmitSurveyRequest {
    pub scores: BTreeMap<String, i16>,
    #[serde(default)]
    pub material_you_usage: Option<String>,
    #[serde(default)]
    pub comment: Option<String>,
    #[serde(default)]
    pub theme_snapshot: Option<Value>,
}

fn validate_scores(scores: &BTreeMap<String, i16>) -> Result<(), ServerError> {
    if scores.is_empty() {
        return Err(ServerError::with_user_message(
            ErrorCode::InvalidParams,
            "Responda pelo menos uma pergunta antes de enviar.",
            "Empty survey scores",
        ));
    }
    for (key, &val) in scores {
        if !ALLOWED_SCORE_KEYS.contains(&key.as_str()) {
            return Err(ServerError::with_user_message(
                ErrorCode::InvalidParams,
                "Pergunta de pesquisa inválida.",
                format!("Unknown survey score key: {key}"),
            ));
        }
        if !(-2..=2).contains(&val) {
            return Err(ServerError::with_user_message(
                ErrorCode::InvalidParams,
                "Avaliação fora do intervalo permitido.",
                format!("Survey score out of range for {key}: {val}"),
            ));
        }
    }
    Ok(())
}

/// `GET /api/v1/surveys/{survey_id}/status`
pub async fn get_survey_status(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
    Path(survey_id): Path<String>,
) -> Result<impl IntoResponse, ServerError> {
    let account_id = require_user_account_id(&principal)?;
    let survey_id = validate_survey_id(&survey_id)?;
    let status = state.surveys().get_status(account_id, &survey_id).await?;
    Ok(ok_json(status))
}

/// `POST /api/v1/surveys/{survey_id}/respond`
pub async fn submit_survey_response(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
    Path(survey_id): Path<String>,
    Json(req): Json<SubmitSurveyRequest>,
) -> Result<impl IntoResponse, ServerError> {
    let account_id = require_user_account_id(&principal)?;
    let survey_id = validate_survey_id(&survey_id)?;
    validate_scores(&req.scores)?;

    let usage = match req.material_you_usage.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(v) if ALLOWED_MATERIAL_YOU_USAGE.contains(&v) => Some(v.to_string()),
        Some(other) => {
            return Err(ServerError::with_user_message(
                ErrorCode::InvalidParams,
                "Opção de tema inválida.",
                format!("Unknown material_you_usage: {other}"),
            ));
        }
    };

    let comment = req
        .comment
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.chars().count() > 500 {
                s.chars().take(500).collect::<String>()
            } else {
                s.to_string()
            }
        });

    let theme_json = match req.theme_snapshot {
        Some(v) if v.is_object() && v.to_string().len() <= 4096 => v,
        _ => json!({}),
    };

    let answers_json = json!({
        "scores": req.scores,
        "material_you_usage": usage,
    });

    let status = state
        .surveys()
        .submit_response(
            account_id,
            &survey_id,
            &answers_json,
            &theme_json,
            comment.as_deref(),
        )
        .await?;

    info!(account_id, survey_id = %survey_id, "Survey response recorded");
    Ok(ok_json(status))
}

/// `GET /api/v1/dev/surveys/{survey_id}/summary`
pub async fn get_dev_survey_summary(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
    Path(survey_id): Path<String>,
) -> Result<impl IntoResponse, ServerError> {
    let account_id = require_user_account_id(&principal)?;
    let role = DevAnnouncementRepo::new(state.db.clone())
        .get_platform_role(account_id)
        .await?;
    if role != "dev" {
        return Err(ServerError::with_user_message(
            ErrorCode::Forbidden,
            "Apenas desenvolvedores podem acessar o resumo da pesquisa.",
            "Non-dev attempted to read survey summary",
        ));
    }

    let survey_id = validate_survey_id(&survey_id)?;
    let summary = state.surveys().get_summary(&survey_id).await?;
    Ok(ok_json(summary))
}

#[derive(Debug, Deserialize, Default)]
pub struct NotifySurveyRequest {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct NotifySurveyResponse {
    pub survey_id: String,
    pub unique_accounts_targeted: usize,
    pub fcm_targeted: usize,
    pub fcm_sent: usize,
    pub web_push_targeted: usize,
    pub web_push_sent: usize,
}

#[derive(sqlx::FromRow)]
struct AllWebPushRow {
    id: i64,
    account_id: i64,
    endpoint: String,
    p256dh: String,
    auth: String,
    supports_declarative: bool,
}

/// `POST /api/v1/dev/surveys/{survey_id}/notify-all`
/// One-shot dev broadcast to ALL active users with push tokens (ignoring notification preferences)
/// who have not yet answered `survey_id`.
pub async fn notify_all_for_survey(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
    Path(survey_id): Path<String>,
    req: Option<Json<NotifySurveyRequest>>,
) -> Result<impl IntoResponse, ServerError> {
    let account_id = require_user_account_id(&principal)?;
    let role = DevAnnouncementRepo::new(state.db.clone())
        .get_platform_role(account_id)
        .await?;
    if role != "dev" {
        return Err(ServerError::with_user_message(
            ErrorCode::Forbidden,
            "Apenas desenvolvedores podem disparar esta notificação.",
            "Non-dev attempted to broadcast survey push",
        ));
    }

    let survey_id = validate_survey_id(&survey_id)?;
    let payload = req.map(|Json(v)| v).unwrap_or_default();
    let title = payload
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Pesquisa rápida do n²sac (~30s)")
        .to_string();
    let body = payload
        .body
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Ajude a decidir o visual e as próximas funções do app! Toque para responder.")
        .to_string();

    let fcm_rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT a.id, a.fcm_token
         FROM accounts a
         WHERE a.active = TRUE
           AND a.fcm_token IS NOT NULL
           AND a.fcm_token <> ''
           AND NOT EXISTS (
               SELECT 1 FROM survey_responses sr
               WHERE sr.survey_id = $1 AND sr.account_id = a.id
           )",
    )
    .bind(&survey_id)
    .fetch_all(&state.db)
    .await?;

    let wp_rows: Vec<AllWebPushRow> = sqlx::query_as(
        "SELECT w.id, w.account_id, w.endpoint, w.p256dh, w.auth, w.supports_declarative
         FROM web_push_subscriptions w
         JOIN accounts a ON a.id = w.account_id
         WHERE a.active = TRUE
           AND NOT EXISTS (
               SELECT 1 FROM survey_responses sr
               WHERE sr.survey_id = $1 AND sr.account_id = a.id
           )",
    )
    .bind(&survey_id)
    .fetch_all(&state.db)
    .await?;

    let mut unique_accounts: HashSet<i64> = HashSet::new();
    let mut fcm_sent = 0usize;
    let mut wp_sent = 0usize;

    for (acc_id, token) in &fcm_rows {
        unique_accounts.insert(*acc_id);
        match state
            .fcm
            .send_survey_invite_notification(token, &survey_id, &title, &body)
            .await
        {
            Ok(FcmDeliveryOutcome::Delivered { .. }) => fcm_sent += 1,
            Ok(FcmDeliveryOutcome::Unregistered) => {
                let _ = state
                    .accounts()
                    .update_fcm_token(*acc_id, None, state.clock.now())
                    .await;
            }
            Ok(FcmDeliveryOutcome::TransientFailure { status, detail }) => {
                warn!(account_id = *acc_id, status, detail = %detail, "Survey FCM transient failure");
            }
            Ok(FcmDeliveryOutcome::Disabled) => {}
            Err(err) => warn!(account_id = *acc_id, error = %err, "Survey FCM push failed"),
        }
    }

    for sub in &wp_rows {
        unique_accounts.insert(sub.account_id);
        let target = WebPushTarget {
            endpoint: &sub.endpoint,
            p256dh: &sub.p256dh,
            auth: &sub.auth,
            supports_declarative: sub.supports_declarative,
        };
        match state
            .web_push
            .send_survey_invite_notification(&target, &survey_id, &title, &body)
            .await
        {
            Ok(WebPushDeliveryOutcome::Delivered { .. }) => {
                wp_sent += 1;
                let _ = state
                    .web_push_repo()
                    .mark_delivery_success(sub.id, state.clock.now())
                    .await;
            }
            Ok(WebPushDeliveryOutcome::Gone { .. }) => {
                let _ = state
                    .web_push_repo()
                    .delete_by_id(sub.account_id, sub.id)
                    .await;
            }
            Ok(WebPushDeliveryOutcome::TransientFailure { status, detail }) => {
                warn!(account_id = sub.account_id, sub_id = sub.id, status, detail = %detail, "Survey Web Push transient failure");
                let _ = state.web_push_repo().mark_delivery_failure(sub.id).await;
            }
            Ok(WebPushDeliveryOutcome::Disabled) => {}
            Err(err) => {
                warn!(account_id = sub.account_id, sub_id = sub.id, error = %err, "Survey Web Push failed");
                let _ = state.web_push_repo().mark_delivery_failure(sub.id).await;
            }
        }
    }

    info!(
        survey_id = %survey_id,
        unique_accounts = unique_accounts.len(),
        fcm_targeted = fcm_rows.len(),
        fcm_sent,
        web_push_targeted = wp_rows.len(),
        web_push_sent = wp_sent,
        "One-shot survey push broadcast completed"
    );

    Ok(ok_json(NotifySurveyResponse {
        survey_id,
        unique_accounts_targeted: unique_accounts.len(),
        fcm_targeted: fcm_rows.len(),
        fcm_sent,
        web_push_targeted: wp_rows.len(),
        web_push_sent: wp_sent,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_survey_id_strictly() {
        assert!(validate_survey_id("pulse_2026_design_v1").is_ok());
        assert!(validate_survey_id("v1-design").is_ok());
        assert!(validate_survey_id("").is_err());
        assert!(validate_survey_id("Bad Upper").is_err());
        assert!(validate_survey_id("../etc").is_err());
    }

    #[test]
    fn validates_minus_two_to_plus_two_scores() {
        let mut ok_scores = BTreeMap::new();
        ok_scores.insert("design".to_string(), -2);
        ok_scores.insert("boletim".to_string(), 0);
        ok_scores.insert("performance".to_string(), 2);
        assert!(validate_scores(&ok_scores).is_ok());

        let mut too_high = BTreeMap::new();
        too_high.insert("design".to_string(), 3);
        assert!(validate_scores(&too_high).is_err());

        let mut too_low = BTreeMap::new();
        too_low.insert("design".to_string(), -3);
        assert!(validate_scores(&too_low).is_err());

        let mut unknown_key = BTreeMap::new();
        unknown_key.insert("unknown".to_string(), 1);
        assert!(validate_scores(&unknown_key).is_err());
    }
}
