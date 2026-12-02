//! HTTP routes for W3C Web Push configuration, multi-device subscriptions, and live test push.

use axum::extract::State;
use axum::response::Response;
use nsac_core::error::ErrorCode;
use serde::{Deserialize, Serialize};

use crate::auth::{DualAuth, Principal};
use crate::db::{UpsertWebPushSubscription, WebPushSubscriptionSummary};
use crate::error::ServerError;
use crate::http::envelope::ok_json;
use crate::http::extract::AppJson;
use crate::state::AppState;
use crate::web_push::{
    WebPushDeliveryOutcome, WebPushTarget, validate_subscription_keys, validate_web_push_endpoint,
};

#[derive(Serialize)]
pub struct WebPushConfigResponse {
    pub enabled: bool,
    pub vapid_public_key: Option<String>,
}

#[derive(Serialize)]
pub struct WebPushSubscriptionsListResponse {
    pub subscriptions: Vec<WebPushSubscriptionSummary>,
}

#[derive(Deserialize)]
pub struct WebPushKeysInput {
    pub p256dh: String,
    pub auth: String,
}

#[derive(Deserialize)]
pub struct UpsertWebPushSubscriptionRequest {
    pub endpoint: String,
    pub keys: WebPushKeysInput,
    #[serde(default)]
    pub device_label: String,
    #[serde(default)]
    pub browser_family: String,
    #[serde(default)]
    pub is_mobile: bool,
    #[serde(default)]
    pub is_standalone: bool,
    #[serde(default)]
    pub supports_declarative: bool,
}

#[derive(Serialize)]
pub struct UpsertWebPushSubscriptionResponse {
    pub subscription: WebPushSubscriptionSummary,
    pub total_count: usize,
}

#[derive(Deserialize)]
pub struct DeleteWebPushSubscriptionRequest {
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub id: Option<i64>,
}

#[derive(Serialize)]
pub struct DeleteWebPushSubscriptionResponse {
    pub deleted: bool,
    pub remaining_count: usize,
}

#[derive(Deserialize, Default)]
pub struct TestWebPushRequest {
    #[serde(default)]
    pub endpoint: Option<String>,
}

#[derive(Serialize)]
pub struct TestWebPushItem {
    pub id: i64,
    pub device_label: String,
    pub outcome: String,
    pub status: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Serialize)]
pub struct TestWebPushResponse {
    pub delivered: usize,
    pub gone_removed: usize,
    pub failed: usize,
    pub results: Vec<TestWebPushItem>,
}

fn require_user_account_id(principal: Principal) -> Result<i64, ServerError> {
    match principal {
        Principal::User(u) => Ok(u.account_id),
        Principal::Service(_) => Err(ServerError::unauthorized("User session required")),
    }
}

/// GET /api/v1/account/web-push/config
pub async fn get_web_push_config(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
) -> Result<Response, ServerError> {
    let _account_id = require_user_account_id(principal)?;
    Ok(ok_json(WebPushConfigResponse {
        enabled: state.web_push.is_enabled(),
        vapid_public_key: state.web_push.vapid_public_key().map(str::to_owned),
    }))
}

/// GET /api/v1/account/web-push/subscriptions
pub async fn list_web_push_subscriptions(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
) -> Result<Response, ServerError> {
    let account_id = require_user_account_id(principal)?;
    let rows = state.web_push_repo().list_for_account(account_id).await?;
    let subscriptions = rows.iter().map(|r| r.to_summary()).collect();
    Ok(ok_json(WebPushSubscriptionsListResponse { subscriptions }))
}

/// POST /api/v1/account/web-push/subscriptions
pub async fn upsert_web_push_subscription(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
    AppJson(body): AppJson<UpsertWebPushSubscriptionRequest>,
) -> Result<Response, ServerError> {
    let account_id = require_user_account_id(principal)?;

    if !state.web_push.is_enabled() {
        return Err(ServerError::with_user_message(
            ErrorCode::InvalidParams,
            "Notificações Web Push ainda não estão ativadas neste servidor.",
            "POST /account/web-push/subscriptions called while WEB_PUSH_ENABLED=false",
        ));
    }

    let endpoint = body.endpoint.trim();
    validate_web_push_endpoint(endpoint, state.web_push.allow_insecure_test_endpoints()).map_err(
        |reason| {
            ServerError::with_user_message(
                ErrorCode::InvalidParams,
                "Endpoint de notificação do navegador inválido.",
                format!("Invalid web push endpoint: {reason}"),
            )
        },
    )?;

    let p256dh = body.keys.p256dh.trim();
    let auth = body.keys.auth.trim();
    validate_subscription_keys(p256dh, auth).map_err(|reason| {
        ServerError::with_user_message(
            ErrorCode::InvalidParams,
            "Chaves de criptografia do navegador inválidas.",
            format!("Invalid web push subscription keys: {reason}"),
        )
    })?;

    let device_label: String = body.device_label.trim().chars().take(80).collect();
    let browser_family: String = body
        .browser_family
        .trim()
        .to_ascii_lowercase()
        .chars()
        .take(32)
        .collect();
    let browser_family = if browser_family.is_empty() {
        "unknown".to_string()
    } else {
        browser_family
    };

    let now = state.clock.now();
    let repo = state.web_push_repo();
    let saved = repo
        .upsert_subscription(UpsertWebPushSubscription {
            account_id,
            endpoint,
            p256dh,
            auth,
            device_label: &device_label,
            browser_family: &browser_family,
            is_mobile: body.is_mobile,
            is_standalone: body.is_standalone,
            supports_declarative: body.supports_declarative,
            now,
        })
        .await?;

    let all = repo.list_for_account(account_id).await?;
    tracing::info!(
        account_id = account_id,
        browser_family = %browser_family,
        is_mobile = body.is_mobile,
        is_standalone = body.is_standalone,
        supports_declarative = body.supports_declarative,
        total_subscriptions = all.len(),
        "Web Push subscription upserted"
    );
    Ok(ok_json(UpsertWebPushSubscriptionResponse {
        subscription: saved.to_summary(),
        total_count: all.len(),
    }))
}

/// DELETE /api/v1/account/web-push/subscriptions
pub async fn delete_web_push_subscription(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
    AppJson(body): AppJson<DeleteWebPushSubscriptionRequest>,
) -> Result<Response, ServerError> {
    let account_id = require_user_account_id(principal)?;
    let repo = state.web_push_repo();

    let deleted = if let Some(endpoint) = body.endpoint.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        repo.delete_by_endpoint(account_id, endpoint).await?
    } else if let Some(id) = body.id {
        repo.delete_by_id(account_id, id).await?
    } else {
        return Err(ServerError::with_user_message(
            ErrorCode::InvalidParams,
            "Informe o endpoint ou o ID da assinatura para remover.",
            "Missing endpoint or id in DELETE /account/web-push/subscriptions",
        ));
    };

    let remaining = repo.list_for_account(account_id).await?;
    Ok(ok_json(DeleteWebPushSubscriptionResponse {
        deleted,
        remaining_count: remaining.len(),
    }))
}

/// POST /api/v1/account/web-push/test
pub async fn post_web_push_test(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
    AppJson(body): AppJson<TestWebPushRequest>,
) -> Result<Response, ServerError> {
    let account_id = require_user_account_id(principal)?;
    if !state.web_push.is_enabled() {
        return Err(ServerError::with_user_message(
            ErrorCode::InvalidParams,
            "Notificações Web Push não estão ativadas neste servidor.",
            "POST /account/web-push/test while disabled",
        ));
    }

    let repo = state.web_push_repo();
    let mut subs = repo.list_for_account(account_id).await?;
    if let Some(ep) = body.endpoint.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        subs.retain(|s| s.endpoint == ep);
    }

    let now = state.clock.now();
    let mut delivered = 0usize;
    let mut gone_removed = 0usize;
    let mut failed = 0usize;
    let mut results = Vec::with_capacity(subs.len());

    for sub in subs {
        let target = WebPushTarget {
            endpoint: &sub.endpoint,
            p256dh: &sub.p256dh,
            auth: &sub.auth,
            supports_declarative: sub.supports_declarative,
        };
        match state.web_push.send_test_notification(&target).await {
            Ok(WebPushDeliveryOutcome::Delivered { status }) => {
                delivered += 1;
                let _ = repo.mark_delivery_success(sub.id, now).await;
                results.push(TestWebPushItem {
                    id: sub.id,
                    device_label: sub.device_label,
                    outcome: "delivered".to_string(),
                    status,
                    detail: None,
                });
            }
            Ok(WebPushDeliveryOutcome::Gone { status }) => {
                gone_removed += 1;
                let _ = repo.delete_by_endpoint_any(&sub.endpoint).await;
                results.push(TestWebPushItem {
                    id: sub.id,
                    device_label: sub.device_label,
                    outcome: "gone".to_string(),
                    status,
                    detail: Some("Assinatura expirada foi removida automaticamente.".to_string()),
                });
            }
            Ok(WebPushDeliveryOutcome::TransientFailure { status, detail }) => {
                failed += 1;
                let _ = repo.mark_delivery_failure(sub.id).await;
                results.push(TestWebPushItem {
                    id: sub.id,
                    device_label: sub.device_label,
                    outcome: "failed".to_string(),
                    status,
                    detail: Some(detail),
                });
            }
            Ok(WebPushDeliveryOutcome::Disabled) => {}
            Err(err) => {
                failed += 1;
                let _ = repo.mark_delivery_failure(sub.id).await;
                results.push(TestWebPushItem {
                    id: sub.id,
                    device_label: sub.device_label,
                    outcome: "error".to_string(),
                    status: 0,
                    detail: Some(err.to_string()),
                });
            }
        }
    }

    tracing::info!(
        account_id = account_id,
        delivered = delivered,
        gone_removed = gone_removed,
        failed = failed,
        "Completed Web Push test request"
    );

    Ok(ok_json(TestWebPushResponse {
        delivered,
        gone_removed,
        failed,
        results,
    }))
}
