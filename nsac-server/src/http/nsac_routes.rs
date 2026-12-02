use std::future::Future;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const REFRESH_WINDOW: Duration = Duration::from_secs(300); // 5 minutes
const REFRESH_MAX_REQUESTS: usize = 10; // 10 requests per 5-minute sliding window per route bucket
const MAX_REFRESH_TRACKED_KEYS: usize = 4_096;

type RefreshRateMap = HashMap<(i64, String), VecDeque<Instant>>;

fn check_refresh_rate_limit(account_id: i64, bucket: &str) -> Result<(), u64> {
    static LIMITER: OnceLock<Mutex<RefreshRateMap>> = OnceLock::new();
    let map = LIMITER.get_or_init(|| Mutex::new(HashMap::new()));
    let Ok(mut guard) = map.lock() else {
        return Ok(());
    };
    let now = Instant::now();
    if guard.len() >= MAX_REFRESH_TRACKED_KEYS {
        guard.retain(|_, q| {
            while let Some(&front) = q.front() {
                if now.duration_since(front) >= REFRESH_WINDOW {
                    q.pop_front();
                } else {
                    break;
                }
            }
            !q.is_empty()
        });
    }
    let queue = guard.entry((account_id, bucket.to_string())).or_default();
    while let Some(&front) = queue.front() {
        if now.duration_since(front) >= REFRESH_WINDOW {
            queue.pop_front();
        } else {
            break;
        }
    }
    if queue.len() >= REFRESH_MAX_REQUESTS {
        let oldest = queue.front().copied().unwrap_or(now);
        let retry_secs = REFRESH_WINDOW
            .saturating_sub(now.duration_since(oldest))
            .as_secs()
            .max(1);
        return Err(retry_secs);
    }
    queue.push_back(now);
    Ok(())
}

use axum::extract::{Path, RawQuery, State};
use axum::http::HeaderMap;
use axum::response::Response;
use nsac_core::error::{AppError, ErrorCode};
use nsac_core::filters::{QueryFilter, filter_query};
use nsac_core::models::{AllYearsResponse, NsacSessionCookies};
use serde::Serialize;

use crate::auth::{DualAuth, SCOPE_NSAC_READ, resolve_target_account};
use crate::db::accounts::{CTI_CLASSES, normalize_class_code};
use crate::db::snapshots::compute_strong_etag;
use crate::error::ServerError;
use crate::http::envelope::etag_or_304_response;
use crate::http::extract::{parse_ficha_id, parse_query_pairs, parse_target_query};
use crate::state::{AppState, CachedBoletim, CachedSnapshot, RouteKey};

pub fn canonicalize_boletim(boletim: &mut AllYearsResponse) {
    boletim
        .data
        .sort_by(|a, b| a.year.cmp(&b.year).then_with(|| a.title.cmp(&b.title)));
    for year in &mut boletim.data {
        year.grades
            .sort_by(|a, b| a.subject_name.cmp(&b.subject_name));
        for subject in &mut year.grades {
            subject.bimesters.sort_by_key(|b| b.bimester);
        }
    }
    boletim.user_current_year = boletim.data.len();
}

async fn execute_nsac_with_refresh<T, F, Fut>(
    state: &AppState,
    account_id: i64,
    mut op: F,
) -> Result<T, ServerError>
where
    F: FnMut(NsacSessionCookies) -> Fut,
    Fut: Future<Output = Result<(T, Option<NsacSessionCookies>), AppError>>,
{
    let secrets = state
        .accounts()
        .get_decrypted_credentials(&state.crypto, account_id)
        .await?
        .ok_or_else(|| ServerError::user_not_linked("Conta não encontrada."))?;

    if !secrets.active {
        return Err(ServerError::forbidden("A conta está desativada."));
    }

    if let Some(cookies) = secrets.cookies {
        let attempt = {
            let _permit = state.semaphore.acquire().await?;
            op(cookies).await
        };

        match attempt {
            Ok((value, maybe_rotated)) => {
                if let Some(ref rotated) = maybe_rotated {
                    state
                        .accounts()
                        .update_cookies(&state.crypto, account_id, rotated, state.clock.now())
                        .await?;
                }
                return Ok(value);
            }
            Err(err) if err.code == ErrorCode::NsacAuthExpired => {}
            Err(err) => return Err(ServerError::from(err)),
        }
    }

    let fresh_cookies = {
        let _permit = state.semaphore.acquire().await?;
        state
            .nsac
            .login(&secrets.nsac_email, secrets.password.as_str())
            .await?
    };

    state
        .accounts()
        .update_cookies(
            &state.crypto,
            account_id,
            &fresh_cookies,
            state.clock.now(),
        )
        .await?;

    let retry = {
        let _permit = state.semaphore.acquire().await?;
        op(fresh_cookies).await
    };

    match retry {
        Ok((value, maybe_rotated)) => {
            if let Some(ref rotated) = maybe_rotated {
                state
                    .accounts()
                    .update_cookies(&state.crypto, account_id, rotated, state.clock.now())
                    .await?;
            }
            Ok(value)
        }
        Err(err) => Err(ServerError::from(err)),
    }
}

async fn fetch_and_persist_boletim(
    state: &AppState,
    account_id: i64,
) -> Result<CachedBoletim, ServerError> {
    let nsac = state.nsac.clone();
    let mut live_boletim =
        execute_nsac_with_refresh(state, account_id, move |cookies| {
            let client = nsac.clone();
            async move { client.fetch_boletim(&cookies).await }
        })
        .await?;

    canonicalize_boletim(&mut live_boletim);

    let now = state.clock.now();
    if let Some(code) = live_boletim
        .current_class_code()
        .and_then(normalize_class_code)
    {
        if !CTI_CLASSES.contains(&code.as_str()) {
            tracing::warn!(
                class_code = %code,
                "Derived NSAC class_code is outside known CTI_CLASSES"
            );
        }
        state
            .accounts()
            .update_class_code(account_id, &code, now)
            .await?;
    }

    // Capture the pre-upsert snapshot BEFORE overwriting DB grades so that if this manual refresh
    // discovers a class-wide M.T. hash change ahead of Sentinel's schedule, we preserve the exact
    // subject diff for Discord broadcast and classmate FCM push fan-out.
    let prev_boletim = state.boletim().get_boletim(account_id).await.ok().flatten();

    state
        .boletim()
        .upsert_boletim(account_id, &live_boletim)
        .await?;

    let canonical = state
        .boletim()
        .get_boletim(account_id)
        .await?
        .unwrap_or(live_boletim);

    for year_info in &canonical.data {
        state
            .caches
            .invalidate_ranking_year(i32::from(year_info.year))
            .await;
    }

    let raw_code = canonical
        .current_class_code()
        .and_then(normalize_class_code);
    if raw_code.as_deref().is_some_and(|c| c.starts_with("INI"))
        && let Some(latest_year) = canonical.data.iter().map(|y| i32::from(y.year)).max()
        && let Err(err) = state.ranking().sync_ini_ab_accounts_for_year(latest_year).await
    {
        tracing::warn!(
            account_id,
            school_year = latest_year,
            error = %err,
            "Failed to sync INI A/B subclass after boletim refresh"
        );
    }

    let resolved_code = state
        .accounts()
        .find_by_id(account_id)
        .await
        .ok()
        .flatten()
        .and_then(|a| a.class_code)
        .or(raw_code);

    if let Some(code) = resolved_code {
        let fresh_hash = nsac_core::sentinel::compute_class_grade_hash(&canonical);
        if let Ok(Some(mut st)) = state.sentinel().get_class_state(&code).await
            && st.last_class_hash.as_deref() != Some(fresh_hash.as_str())
        {
            if prev_boletim.is_some() {
                let state_bg = state.clone();
                let canonical_bg = canonical.clone();
                tokio::spawn(async move {
                    crate::sentinel::handle_manual_refresh_class_change(
                        state_bg,
                        code,
                        account_id,
                        prev_boletim,
                        canonical_bg,
                        fresh_hash,
                    )
                    .await;
                });
            } else {
                st.next_check_at = now;
                st.updated_at = now;
                let _ = state.sentinel().upsert_class_state(&st).await;
            }
        }
    }

    let etag = compute_strong_etag(&canonical)?;
    let cached = CachedBoletim {
        data: Arc::new(canonical),
        etag,
        cached_at: now,
    };
    state
        .caches
        .boletim
        .insert(account_id, cached.clone())
        .await;
    Ok(cached)
}

pub async fn get_boletim(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
) -> Result<Response, ServerError> {
    let pairs = parse_query_pairs(raw_query.as_deref());
    let target_query = parse_target_query(&pairs)?;
    let target = resolve_target_account(
        &state,
        &principal,
        SCOPE_NSAC_READ,
        target_query.account_id,
        target_query.discord_id.as_deref(),
    )
    .await?;

    let filter_pairs = pairs
        .into_iter()
        .filter(|(k, _)| !matches!(k.trim(), "account_id" | "discord_id" | "refresh"));
    let query_filter = QueryFilter::from_query_pairs(filter_pairs)?;

    let cached = if target_query.refresh {
        if let Err(retry_secs) = check_refresh_rate_limit(target.account_id, "boletim") {
            let msg = format!(
                "Limite de 10 atualizações a cada 5 minutos atingido. Tente novamente em {retry_secs}s."
            );
            return Err(ServerError::rate_limited(
                msg,
                "Boletim manual refresh rate limit exceeded",
            ));
        }
        fetch_and_persist_boletim(&state, target.account_id).await?
    } else if let Some(hit) = state.caches.boletim.get(&target.account_id).await {
        hit
    } else if let Some(mut db_boletim) = state.boletim().get_boletim(target.account_id).await? {
        canonicalize_boletim(&mut db_boletim);
        let etag = compute_strong_etag(&db_boletim)?;
        let entry = CachedBoletim {
            data: Arc::new(db_boletim),
            etag,
            cached_at: state.clock.now(),
        };
        state
            .caches
            .boletim
            .insert(target.account_id, entry.clone())
            .await;
        entry
    } else {
        fetch_and_persist_boletim(&state, target.account_id).await?
    };

    let now = state.clock.now();
    let class_code = target
        .class_code
        .as_deref()
        .or_else(|| cached.data.current_class_code());
    let next_poll_hint_secs = match class_code.and_then(normalize_class_code) {
        Some(ref code) => state.heuristic.record_api_activity(code, now).await?,
        None => state.heuristic.get_poll_hint_secs(None, now).await,
    };

    if query_filter == QueryFilter::default() {
        etag_or_304_response(
            &headers,
            cached.data.as_ref(),
            &cached.etag,
            Some(next_poll_hint_secs),
        )
    } else {
        let filtered = filter_query(cached.data.as_ref(), &query_filter)?;
        let post_filter_etag = compute_strong_etag(&filtered)?;
        etag_or_304_response(
            &headers,
            &filtered,
            &post_filter_etag,
            Some(next_poll_hint_secs),
        )
    }
}

async fn handle_auxiliary_route<T, F, Fut>(
    state: AppState,
    principal: crate::auth::Principal,
    raw_query: Option<String>,
    headers: HeaderMap,
    route_key: RouteKey,
    fetch_fn: F,
) -> Result<Response, ServerError>
where
    T: Serialize,
    F: FnMut(NsacSessionCookies) -> Fut,
    Fut: Future<Output = Result<(T, Option<NsacSessionCookies>), AppError>>,
{
    let pairs = parse_query_pairs(raw_query.as_deref());
    let target_query = parse_target_query(&pairs)?;
    let target = resolve_target_account(
        &state,
        &principal,
        SCOPE_NSAC_READ,
        target_query.account_id,
        target_query.discord_id.as_deref(),
    )
    .await?;

    let route_key_str = route_key.as_str();
    let cache_key = (target.account_id, route_key_str.clone());

    if target_query.refresh
        && let Err(retry_secs) = check_refresh_rate_limit(target.account_id, &route_key_str)
    {
        let msg = format!(
            "Limite de 10 atualizações a cada 5 minutos atingido. Tente novamente em {retry_secs}s."
        );
        return Err(ServerError::rate_limited(
            msg,
            "Auxiliary route manual refresh rate limit exceeded",
        ));
    }

    let (payload_json, etag) = if !target_query.refresh
        && let Some(hit) = state.caches.snapshots.get(&cache_key).await
    {
        (hit.payload_json, hit.etag)
    } else {
        match execute_nsac_with_refresh(&state, target.account_id, fetch_fn).await {
            Ok(value) => {
                let payload_json = serde_json::to_value(&value)?;
                let etag = compute_strong_etag(&payload_json)?;
                let now = state.clock.now();

                state
                    .snapshots()
                    .upsert(target.account_id, &route_key_str, &payload_json, &etag, now)
                    .await?;
                state
                    .caches
                    .snapshots
                    .insert(
                        cache_key,
                        CachedSnapshot {
                            payload_json: payload_json.clone(),
                            etag: etag.clone(),
                            updated_at: now,
                        },
                    )
                    .await;

                (payload_json, etag)
            }
            Err(err)
                if err.error_code() == ErrorCode::NsacUnavailable && !target_query.refresh =>
            {
                if let Some(snap) = state
                    .snapshots()
                    .get(target.account_id, &route_key_str)
                    .await?
                {
                    state
                        .caches
                        .snapshots
                        .insert(
                            cache_key,
                            CachedSnapshot {
                                payload_json: snap.payload_json.clone(),
                                etag: snap.etag.clone(),
                                updated_at: snap.updated_at,
                            },
                        )
                        .await;
                    (snap.payload_json, snap.etag)
                } else {
                    return Err(err);
                }
            }
            Err(err) => return Err(err),
        }
    };

    let next_poll_hint_secs = state
        .heuristic
        .get_poll_hint_secs(target.class_code.as_deref(), state.clock.now())
        .await;

    etag_or_304_response(&headers, payload_json, &etag, Some(next_poll_hint_secs))
}

pub async fn get_home(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
) -> Result<Response, ServerError> {
    let nsac = state.nsac.clone();
    handle_auxiliary_route(
        state,
        principal,
        raw_query,
        headers,
        RouteKey::Home,
        move |cookies| {
            let client = nsac.clone();
            async move { client.fetch_home(&cookies).await }
        },
    )
    .await
}

pub async fn get_atrasos(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
) -> Result<Response, ServerError> {
    let nsac = state.nsac.clone();
    handle_auxiliary_route(
        state,
        principal,
        raw_query,
        headers,
        RouteKey::Atrasos,
        move |cookies| {
            let client = nsac.clone();
            async move { client.fetch_atrasos(&cookies).await }
        },
    )
    .await
}

pub async fn get_saidas(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
) -> Result<Response, ServerError> {
    let nsac = state.nsac.clone();
    handle_auxiliary_route(
        state,
        principal,
        raw_query,
        headers,
        RouteKey::Saidas,
        move |cookies| {
            let client = nsac.clone();
            async move { client.fetch_saidas(&cookies).await }
        },
    )
    .await
}

pub async fn get_ficha_list(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
) -> Result<Response, ServerError> {
    let nsac = state.nsac.clone();
    handle_auxiliary_route(
        state,
        principal,
        raw_query,
        headers,
        RouteKey::FichaList,
        move |cookies| {
            let client = nsac.clone();
            async move { client.fetch_ficha_avaliacao(&cookies).await }
        },
    )
    .await
}

pub async fn get_ficha_detail(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
    Path(raw_id): Path<String>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
) -> Result<Response, ServerError> {
    let id = parse_ficha_id(&raw_id)?;
    let nsac = state.nsac.clone();
    handle_auxiliary_route(
        state,
        principal,
        raw_query,
        headers,
        RouteKey::FichaDetail(id),
        move |cookies| {
            let client = nsac.clone();
            async move { client.fetch_ficha_avaliacao_detail(&cookies, id).await }
        },
    )
    .await
}

/// Short-lived links to a ficha PDF, so it can be opened in the phone's browser (which can't
/// send the app's bearer token). The PDF is fetched once when the link is created and kept in
/// memory only until the link expires.
const FICHA_PDF_LINK_TTL: Duration = Duration::from_secs(120);
const FICHA_PDF_MAX_ENTRIES: usize = 128;

struct FichaPdfLink {
    account_id: i64,
    bimester: u8,
    pdf: Arc<Vec<u8>>,
    created: Instant,
}

static FICHA_PDF_LINKS: OnceLock<Mutex<HashMap<String, FichaPdfLink>>> = OnceLock::new();

fn ficha_pdf_links() -> std::sync::MutexGuard<'static, HashMap<String, FichaPdfLink>> {
    FICHA_PDF_LINKS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

#[derive(Serialize)]
struct FichaPdfLinkPayload {
    /// Path (on the API host) that serves the PDF without authentication until it expires.
    url: String,
    expires_in_secs: u64,
}

/// POST /api/v1/nsac/ficha-avaliacao/{id}/pdf-link
pub async fn create_ficha_pdf_link(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
    Path(raw_id): Path<String>,
    RawQuery(raw_query): RawQuery,
) -> Result<Response, ServerError> {
    let id = parse_ficha_id(&raw_id)?;
    let pairs = parse_query_pairs(raw_query.as_deref());
    let target_query = parse_target_query(&pairs)?;
    let target = resolve_target_account(
        &state,
        &principal,
        SCOPE_NSAC_READ,
        target_query.account_id,
        target_query.discord_id.as_deref(),
    )
    .await?;

    let nsac = state.nsac.clone();
    let pdf = execute_nsac_with_refresh(&state, target.account_id, move |cookies| {
        let client = nsac.clone();
        async move { client.fetch_ficha_avaliacao_pdf(&cookies, id).await }
    })
    .await?
    .ok_or_else(|| ServerError::not_found("Ficha not released by the NSAC yet"))?;

    // Extract INI A/B subclass anchor from the dompdf PDF (only applies to INI1..INI3).
    if let Some(ini_ab) = crate::db::ranking::extract_ini_ab_from_pdf(&pdf) {
        let hint_payload = serde_json::json!({
            "class_code": ini_ab,
            "bimester": id,
        });
        if let Ok(etag) = compute_strong_etag(&hint_payload) {
            let now = chrono::Utc::now();
            if state
                .snapshots()
                .upsert(target.account_id, "ficha_class_hint", &hint_payload, &etag, now)
                .await
                .is_ok()
            {
                state.caches.invalidate_all_rankings().await;
                let state_bg = state.clone();
                let sync_year = chrono::Datelike::year(&now);
                tokio::spawn(async move {
                    if let Err(err) = state_bg
                        .ranking()
                        .sync_ini_ab_accounts_for_year(sync_year)
                        .await
                    {
                        tracing::warn!(
                            school_year = sync_year,
                            error = %err,
                            "Failed to sync INI A/B subclasses after ficha_class_hint discovery"
                        );
                    }
                });
            }
        }
    }

    let token = hex::encode(rand::random::<[u8; 24]>());
    {
        let mut links = ficha_pdf_links();
        links.retain(|_, l| l.created.elapsed() < FICHA_PDF_LINK_TTL);
        // One live link per account and bimester is enough.
        links.retain(|_, l| !(l.account_id == target.account_id && l.bimester == id));
        if links.len() >= FICHA_PDF_MAX_ENTRIES
            && let Some(oldest_key) = links
                .iter()
                .min_by_key(|(_, l)| l.created)
                .map(|(k, _)| k.clone())
        {
            links.remove(&oldest_key);
        }
        links.insert(
            token.clone(),
            FichaPdfLink { account_id: target.account_id, bimester: id, pdf: Arc::new(pdf), created: Instant::now() },
        );
    }
    Ok(crate::http::envelope::ok_json(FichaPdfLinkPayload {
        url: format!("/api/v1/nsac/ficha-avaliacao/pdf/{token}"),
        expires_in_secs: FICHA_PDF_LINK_TTL.as_secs(),
    }))
}

/// GET /api/v1/nsac/ficha-avaliacao/pdf/{token} — the original PDF, inline (open/print/save).
pub async fn get_ficha_pdf(Path(token): Path<String>) -> Response {
    use axum::http::{HeaderValue, StatusCode, header};
    use axum::response::IntoResponse;

    let link = {
        let mut links = ficha_pdf_links();
        links.retain(|_, l| l.created.elapsed() < FICHA_PDF_LINK_TTL);
        links
            .get(&token)
            .map(|l| (l.bimester, l.pdf.clone()))
    };
    let Some((bimester, pdf)) = link else {
        let page = "<!doctype html><meta charset=utf-8><meta name=viewport content=\"width=device-width\">\
            <title>n²sac</title><body style=\"font-family:sans-serif;padding:24px\">\
            <h2>Link expirado</h2><p>Volte ao n²sac e toque em <b>Abrir PDF</b> de novo.</p></body>";
        let mut res = (StatusCode::NOT_FOUND, page).into_response();
        res.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
        res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        return res;
    };

    let mut res = (StatusCode::OK, pdf.as_ref().clone()).into_response();
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/pdf"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    if let Ok(v) = HeaderValue::from_str(&format!(
        "inline; filename=\"ficha-avaliacao-{bimester}-bimestre.pdf\""
    )) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    res
}

struct BoletimPdfLink {
    account_id: i64,
    year: u16,
    pdf: Arc<Vec<u8>>,
    created: Instant,
}

static BOLETIM_PDF_LINKS: OnceLock<Mutex<HashMap<String, BoletimPdfLink>>> = OnceLock::new();

fn boletim_pdf_links() -> std::sync::MutexGuard<'static, HashMap<String, BoletimPdfLink>> {
    BOLETIM_PDF_LINKS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn prettify_student_name_from_email(email: &str) -> String {
    let local = email.split('@').next().unwrap_or(email);
    let parts: Vec<String> = local
        .split(['.', '_', '-'])
        .filter(|p| !p.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => {
                    let mut s = first.to_uppercase().to_string();
                    s.push_str(&chars.as_str().to_lowercase());
                    s
                }
                None => String::new(),
            }
        })
        .collect();
    if parts.is_empty() {
        "Estudante".to_string()
    } else {
        parts.join(" ")
    }
}

async fn build_boletim_pdf_from_db(
    state: &AppState,
    account_id: i64,
    requested_year: Option<u16>,
) -> Result<(u16, Vec<u8>), ServerError> {
    let account = state
        .accounts()
        .find_by_id(account_id)
        .await?
        .ok_or_else(|| ServerError::not_found("Account not found"))?;

    let mut boletim = state
        .boletim()
        .get_boletim(account_id)
        .await?
        .ok_or_else(|| {
            ServerError::not_found("Nenhum boletim sincronizado no banco de dados ainda.")
        })?;
    if boletim.data.is_empty() {
        return Err(ServerError::not_found(
            "Nenhum boletim sincronizado no banco de dados ainda.",
        ));
    }
    canonicalize_boletim(&mut boletim);

    let chosen_year = if let Some(yr) = requested_year {
        boletim
            .data
            .iter()
            .find(|y| y.year == yr)
            .ok_or_else(|| ServerError::not_found("Ano letivo não encontrado no boletim."))?
    } else {
        boletim
            .data
            .iter()
            .max_by_key(|y| y.year)
            .ok_or_else(|| ServerError::not_found("Nenhum ano letivo encontrado no boletim."))?
    };

    let display_name: Option<String> = sqlx::query_scalar(
        "SELECT display_name FROM account_profiles WHERE account_id = $1",
    )
    .bind(account_id)
    .fetch_optional(&state.db)
    .await
    .ok()
    .flatten()
    .flatten()
    .filter(|s: &String| !s.trim().is_empty());

    let student_name =
        display_name.unwrap_or_else(|| prettify_student_name_from_email(&account.nsac_email));
    let class_code = account
        .class_code
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(chosen_year.class_code())
        .to_string();

    let meta = crate::boletim_pdf::BoletimPdfMeta {
        student_name,
        class_code,
        generated_at: state.clock.now(),
    };
    let pdf_bytes = crate::boletim_pdf::render_boletim_pdf(chosen_year, &meta);
    Ok((chosen_year.year, pdf_bytes))
}

fn parse_optional_year_query(pairs: &[(String, String)]) -> Result<Option<u16>, ServerError> {
    for (k, v) in pairs {
        if k.trim().eq_ignore_ascii_case("year") {
            let trimmed = v.trim();
            if trimmed.is_empty() {
                continue;
            }
            let parsed = trimmed
                .parse::<u16>()
                .map_err(|_| ServerError::invalid_params("Parâmetro 'year' inválido."))?;
            return Ok(Some(parsed));
        }
    }
    Ok(None)
}

/// GET /api/v1/nsac/boletim/pdf?year=2026 — renders the student's boletim PDF directly from DB.
pub async fn get_boletim_pdf(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
    RawQuery(raw_query): RawQuery,
) -> Result<Response, ServerError> {
    use axum::http::{HeaderValue, StatusCode, header};
    use axum::response::IntoResponse;

    let pairs = parse_query_pairs(raw_query.as_deref());
    let target_query = parse_target_query(&pairs)?;
    let requested_year = parse_optional_year_query(&pairs)?;
    let target = resolve_target_account(
        &state,
        &principal,
        SCOPE_NSAC_READ,
        target_query.account_id,
        target_query.discord_id.as_deref(),
    )
    .await?;

    let (year, pdf) = build_boletim_pdf_from_db(&state, target.account_id, requested_year).await?;

    let mut res = (StatusCode::OK, pdf).into_response();
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/pdf"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    if let Ok(v) = HeaderValue::from_str(&format!(
        "inline; filename=\"boletim-n2sac-{year}.pdf\""
    )) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    Ok(res)
}

/// POST /api/v1/nsac/boletim/pdf-link?year=2026 — creates a short-lived unauthenticated download URL.
pub async fn create_boletim_pdf_link(
    State(state): State<AppState>,
    DualAuth(principal): DualAuth,
    RawQuery(raw_query): RawQuery,
) -> Result<Response, ServerError> {
    let pairs = parse_query_pairs(raw_query.as_deref());
    let target_query = parse_target_query(&pairs)?;
    let requested_year = parse_optional_year_query(&pairs)?;
    let target = resolve_target_account(
        &state,
        &principal,
        SCOPE_NSAC_READ,
        target_query.account_id,
        target_query.discord_id.as_deref(),
    )
    .await?;

    let (year, pdf) = build_boletim_pdf_from_db(&state, target.account_id, requested_year).await?;

    let token = hex::encode(rand::random::<[u8; 24]>());
    {
        let mut links = boletim_pdf_links();
        links.retain(|_, l| l.created.elapsed() < FICHA_PDF_LINK_TTL);
        links.retain(|_, l| !(l.account_id == target.account_id && l.year == year));
        if links.len() >= FICHA_PDF_MAX_ENTRIES
            && let Some(oldest_key) = links
                .iter()
                .min_by_key(|(_, l)| l.created)
                .map(|(k, _)| k.clone())
        {
            links.remove(&oldest_key);
        }
        links.insert(
            token.clone(),
            BoletimPdfLink {
                account_id: target.account_id,
                year,
                pdf: Arc::new(pdf),
                created: Instant::now(),
            },
        );
    }

    Ok(crate::http::envelope::ok_json(FichaPdfLinkPayload {
        url: format!("/api/v1/nsac/boletim/pdf-download/{token}"),
        expires_in_secs: FICHA_PDF_LINK_TTL.as_secs(),
    }))
}

/// GET /api/v1/nsac/boletim/pdf-download/{token}
pub async fn download_boletim_pdf_by_token(Path(token): Path<String>) -> Response {
    use axum::http::{HeaderValue, StatusCode, header};
    use axum::response::IntoResponse;

    let link = {
        let mut links = boletim_pdf_links();
        links.retain(|_, l| l.created.elapsed() < FICHA_PDF_LINK_TTL);
        links.get(&token).map(|l| (l.year, l.pdf.clone()))
    };
    let Some((year, pdf)) = link else {
        let page = "<!doctype html><meta charset=utf-8><meta name=viewport content=\"width=device-width\">\
            <title>n²sac</title><body style=\"font-family:sans-serif;padding:24px\">\
            <h2>Link expirado</h2><p>Volte ao n²sac e toque em <b>Compartilhar PDF</b> novamente.</p></body>";
        let mut res = (StatusCode::NOT_FOUND, page).into_response();
        res.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
        res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        return res;
    };

    let mut res = (StatusCode::OK, pdf.as_ref().clone()).into_response();
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/pdf"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    if let Ok(v) = HeaderValue::from_str(&format!(
        "inline; filename=\"boletim-n2sac-{year}.pdf\""
    )) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    res
}

