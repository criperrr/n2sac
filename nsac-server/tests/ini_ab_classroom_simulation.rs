//! End-to-end simulation test for INI A/B complete separation across DB,
//! classrooms, representative voting, account profile, and re-login/refresh.

use std::io::Write as _;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::Utc;
use flate2::Compression;
use flate2::write::ZlibEncoder;
use http_body_util::BodyExt;
use nsac_core::models::{
    AllYearsResponse, ClassBiInformation, FullGrades, NsacSessionCookies, PersonalBiInformation,
    ResultData, UnifiedBimesterData, WarningValue, YearInfo,
};
use nsac_server::config::{CacheConfig, Config, FcmConfig, SentinelConfig};
use nsac_server::http::build_router;
use nsac_server::run_migrations;
use nsac_server::state::AppState;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use zeroize::Zeroizing;

fn sim_database_url() -> String {
    std::env::var("SIM_DATABASE_URL").unwrap_or_else(|_| {
        "postgres://postgres:postgres@127.0.0.1:5432/nsac_ini_sim_test".to_string()
    })
}

fn build_sim_config(db_url: String) -> Config {
    Config {
        http_bind: "127.0.0.1:0".parse().expect("bind addr"),
        rust_log: "warn".to_string(),
        database_url: Zeroizing::new(db_url),
        encryption_key: Zeroizing::new(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string(),
        ),
        service_api_keys: Vec::new(),
        user_session_ttl_secs: 3600,
        nsac_base_url: "http://127.0.0.1:1".to_string(),
        nsac_timeout_secs: 5,
        nsac_max_concurrent_requests: 2,
        sentinel: SentinelConfig {
            enabled: false,
            tick_ms: 1000,
            cold_baseline_secs: 86_400,
            historical_radius_days: 4,
            historical_interval_secs: 7200,
            hot_min_interval_secs: 120,
            hot_max_interval_secs: 180,
            hot_duration_secs: 7200,
            api_volume_weight: 0.15,
            api_cooldown_secs: 1800,
            midnight_backoff_secs: 1800,
            jitter_max_ms: 0,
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
    }
}

fn make_subject(name: &str, grade: f64, mt: f64) -> FullGrades {
    FullGrades {
        subject_name: name.to_string(),
        results: ResultData {
            grade: Some(grade),
            total_absences: 0,
        },
        bimesters: vec![UnifiedBimesterData {
            bimester: 1,
            personal: PersonalBiInformation {
                grade: Some(grade),
                absences: 0,
                recovery: false,
                recovered: None,
                recovery_code: None,
                recovery_message: None,
            },
            class: ClassBiInformation {
                average_grade: Some(mt),
            },
        }],
    }
}

fn make_boletim_with_mt(mt_mat: f64, mt_fis: f64, mt_bio: f64) -> AllYearsResponse {
    AllYearsResponse {
        warning: WarningValue::Bool(false),
        user_current_year: 0,
        data: vec![YearInfo {
            year: 2026,
            title: "INI3".to_string(),
            status: "Cursando".to_string(),
            grades: vec![
                make_subject("Matemática", 8.0, mt_mat),
                make_subject("Física", 7.5, mt_fis),
                make_subject("Biologia", 8.5, mt_bio),
            ],
            bimesters_metrics: Vec::new(),
        }],
    }
}

fn build_fake_ficha_pdf(class_tag: &str) -> Vec<u8> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(format!("BT 983 732.852 Td /F1 10.0 Tf [({class_tag})] TJ ET").as_bytes())
        .expect("compress pdf stream");
    let compressed = enc.finish().expect("finish zlib");
    let mut pdf = b"%PDF-1.4\n1 0 obj\n<< /Filter /FlateDecode >>\nstream\n".to_vec();
    pdf.extend_from_slice(&compressed);
    pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF");
    pdf
}

async fn api_call(
    router: &axum::Router,
    method: &str,
    path: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {token}"));
    let req_body = match body {
        Some(v) => {
            builder = builder.header("content-type", "application/json");
            Body::from(v.to_string())
        }
        None => Body::empty(),
    };
    let resp = router
        .clone()
        .oneshot(builder.body(req_body).expect("build request"))
        .await
        .expect("execute request");
    let status = resp.status();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("read body")
        .to_bytes();
    let json: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

#[tokio::test]
async fn simulate_ini_ab_scraping_mutation_and_voting() {
    let db_url = sim_database_url();
    let Ok(pool) = PgPool::connect(&db_url).await else {
        eprintln!("Skipping simulation: could not connect to {db_url}");
        return;
    };

    // Reset schema for a clean, deterministic simulation.
    sqlx::query("DROP SCHEMA public CASCADE")
        .execute(&pool)
        .await
        .expect("drop schema");
    sqlx::query("CREATE SCHEMA public")
        .execute(&pool)
        .await
        .expect("create schema");
    run_migrations(&pool).await.expect("run migrations");

    let state = AppState::with_default_ports(build_sim_config(db_url), pool.clone())
        .expect("build AppState");
    let router = build_router(state.clone());

    let now = Utc::now();
    let cookies = NsacSessionCookies::new("xsrf", "sess", None).expect("cookies");

    let mut group_a: Vec<(i64, String)> = Vec::new();
    let mut group_b: Vec<(i64, String)> = Vec::new();

    // 1. 12 INI3 students enter the system with raw class_code = "INI3".
    for i in 1..=6 {
        let email = format!("aluno_a{i}@unesp.br");
        let acc = state
            .accounts()
            .upsert_on_login(
                &state.crypto,
                &email,
                "pass",
                &cookies,
                Some("INI3"),
                None,
                None,
                now,
            )
            .await
            .expect("upsert A");
        state
            .boletim()
            .upsert_boletim(acc.id, &make_boletim_with_mt(8.20, 7.40, 8.60))
            .await
            .expect("boletim A");
        let sess = state
            .auth()
            .create_user_session(acc.id, 3600, now)
            .await
            .expect("session A");
        group_a.push((acc.id, sess.token.as_str().to_string()));
    }

    for i in 1..=6 {
        let email = format!("aluno_b{i}@unesp.br");
        let acc = state
            .accounts()
            .upsert_on_login(
                &state.crypto,
                &email,
                "pass",
                &cookies,
                Some("INI3"),
                None,
                None,
                now,
            )
            .await
            .expect("upsert B");
        state
            .boletim()
            .upsert_boletim(acc.id, &make_boletim_with_mt(6.50, 5.80, 7.10))
            .await
            .expect("boletim B");
        let sess = state
            .auth()
            .create_user_session(acc.id, 3600, now)
            .await
            .expect("session B");
        group_b.push((acc.id, sess.token.as_str().to_string()));
    }

    // Before scraping: everyone is still in unified INI3.
    let (st_before, ov_before) = api_call(&router, "GET", "/api/v1/classrooms/me", &group_a[0].1, None).await;
    assert_eq!(st_before, StatusCode::OK);
    assert_eq!(ov_before["data"]["room"]["class_code"], "INI3");
    assert_eq!(ov_before["data"]["room"]["member_count"], 12);
    println!(
        "[BEFORE SCRAPING] a1 room={} members={}",
        ov_before["data"]["room"]["class_code"], ov_before["data"]["room"]["member_count"]
    );

    // 2. Simulate scraping ficha-avaliacao PDF for student a1 -> discovers "INI3A".
    let pdf_bytes = build_fake_ficha_pdf("INI3A");
    let extracted = nsac_server::db::ranking::extract_ini_ab_from_pdf(&pdf_bytes)
        .expect("extract INI3A from PDF");
    assert_eq!(extracted, "INI3A");

    let hint_payload = json!({ "class_code": extracted, "bimester": 1 });
    state
        .snapshots()
        .upsert(group_a[0].0, "ficha_class_hint", &hint_payload, "etag-1", now)
        .await
        .expect("upsert ficha_class_hint");
    state.caches.invalidate_all_rankings().await;

    let updated_count = state
        .ranking()
        .sync_ini_ab_accounts_for_year(2026)
        .await
        .expect("sync INI A/B");
    println!("[AFTER SCRAPING] updated_accounts={updated_count}");
    assert_eq!(updated_count, 12);

    // 3. Verify DB + Profile + Classroom APIs all mutated completely to INI3A and INI3B.
    let remaining_raw_ini3: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM accounts WHERE active = TRUE AND class_code = 'INI3'",
    )
    .fetch_one(&pool)
    .await
    .expect("count INI3");
    assert_eq!(remaining_raw_ini3, 0, "no student may remain in raw INI3");

    let (_, prof_a1) = api_call(&router, "GET", "/api/v1/account", &group_a[0].1, None).await;
    let (_, prof_b1) = api_call(&router, "GET", "/api/v1/account", &group_b[0].1, None).await;
    assert_eq!(prof_a1["data"]["class_code"], "INI3A");
    assert_eq!(prof_b1["data"]["class_code"], "INI3B");

    let (st_a, ov_a) = api_call(&router, "GET", "/api/v1/classrooms/me", &group_a[0].1, None).await;
    let (st_b, ov_b) = api_call(&router, "GET", "/api/v1/classrooms/me", &group_b[0].1, None).await;
    assert_eq!(st_a, StatusCode::OK);
    assert_eq!(st_b, StatusCode::OK);
    assert_eq!(ov_a["data"]["room"]["class_code"], "INI3A");
    assert_eq!(ov_a["data"]["room"]["member_count"], 6);
    assert_eq!(ov_b["data"]["room"]["class_code"], "INI3B");
    assert_eq!(ov_b["data"]["room"]["member_count"], 6);
    assert_ne!(ov_a["data"]["room"]["id"], ov_b["data"]["room"]["id"]);
    println!(
        "[AFTER SCRAPING] a1 room={} (id={}, members={}) | b1 room={} (id={}, members={})",
        ov_a["data"]["room"]["class_code"],
        ov_a["data"]["room"]["id"],
        ov_a["data"]["room"]["member_count"],
        ov_b["data"]["room"]["class_code"],
        ov_b["data"]["room"]["id"],
        ov_b["data"]["room"]["member_count"],
    );

    // 4. Representative voting isolation: a1 cannot vote for b1; A and B elect separate reps.
    let (bad_vote_st, bad_vote_body) = api_call(
        &router,
        "POST",
        &format!("/api/v1/classrooms/me/representatives/votes/{}", group_b[0].0),
        &group_a[0].1,
        None,
    )
    .await;
    assert_eq!(bad_vote_st, StatusCode::FORBIDDEN);
    println!("[CROSS-VOTE BLOCKED] status={bad_vote_st} body={bad_vote_body}");

    for i in 0..3 {
        let (st, _) = api_call(
            &router,
            "POST",
            &format!("/api/v1/classrooms/me/representatives/votes/{}", group_a[5].0),
            &group_a[i].1,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        let (st_b_vote, _) = api_call(
            &router,
            "POST",
            &format!("/api/v1/classrooms/me/representatives/votes/{}", group_b[5].0),
            &group_b[i].1,
            None,
        )
        .await;
        assert_eq!(st_b_vote, StatusCode::OK);
    }

    let (_, reps_a) = api_call(&router, "GET", "/api/v1/classrooms/me", &group_a[0].1, None).await;
    let (_, reps_b) = api_call(&router, "GET", "/api/v1/classrooms/me", &group_b[0].1, None).await;
    assert_eq!(reps_a["data"]["representatives"][0]["account_id"], group_a[5].0);
    assert_eq!(reps_b["data"]["representatives"][0]["account_id"], group_b[5].0);
    println!(
        "[ELECTIONS] INI3A rep={} | INI3B rep={}",
        reps_a["data"]["representatives"][0]["account_id"],
        reps_b["data"]["representatives"][0]["account_id"]
    );

    // 5. Downgrade protection: re-login / boletim refresh with raw "INI3" must NOT overwrite INI3A.
    let re_login = state
        .accounts()
        .upsert_on_login(
            &state.crypto,
            "aluno_a1@unesp.br",
            "pass",
            &cookies,
            Some("INI3"),
            None,
            None,
            now,
        )
        .await
        .expect("re-login");
    assert_eq!(re_login.class_code.as_deref(), Some("INI3A"));

    state
        .accounts()
        .update_class_code(group_a[0].0, "INI3", now)
        .await
        .expect("update_class_code");
    let after_refresh = state
        .accounts()
        .find_by_id(group_a[0].0)
        .await
        .expect("find")
        .expect("exists");
    assert_eq!(after_refresh.class_code.as_deref(), Some("INI3A"));
    println!("[DOWNGRADE PROTECTION] a1 remained {}", after_refresh.class_code.as_deref().unwrap_or("?"));
}
