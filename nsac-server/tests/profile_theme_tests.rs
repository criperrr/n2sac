mod common;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use chrono::Utc;
use nsac_core::crypto::CryptoService;
use nsac_core::models::NsacSessionCookies;
use nsac_server::auth::seed_service_clients;
use nsac_server::config::{CacheConfig, Config, FcmConfig, SentinelConfig, ServiceKeySeed};
use nsac_server::db::{AccountRepo, AuthRepo, RankingRepo, SocialRepo};
use nsac_server::http::build_router;
use nsac_server::state::AppState;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use zeroize::Zeroizing;

const TEST_ENC_KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn crypto() -> CryptoService {
    CryptoService::from_hex_key(TEST_ENC_KEY).expect("valid test key")
}

async fn setup_app() -> (AppState, Router, String, PgPool) {
    let pool = common::test_pool().await;
    let suffix = common::unique_suffix();
    let svc_key = format!("theme-svc-key-{suffix}");
    let cfg = Config {
        http_bind: "127.0.0.1:0".parse().expect("valid SocketAddr"),
        rust_log: "warn".to_string(),
        database_url: Zeroizing::new("postgres://postgres@127.0.0.1:5432/nsac_m1_test".to_string()),
        encryption_key: Zeroizing::new(TEST_ENC_KEY.to_string()),
        service_api_keys: vec![ServiceKeySeed {
            name: format!("theme-svc-{suffix}"),
            raw_key: Zeroizing::new(svc_key.clone()),
            scopes: vec!["nsac:read".to_string()],
        }],
        user_session_ttl_secs: 3600,
        nsac_base_url: "http://127.0.0.1:9/nsac".to_string(),
        nsac_timeout_secs: 5,
        nsac_max_concurrent_requests: 2,
        sentinel: SentinelConfig {
            enabled: false,
            tick_ms: 10_000,
            cold_baseline_secs: 86_400,
            historical_radius_days: 4,
            historical_interval_secs: 7200,
            hot_min_interval_secs: 120,
            hot_max_interval_secs: 180,
            hot_duration_secs: 7200,
            api_volume_weight: 0.15,
            api_cooldown_secs: 1800,
            midnight_backoff_secs: 1800,
            jitter_max_ms: 1500,
        },
        fcm: FcmConfig {
            enabled: false,
            project_id: None,
            credentials_json: None,
            base_url: None,
            endpoint_url: None,
            oauth_token_url: None,
        },
        web_push: nsac_server::web_push::WebPushConfig::disabled(),
        cache: CacheConfig {
            boletim_ttl_secs: 60,
            snapshot_ttl_secs: 60,
            auth_ttl_secs: 0,
        },
    };
    let state = AppState::with_default_ports(cfg, pool.clone()).expect("build AppState");
    seed_service_clients(&state)
        .await
        .expect("seed service clients");
    let router = build_router(state.clone());
    (state, router, svc_key, pool)
}

async fn create_user(pool: &PgPool, tag: &str, make_public: bool) -> (i64, String) {
    let cookies = NsacSessionCookies::new("x", "s", None).expect("cookies");
    let email = format!("{tag}.{}@theme.test", common::unique_suffix());
    let acct = AccountRepo::new(pool.clone())
        .upsert_on_login(&crypto(), &email, "pw", &cookies, Some("31A"), None, None, Utc::now())
        .await
        .expect("create account");
    if make_public {
        RankingRepo::new(pool.clone())
            .set_privacy(acct.id, Some(true), Some(false), Some(true), Some(true), Some(true), Some(true))
            .await
            .expect("make profile public");
    }
    let session = AuthRepo::new(pool.clone())
        .create_user_session(acct.id, 3600, Utc::now())
        .await
        .expect("issue user session");
    (acct.id, session.token.to_string())
}

async fn send_json(
    router: &Router,
    method: Method,
    uri: &str,
    bearer: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {bearer}"));
    let req_body = match body {
        Some(v) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(v.to_string())
        }
        None => Body::empty(),
    };
    let resp = router
        .clone()
        .oneshot(builder.body(req_body).expect("build request"))
        .await
        .expect("oneshot request");
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.expect("read body");
    let parsed: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, parsed)
}

#[tokio::test]
async fn profile_theme_crud_legacy_compat_and_public_visibility() {
    let (_state, router, _svc_key, pool) = setup_app().await;
    let (owner_id, owner_tok) = create_user(&pool, "owner", true).await;
    let (_viewer_id, viewer_tok) = create_user(&pool, "viewer", true).await;

    // 1. Default profile before saving any customization (both /account/profile and /profiles/me).
    let (st, me) = send_json(&router, Method::GET, "/api/v1/profiles/me", &owner_tok, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(me["data"]["theme_enabled"], json!(false));
    assert_eq!(me["data"]["allow_theme_copy"], json!(true));
    assert_eq!(me["data"]["theme_copies_count"], json!(0));
    assert!(me["data"]["profile_theme"].is_null());

    // 2. Save a rich Monet profile theme with out-of-range values to verify sanitization + accent_hex sync.
    let (st, updated) = send_json(
        &router,
        Method::PUT,
        "/api/v1/account/profile",
        &owner_tok,
        Some(json!({
            "display_name": "Ana",
            "bio": "CTI",
            "theme_enabled": true,
            "theme_source": "theme",
            "allow_theme_copy": true,
            "profile_theme": {
                "v": 1,
                "name": "  Cyber Mint  ",
                "seed_hex": "#10a37f",
                "palette_style": "expressive",
                "contrast_level": 4.5,
                "chroma_scale": 0.05,
                "hue_shift": -250.0,
                "tone_shift": 50.0,
                "harmonize_grades": false
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(updated["data"]["theme_enabled"], json!(true));
    assert_eq!(updated["data"]["theme_source"], json!("theme"));
    assert_eq!(updated["data"]["accent_hex"], json!("#10A37F"));
    assert_eq!(updated["data"]["profile_theme"]["seed_hex"], json!("#10A37F"));
    assert_eq!(updated["data"]["profile_theme"]["name"], json!("Cyber Mint"));
    assert_eq!(updated["data"]["profile_theme"]["palette_style"], json!("expressive"));
    assert_eq!(updated["data"]["profile_theme"]["contrast_level"], json!(1.0));
    assert_eq!(updated["data"]["profile_theme"]["chroma_scale"], json!(0.2));
    assert_eq!(updated["data"]["profile_theme"]["hue_shift"], json!(-180.0));
    assert_eq!(updated["data"]["profile_theme"]["tone_shift"], json!(20.0));
    assert_eq!(updated["data"]["profile_theme"]["harmonize_grades"], json!(false));

    // 3. Public profile exposes profile_theme when theme_enabled == true.
    let (st, pub_prof) = send_json(
        &router,
        Method::GET,
        &format!("/api/v1/profiles/{owner_id}"),
        &viewer_tok,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(pub_prof["data"]["accent_hex"], json!("#10A37F"));
    assert_eq!(pub_prof["data"]["profile_theme"]["palette_style"], json!("expressive"));
    assert_eq!(pub_prof["data"]["allow_theme_copy"], json!(true));
    assert_eq!(pub_prof["data"]["theme_copies_count"], json!(0));

    // 4. Disabling theme clears accent_hex and hides profile_theme from public profile.
    let (st, disabled) = send_json(
        &router,
        Method::PUT,
        "/api/v1/profiles/me",
        &owner_tok,
        Some(json!({
            "display_name": "Ana",
            "bio": "CTI",
            "theme_enabled": false,
            "accent_hex": "#10A37F"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(disabled["data"]["theme_enabled"], json!(false));
    assert!(disabled["data"]["accent_hex"].is_null());

    let (st, pub_disabled) = send_json(
        &router,
        Method::GET,
        &format!("/api/v1/profiles/{owner_id}"),
        &viewer_tok,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(pub_disabled["data"]["profile_theme"].is_null());
    assert!(pub_disabled["data"]["accent_hex"].is_null());

    // 5. Legacy client sending ONLY accent_hex works seamlessly and produces fidelity fallback.
    let (st, legacy_saved) = send_json(
        &router,
        Method::PUT,
        "/api/v1/account/profile",
        &owner_tok,
        Some(json!({
            "display_name": "Ana",
            "bio": "Legacy APK",
            "accent_hex": "#ff5500"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(legacy_saved["data"]["theme_enabled"], json!(true));
    assert_eq!(legacy_saved["data"]["accent_hex"], json!("#FF5500"));
    assert_eq!(legacy_saved["data"]["profile_theme"]["palette_style"], json!("fidelity"));
    assert_eq!(legacy_saved["data"]["profile_theme"]["seed_hex"], json!("#FF5500"));

    // 6. Synthesizes fidelity fallback on GET /profiles/:id if profile_theme_json is NULL while theme_enabled=TRUE.
    sqlx::query(
        "UPDATE account_profiles SET profile_theme_json = NULL, theme_enabled = TRUE, accent_hex = '#224466' WHERE account_id = $1",
    )
    .bind(owner_id)
    .execute(&pool)
    .await
    .expect("nullify jsonb");

    let (st, fallback_pub) = send_json(
        &router,
        Method::GET,
        &format!("/api/v1/profiles/{owner_id}"),
        &viewer_tok,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(fallback_pub["data"]["profile_theme"]["seed_hex"], json!("#224466"));
    assert_eq!(fallback_pub["data"]["profile_theme"]["palette_style"], json!("fidelity"));
}

#[tokio::test]
async fn copy_profile_theme_enforces_guards_and_is_idempotent() {
    let (_state, router, svc_key, pool) = setup_app().await;
    let (owner_id, owner_tok) = create_user(&pool, "copyowner", true).await;
    let (copier1_id, copier1_tok) = create_user(&pool, "copier1", true).await;
    let (_copier2_id, copier2_tok) = create_user(&pool, "copier2", true).await;
    let (private_id, private_tok) = create_user(&pool, "private", false).await;

    // Enable theme on owner & private user.
    for tok in [&owner_tok, &private_tok] {
        let (st, _) = send_json(
            &router,
            Method::PUT,
            "/api/v1/account/profile",
            tok,
            Some(json!({
                "theme_enabled": true,
                "theme_source": "banner",
                "allow_theme_copy": true,
                "profile_theme": {
                    "seed_hex": "#3366FF",
                    "palette_style": "vibrant"
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
    }

    // Service principal rejected with 401.
    let svc_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/v1/profiles/{owner_id}/theme/copy"))
                .header("X-API-Key", svc_key)
                .body(Body::empty())
                .expect("svc request"),
        )
        .await
        .expect("oneshot");
    assert_eq!(svc_resp.status(), StatusCode::UNAUTHORIZED);

    // Self-copy rejected with 400.
    let (st, _) = send_json(
        &router,
        Method::POST,
        &format!("/api/v1/profiles/{owner_id}/theme/copy"),
        &owner_tok,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Private non-friend profile rejected with 404.
    let (st, _) = send_json(
        &router,
        Method::POST,
        &format!("/api/v1/profiles/{private_id}/theme/copy"),
        &copier1_tok,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // First copy succeeds: copied=true, count=1.
    let (st, r1) = send_json(
        &router,
        Method::POST,
        &format!("/api/v1/profiles/{owner_id}/theme/copy"),
        &copier1_tok,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(r1["data"]["copied"], json!(true));
    assert_eq!(r1["data"]["theme_copies_count"], json!(1));

    // Repeat copy by same user is idempotent: copied=false, count=1.
    let (st, r1_dup) = send_json(
        &router,
        Method::POST,
        &format!("/api/v1/profiles/{owner_id}/theme/copy"),
        &copier1_tok,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(r1_dup["data"]["copied"], json!(false));
    assert_eq!(r1_dup["data"]["theme_copies_count"], json!(1));

    // Distinct copier increments count to 2.
    let (st, r2) = send_json(
        &router,
        Method::POST,
        &format!("/api/v1/profiles/{owner_id}/theme/copy"),
        &copier2_tok,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(r2["data"]["copied"], json!(true));
    assert_eq!(r2["data"]["theme_copies_count"], json!(2));

    // Blocked user cannot copy (404).
    SocialRepo::new(pool.clone())
        .block(owner_id, copier1_id)
        .await
        .expect("block copier1");
    let (st, _) = send_json(
        &router,
        Method::POST,
        &format!("/api/v1/profiles/{owner_id}/theme/copy"),
        &copier1_tok,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Owner disables allow_theme_copy -> 403 FORBIDDEN (and preserves theme_copies_count=2!).
    let (st, upd) = send_json(
        &router,
        Method::PUT,
        "/api/v1/account/profile",
        &owner_tok,
        Some(json!({
            "theme_enabled": true,
            "allow_theme_copy": false,
            "profile_theme": {
                "seed_hex": "#3366FF",
                "palette_style": "vibrant"
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(upd["data"]["theme_copies_count"], json!(2));

    let (st, _) = send_json(
        &router,
        Method::POST,
        &format!("/api/v1/profiles/{owner_id}/theme/copy"),
        &copier2_tok,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Owner disables theme_enabled -> 404 NOT_FOUND.
    let (st, _) = send_json(
        &router,
        Method::PUT,
        "/api/v1/account/profile",
        &owner_tok,
        Some(json!({
            "theme_enabled": false,
            "allow_theme_copy": true
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = send_json(
        &router,
        Method::POST,
        &format!("/api/v1/profiles/{owner_id}/theme/copy"),
        &copier2_tok,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}
