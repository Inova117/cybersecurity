#![forbid(unsafe_code)]
//! `aegis-server`: Ultra-lightweight HTTP/1.1 + HTTP/2 `Decide-Only` Data-Plane (`AEGIS-L7` v0.1).
//!
//! Includes:
//! - Strict Fly.io `home_region` affinity (`fly-replay: region=<home>`) preventing multi-region split-brain.
//! - `/v1/decide` & `/v1/settle` over persistent HTTP/2 keep-alive connections (`response_body = untouched`).
//! - `OBSERVE` ("Dólares que habrías perdido hoy") vs `ENFORCE` mode with async SQLite WAL audit writer.
//! - Stripe Read-Only (`rk_live_*`) bootstrap sync + constant-time `Stripe-Signature` webhook updater.

use aegis_core::{
    validate_canonical_json_for_domain, verify_stripe_webhook_signature, AccountTier, BudgetDenial,
    CanonicalGateError, ConcurrentVerifiedPaidStore, LeaseVerdict, RequestDomain, ShardedLedgerLeaseTable,
    ShardedTokenBudgetGuard, TierBudgetPolicy,
};
use ahash::AHashMap;
use arc_swap::ArcSwap;
use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use parking_lot::Mutex;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::mpsc;

// ============================================================================
// 1. CONFIGURATION, TENANT STATE & REGION AFFINITY (BLINDAJE #1)
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum DefenseMode {
    Observe,
    Enforce,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TenantSeedConfig {
    pub tenant_id: String,
    pub api_key: String,
    pub home_region: String,
    pub mode: DefenseMode,
    pub stripe_readonly_key: Option<String>,
    pub stripe_webhook_secret: Option<String>,
}

pub struct TenantRuntime {
    pub tenant_id: String,
    pub home_region: String,
    pub mode: ArcSwap<DefenseMode>,
    pub stripe_readonly_key: Option<String>,
    pub stripe_webhook_secret: Option<String>,
    // Lock-free real-time counters for instant dashboard & ROI proof
    pub total_evaluated: AtomicU64,
    pub enforced_blocks: AtomicU64,
    pub enforced_saved_micros_usd: AtomicU64,
    pub observe_would_blocks: AtomicU64,
    pub observe_would_have_lost_micros_usd: AtomicU64,
}

impl TenantRuntime {
    pub fn from_seed(seed: &TenantSeedConfig) -> Self {
        Self {
            tenant_id: seed.tenant_id.clone(),
            home_region: seed.home_region.clone(),
            mode: ArcSwap::from_pointee(seed.mode),
            stripe_readonly_key: seed.stripe_readonly_key.clone(),
            stripe_webhook_secret: seed.stripe_webhook_secret.clone(),
            total_evaluated: AtomicU64::new(0),
            enforced_blocks: AtomicU64::new(0),
            enforced_saved_micros_usd: AtomicU64::new(0),
            observe_would_blocks: AtomicU64::new(0),
            observe_would_have_lost_micros_usd: AtomicU64::new(0),
        }
    }
}

#[derive(Clone, Debug)]
pub struct AuditLogEvent {
    pub ts_ms: u64,
    pub tenant_id: String,
    pub route_id: String,
    pub actor_id: String,
    pub mode: DefenseMode,
    pub would_block: bool,
    pub blocked: bool,
    pub verdict_code: &'static str,
    pub estimated_micros_usd: i64,
    pub latency_us: u32,
}

pub struct AppState {
    pub current_region: String,
    pub tenants_by_key: ArcSwap<AHashMap<String, Arc<TenantRuntime>>>,
    pub paid_store: Arc<ConcurrentVerifiedPaidStore>,
    pub leases: Arc<ShardedLedgerLeaseTable>,
    pub budgets: Arc<ShardedTokenBudgetGuard>,
    pub audit_tx: mpsc::Sender<AuditLogEvent>,
    pub sqlite_conn: Arc<Mutex<Connection>>,
}

#[inline]
pub fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

// ============================================================================
// 2. WIRE CONTRACTS (`/v1/decide`, `/v1/settle`, `/v1/stats`, `/v1/mode`)
// ============================================================================

#[derive(Debug, Serialize, Deserialize)]
pub struct DecideRequest {
    pub route_id: String,
    pub actor_id: String,
    #[serde(default)]
    pub stripe_customer_id: Option<String>,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub promo_code: Option<String>,
    pub domain: RequestDomain,
    #[serde(default)]
    pub estimated_micros_usd: i64,
    #[serde(default)]
    pub lease_ttl_ms: Option<u64>,
    #[serde(default)]
    pub raw_body_b64: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DecideResponse {
    pub allow: bool,
    pub mode: DefenseMode,
    pub verdict_code: String,
    pub tier: AccountTier,
    pub lease_token: u64,
    pub latency_us: u32,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SettleRequest {
    pub actor_id: String,
    #[serde(default)]
    pub promo_code: Option<String>,
    pub domain: RequestDomain,
    pub lease_token: u64,
    #[serde(default)]
    pub actual_micros_usd: i64,
    pub upstream_status: u16,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SettleResponse {
    pub settled: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TenantStatsResponse {
    pub tenant_id: String,
    pub active_region: String,
    pub home_region: String,
    pub mode: DefenseMode,
    pub total_evaluated: u64,
    pub enforced_blocks: u64,
    pub enforced_saved_micros_usd: u64,
    pub enforced_saved_usd: f64,
    pub observe_would_blocks: u64,
    pub observe_would_have_lost_micros_usd: u64,
    pub observe_would_have_lost_usd: f64,
    pub wal_persisted_events: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SetModeRequest {
    pub mode: DefenseMode,
}

// ============================================================================
// 3. SQLITE WAL TELEMETRY & PERSISTENCE (OUT-OF-BAND BATCH WRITER)
// ============================================================================

pub fn init_sqlite_wal(db_path: &str) -> Result<Connection, rusqlite::Error> {
    let conn = Connection::open(db_path)?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA busy_timeout = 2000;
         CREATE TABLE IF NOT EXISTS decision_audit_wal (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             ts_ms INTEGER NOT NULL,
             tenant_id TEXT NOT NULL,
             route_id TEXT NOT NULL,
             actor_id TEXT NOT NULL,
             mode TEXT NOT NULL,
             would_block INTEGER NOT NULL,
             blocked INTEGER NOT NULL,
             verdict_code TEXT NOT NULL,
             estimated_micros_usd INTEGER NOT NULL,
             latency_us INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_audit_tenant_ts ON decision_audit_wal(tenant_id, ts_ms);",
    )?;
    Ok(conn)
}

fn spawn_wal_writer(conn: Arc<Mutex<Connection>>, mut rx: mpsc::Receiver<AuditLogEvent>) {
    tokio::spawn(async move {
        let mut batch = Vec::with_capacity(128);
        while let Some(first) = rx.recv().await {
            batch.push(first);
            while batch.len() < 128 {
                match rx.try_recv() {
                    Ok(ev) => batch.push(ev),
                    Err(_) => break,
                }
            }
            let events_to_write: Vec<AuditLogEvent> = batch.drain(..).collect();
            let conn_clone = Arc::clone(&conn);
            let _ = tokio::task::spawn_blocking(move || {
                let mut guard = conn_clone.lock();
                if let Ok(tx) = guard.transaction() {
                    if let Ok(mut stmt) = tx.prepare_cached(
                        "INSERT INTO decision_audit_wal
                         (ts_ms, tenant_id, route_id, actor_id, mode, would_block, blocked, verdict_code, estimated_micros_usd, latency_us)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    ) {
                        for ev in events_to_write {
                            let mode_str = match ev.mode {
                                DefenseMode::Observe => "OBSERVE",
                                DefenseMode::Enforce => "ENFORCE",
                            };
                            let _ = stmt.execute(params![
                                ev.ts_ms as i64,
                                ev.tenant_id,
                                ev.route_id,
                                ev.actor_id,
                                mode_str,
                                i32::from(ev.would_block),
                                i32::from(ev.blocked),
                                ev.verdict_code,
                                ev.estimated_micros_usd,
                                ev.latency_us,
                            ]);
                        }
                    }
                    let _ = tx.commit();
                };
            })
            .await;
        }
    });
}

// ============================================================================
// 4. AUTH & FLY-REPLAY REGION AFFINITY GUARD
// ============================================================================

enum AuthOutcome {
    Authorized(Arc<TenantRuntime>),
    EarlyResponse(Response),
}

fn authenticate_and_check_region(state: &AppState, headers: &HeaderMap) -> AuthOutcome {
    let Some(auth_val) = headers.get("authorization").and_then(|v| v.to_str().ok()) else {
        return AuthOutcome::EarlyResponse(
            (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"error": "missing_bearer_token"})))
                .into_response(),
        );
    };
    let Some(token) = auth_val.strip_prefix("Bearer ").map(str::trim) else {
        return AuthOutcome::EarlyResponse(
            (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"error": "invalid_auth_scheme"})))
                .into_response(),
        );
    };

    let map = state.tenants_by_key.load();
    let Some(tenant) = map.get(token).cloned() else {
        return AuthOutcome::EarlyResponse(
            (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"error": "unknown_api_key"})))
                .into_response(),
        );
    };

    // Blindaje #1: Strict single-RAM affinity across Fly.io (`iad` vs `fra`).
    // If Anycast lands on the wrong machine, `fly-replay: region=<home>` replays internally in <0.2ms!
    if tenant.home_region != state.current_region {
        let mut resp = (
            StatusCode::TEMPORARY_REDIRECT,
            Json(serde_json::json!({
                "replay_to_region": tenant.home_region,
                "current_region": state.current_region
            })),
        )
            .into_response();
        if let Ok(hv) = HeaderValue::from_str(&format!("region={}", tenant.home_region)) {
            resp.headers_mut().insert("fly-replay", hv);
        }
        if let Ok(hv) = HeaderValue::from_str(&tenant.home_region) {
            resp.headers_mut().insert("x-aegis-home-region", hv);
        }
        return AuthOutcome::EarlyResponse(resp);
    }

    AuthOutcome::Authorized(tenant)
}

// ============================================================================
// 5. FAST-PATH HANDLERS (`/v1/decide` & `/v1/settle`)
// ============================================================================

fn map_canonical_error(err: &CanonicalGateError) -> (StatusCode, &'static str) {
    match err {
        CanonicalGateError::PayloadTooLarge413 { .. } => {
            (StatusCode::PAYLOAD_TOO_LARGE, "CANONICAL_PAYLOAD_TOO_LARGE_413")
        }
        CanonicalGateError::MaxDepthExceeded400 { .. } => {
            (StatusCode::BAD_REQUEST, "CANONICAL_MAX_DEPTH_400")
        }
        CanonicalGateError::DuplicateKeyAfterUnicodeUnescape400(_) => {
            (StatusCode::BAD_REQUEST, "CANONICAL_DUP_UNICODE_KEY_400")
        }
        CanonicalGateError::NullByteInKey400 => (StatusCode::BAD_REQUEST, "CANONICAL_NULL_KEY_400"),
        CanonicalGateError::UnsafeInteger53Overflow400 => {
            (StatusCode::BAD_REQUEST, "CANONICAL_UNSAFE_INT53_400")
        }
        CanonicalGateError::NonPositiveMonetaryOrCreditField422 { .. } => {
            (StatusCode::UNPROCESSABLE_ENTITY, "MONEY_HYGIENE_NON_POSITIVE_422")
        }
        CanonicalGateError::MalformedJson400 => (StatusCode::BAD_REQUEST, "CANONICAL_MALFORMED_JSON_400"),
    }
}

async fn handle_decide(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<DecideRequest>,
) -> Response {
    let t0 = Instant::now();
    let tenant = match authenticate_and_check_region(&state, &headers) {
        AuthOutcome::Authorized(t) => t,
        AuthOutcome::EarlyResponse(resp) => return resp,
    };

    let mode = **tenant.mode.load();
    let now_ms = unix_now_ms();
    tenant.total_evaluated.fetch_add(1, Ordering::Relaxed);

    // Shield #1: Lock-free 64-bit Robin-Hood Tier Classification (~18 ns)
    let tier = state.paid_store.lookup_actor(
        &tenant.tenant_id,
        &req.actor_id,
        req.stripe_customer_id.as_deref(),
    );

    // Decode optional base64 request slice for Canonical JSON inspection & body fingerprinting
    let decoded_body: Vec<u8> = match req.raw_body_b64.as_deref() {
        Some(b64_str) if !b64_str.is_empty() => match B64.decode(b64_str) {
            Ok(bytes) => bytes,
            Err(_) => {
                return finalize_denial(
                    &state,
                    &tenant,
                    &req,
                    mode,
                    tier,
                    StatusCode::BAD_REQUEST,
                    "INVALID_BASE64_BODY_400",
                    now_ms,
                    t0,
                );
            }
        },
        _ => Vec::new(),
    };

    // Shield #3: Low-level `jiter` Canonical JSON Gate (`max_depth <= 16`, `\uXXXX` dup-key, SafeInt53)
    if !decoded_body.is_empty() {
        if let Err(gate_err) = validate_canonical_json_for_domain(&decoded_body, req.domain) {
            let (code_http, verdict_str) = map_canonical_error(&gate_err);
            return finalize_denial(
                &state,
                &tenant,
                &req,
                mode,
                tier,
                code_http,
                verdict_str,
                now_ms,
                t0,
            );
        }
    }

    let ttl_ms = req
        .lease_ttl_ms
        .unwrap_or_else(|| req.domain.default_ttl_ms())
        .clamp(50, 300_000);
    let candidate_token = state.leases.mint_lease_token();

    // Shield #2: Zero-Sleep Atomic Ledger Lease
    // Enforced on ALL `LEDGER`/`PROMO` mutations (even VIPs cannot race-condition SQL `READ COMMITTED`),
    // and on `AI_GEN` for `ANON` & `MICRO_PAID` ($1 Dollar-Sybils).
    let enforce_exclusive_lease =
        matches!(req.domain, RequestDomain::Ledger | RequestDomain::Promo) || tier != AccountTier::VipEstablished;

    let lock_key = state.leases.compute_domain_key(
        &tenant.tenant_id,
        &req.actor_id,
        req.domain,
        req.promo_code.as_deref(),
    );

    if enforce_exclusive_lease {
        let (idem_fp, explicit_idem) = state.leases.hash_fingerprint(
            &req.route_id,
            req.idempotency_key.as_deref(),
            &decoded_body,
        );
        match state.leases.try_acquire_with_token(
            lock_key,
            idem_fp,
            explicit_idem,
            candidate_token,
            now_ms,
            ttl_ms,
        ) {
            LeaseVerdict::Acquired { .. } => {}
            LeaseVerdict::IdempotentInFlight409 => {
                return finalize_denial(
                    &state,
                    &tenant,
                    &req,
                    mode,
                    tier,
                    StatusCode::CONFLICT,
                    "IDEMPOTENT_IN_FLIGHT_409",
                    now_ms,
                    t0,
                );
            }
            LeaseVerdict::IdempotentAlreadySettled409 => {
                return finalize_denial(
                    &state,
                    &tenant,
                    &req,
                    mode,
                    tier,
                    StatusCode::CONFLICT,
                    "IDEMPOTENT_ALREADY_SETTLED_409",
                    now_ms,
                    t0,
                );
            }
            LeaseVerdict::LedgerLockedRace429 => {
                return finalize_denial(
                    &state,
                    &tenant,
                    &req,
                    mode,
                    tier,
                    StatusCode::TOO_MANY_REQUESTS,
                    "LEDGER_LOCKED_RACE_429",
                    now_ms,
                    t0,
                );
            }
        }
    }

    // Shield #4: TokenBudgetGuard (`(1m, 1h, 24h)` velocity + tier concurrency + crash sweeper)
    let actor_budget_key = state.budgets.actor_key(&tenant.tenant_id, &req.actor_id);
    let policy = TierBudgetPolicy::default_for_tier(tier);
    if let Err(budget_err) = state.budgets.try_reserve(
        actor_budget_key,
        policy,
        req.estimated_micros_usd,
        candidate_token,
        now_ms,
        ttl_ms,
    ) {
        // Clean rollback of the newly-acquired ledger lock so budget-denied requests leave zero lock residue!
        if enforce_exclusive_lease {
            state.leases.release(lock_key, candidate_token, false, now_ms);
        }
        let verdict_str = match budget_err {
            BudgetDenial::MaxConcurrencyExceeded429 { .. } => "BUDGET_MAX_CONCURRENCY_429",
            BudgetDenial::Window1mExceeded429 { .. } => "BUDGET_WINDOW_1M_EXCEEDED_429",
            BudgetDenial::Window1hExceeded429 { .. } => "BUDGET_WINDOW_1H_EXCEEDED_429",
            BudgetDenial::Window24hExceeded429 { .. } => "BUDGET_WINDOW_24H_EXCEEDED_429",
        };
        return finalize_denial(
            &state,
            &tenant,
            &req,
            mode,
            tier,
            StatusCode::TOO_MANY_REQUESTS,
            verdict_str,
            now_ms,
            t0,
        );
    }

    let latency_us = t0.elapsed().as_micros().min(u32::MAX as u128) as u32;
    (
        StatusCode::OK,
        Json(DecideResponse {
            allow: true,
            mode,
            verdict_code: "ALLOW_OK".to_string(),
            tier,
            lease_token: candidate_token,
            latency_us,
        }),
    )
        .into_response()
}

#[allow(clippy::too_many_arguments)]
fn finalize_denial(
    state: &AppState,
    tenant: &TenantRuntime,
    req: &DecideRequest,
    mode: DefenseMode,
    tier: AccountTier,
    enforce_status: StatusCode,
    verdict_code: &'static str,
    now_ms: u64,
    t0: Instant,
) -> Response {
    let latency_us = t0.elapsed().as_micros().min(u32::MAX as u128) as u32;
    let saved_micros = req.estimated_micros_usd.max(0) as u64;

    match mode {
        DefenseMode::Enforce => {
            tenant.enforced_blocks.fetch_add(1, Ordering::Relaxed);
            tenant
                .enforced_saved_micros_usd
                .fetch_add(saved_micros, Ordering::Relaxed);
            let _ = state.audit_tx.try_send(AuditLogEvent {
                ts_ms: now_ms,
                tenant_id: tenant.tenant_id.clone(),
                route_id: req.route_id.clone(),
                actor_id: req.actor_id.clone(),
                mode,
                would_block: true,
                blocked: true,
                verdict_code,
                estimated_micros_usd: req.estimated_micros_usd,
                latency_us,
            });
            (
                enforce_status,
                Json(DecideResponse {
                    allow: false,
                    mode,
                    verdict_code: verdict_code.to_string(),
                    tier,
                    lease_token: 0,
                    latency_us,
                }),
            )
                .into_response()
        }
        DefenseMode::Observe => {
            // OBSERVE mode: Never blocks production, records exact "Dollars you would have lost today"!
            tenant.observe_would_blocks.fetch_add(1, Ordering::Relaxed);
            tenant
                .observe_would_have_lost_micros_usd
                .fetch_add(saved_micros, Ordering::Relaxed);
            let _ = state.audit_tx.try_send(AuditLogEvent {
                ts_ms: now_ms,
                tenant_id: tenant.tenant_id.clone(),
                route_id: req.route_id.clone(),
                actor_id: req.actor_id.clone(),
                mode,
                would_block: true,
                blocked: false,
                verdict_code,
                estimated_micros_usd: req.estimated_micros_usd,
                latency_us,
            });
            (
                StatusCode::OK,
                Json(DecideResponse {
                    allow: true,
                    mode,
                    verdict_code: verdict_code.to_string(),
                    tier,
                    lease_token: 0,
                    latency_us,
                }),
            )
                .into_response()
        }
    }
}

async fn handle_settle(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<SettleRequest>,
) -> Response {
    let tenant = match authenticate_and_check_region(&state, &headers) {
        AuthOutcome::Authorized(t) => t,
        AuthOutcome::EarlyResponse(resp) => return resp,
    };

    let now_ms = unix_now_ms();
    let lock_key = state.leases.compute_domain_key(
        &tenant.tenant_id,
        &req.actor_id,
        req.domain,
        req.promo_code.as_deref(),
    );
    let record_idem = req.upstream_status < 500;
    let released_lease = state
        .leases
        .release(lock_key, req.lease_token, record_idem, now_ms);

    let actor_budget_key = state.budgets.actor_key(&tenant.tenant_id, &req.actor_id);
    let settled_budget = state.budgets.settle(
        actor_budget_key,
        req.lease_token,
        req.actual_micros_usd,
        req.upstream_status,
        now_ms,
    );

    (
        StatusCode::OK,
        Json(SettleResponse {
            settled: released_lease || settled_budget,
        }),
    )
        .into_response()
}

// ============================================================================
// 6. STATS, 1-CLICK MODE SWITCH & STRIPE WEBHOOK / READ-ONLY BOOTSTRAP
// ============================================================================

async fn handle_stats(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let tenant = match authenticate_and_check_region(&state, &headers) {
        AuthOutcome::Authorized(t) => t,
        AuthOutcome::EarlyResponse(resp) => return resp,
    };

    let tenant_id_q = tenant.tenant_id.clone();
    let conn_clone = Arc::clone(&state.sqlite_conn);
    let wal_count: u64 = tokio::task::spawn_blocking(move || {
        let guard = conn_clone.lock();
        guard
            .query_row(
                "SELECT COUNT(*) FROM decision_audit_wal WHERE tenant_id = ?1",
                params![tenant_id_q],
                |row| row.get::<_, i64>(0),
            )
            .unwrap_or(0) as u64
    })
    .await
    .unwrap_or(0);

    let enforced_saved_micros = tenant.enforced_saved_micros_usd.load(Ordering::Relaxed);
    let observe_lost_micros = tenant.observe_would_have_lost_micros_usd.load(Ordering::Relaxed);

    (
        StatusCode::OK,
        Json(TenantStatsResponse {
            tenant_id: tenant.tenant_id.clone(),
            active_region: state.current_region.clone(),
            home_region: tenant.home_region.clone(),
            mode: **tenant.mode.load(),
            total_evaluated: tenant.total_evaluated.load(Ordering::Relaxed),
            enforced_blocks: tenant.enforced_blocks.load(Ordering::Relaxed),
            enforced_saved_micros_usd: enforced_saved_micros,
            enforced_saved_usd: (enforced_saved_micros as f64) / 1_000_000.0,
            observe_would_blocks: tenant.observe_would_blocks.load(Ordering::Relaxed),
            observe_would_have_lost_micros_usd: observe_lost_micros,
            observe_would_have_lost_usd: (observe_lost_micros as f64) / 1_000_000.0,
            wal_persisted_events: wal_count,
        }),
    )
        .into_response()
}

async fn handle_set_mode(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<SetModeRequest>,
) -> Response {
    let tenant = match authenticate_and_check_region(&state, &headers) {
        AuthOutcome::Authorized(t) => t,
        AuthOutcome::EarlyResponse(resp) => return resp,
    };
    tenant.mode.store(Arc::new(req.mode));
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "tenant_id": tenant.tenant_id,
            "mode": req.mode
        })),
    )
        .into_response()
}

async fn handle_stripe_webhook(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let tenant = match authenticate_and_check_region(&state, &headers) {
        AuthOutcome::Authorized(t) => t,
        AuthOutcome::EarlyResponse(resp) => return resp,
    };
    let Some(secret) = tenant.stripe_webhook_secret.as_deref() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "stripe_webhook_secret_not_configured"})),
        )
            .into_response();
    };
    let Some(sig_hdr) = headers.get("stripe-signature").and_then(|v| v.to_str().ok()) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": "missing_stripe_signature"})),
        )
            .into_response();
    };

    let now_sec = unix_now_ms() / 1000;
    if let Err(code) = verify_stripe_webhook_signature(secret, sig_hdr, &body, now_sec, 300) {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"error": code}))).into_response();
    }

    if let Ok(evt) = serde_json::from_slice::<serde_json::Value>(&body) {
        if evt.get("type").and_then(|t| t.as_str()) == Some("charge.succeeded") {
            if let Some(obj) = evt.pointer("/data/object") {
                let amount = obj.get("amount_captured").or_else(|| obj.get("amount")).and_then(|v| v.as_u64()).unwrap_or(0);
                let created = obj.get("created").and_then(|v| v.as_u64()).unwrap_or(now_sec);
                let age_days = ((now_sec.saturating_sub(created)) / 86_400).min(u16::MAX as u64) as u16;

                if let Some(cus) = obj.get("customer").and_then(|v| v.as_str()) {
                    state
                        .paid_store
                        .upsert_single(&tenant.tenant_id, cus, amount, age_days);
                }
                if let Some(uid) = obj.pointer("/metadata/user_id").and_then(|v| v.as_str()) {
                    state
                        .paid_store
                        .upsert_single(&tenant.tenant_id, uid, amount, age_days);
                }
            }
        }
    }

    (StatusCode::OK, Json(serde_json::json!({"received": true}))).into_response()
}

/// 60-Second Zero-Code Bootstrap from Stripe Read-Only Key (`rk_live_*` with `rak_charge_read`).
pub async fn sync_stripe_readonly_charges(
    stripe_ro_key: &str,
    stripe_base_url: &str,
    tenant_id: &str,
    paid_store: &ConcurrentVerifiedPaidStore,
) -> Result<usize, String> {
    let client = reqwest::Client::new();
    let url = format!("{}/v1/charges?limit=100", stripe_base_url.trim_end_matches('/'));
    let resp = client
        .get(&url)
        .bearer_auth(stripe_ro_key)
        .send()
        .await
        .map_err(|e| format!("stripe_http_err: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("stripe_status_{}", resp.status()));
    }
    let body: serde_json::Value = resp.json().await.map_err(|e| format!("stripe_json_err: {e}"))?;
    let Some(arr) = body.get("data").and_then(|d| d.as_array()) else {
        return Ok(0);
    };

    let now_sec = unix_now_ms() / 1000;
    // Aggregate `(total_net_settled_cents, earliest_charge_unix_sec)` per customer / metadata.user_id
    let mut agg: HashMap<String, (u64, u64)> = HashMap::new();

    for ch in arr {
        let paid = ch.get("paid").and_then(|v| v.as_bool()).unwrap_or(false);
        let disputed = ch.get("disputed").and_then(|v| v.as_bool()).unwrap_or(false);
        if !paid || disputed {
            continue;
        }
        let captured = ch
            .get("amount_captured")
            .or_else(|| ch.get("amount"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let refunded = ch.get("amount_refunded").and_then(|v| v.as_u64()).unwrap_or(0);
        let net = captured.saturating_sub(refunded);
        let created = ch.get("created").and_then(|v| v.as_u64()).unwrap_or(now_sec);

        for id_opt in [
            ch.get("customer").and_then(|v| v.as_str()),
            ch.pointer("/metadata/user_id").and_then(|v| v.as_str()),
        ] {
            if let Some(id) = id_opt {
                if !id.is_empty() {
                    let entry = agg.entry(id.to_owned()).or_insert((0, created));
                    entry.0 = entry.0.saturating_add(net);
                    entry.1 = entry.1.min(created);
                }
            }
        }
    }

    let records: Vec<(String, u64, u16)> = agg
        .into_iter()
        .map(|(actor, (settled, earliest))| {
            let age_days = ((now_sec.saturating_sub(earliest)) / 86_400).min(u16::MAX as u64) as u16;
            (actor, settled, age_days)
        })
        .collect();

    let count = records.len();
    paid_store.upsert_batch(tenant_id, &records);
    Ok(count)
}

async fn handle_healthz(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    Json(serde_json::json!({
        "ok": true,
        "region": state.current_region,
        "engine": "aegis-l7-v0.1"
    }))
}

pub fn build_app_state(
    current_region: String,
    db_path: &str,
    secret: [u8; 32],
    seeds: &[TenantSeedConfig],
) -> Result<Arc<AppState>, rusqlite::Error> {
    let conn = Arc::new(Mutex::new(init_sqlite_wal(db_path)?));
    let (tx, rx) = mpsc::channel(16_384);
    spawn_wal_writer(Arc::clone(&conn), rx);

    let mut map = AHashMap::with_capacity(seeds.len());
    for seed in seeds {
        map.insert(seed.api_key.clone(), Arc::new(TenantRuntime::from_seed(seed)));
    }

    Ok(Arc::new(AppState {
        current_region,
        tenants_by_key: ArcSwap::from_pointee(map),
        paid_store: Arc::new(ConcurrentVerifiedPaidStore::new(14, secret)),
        leases: Arc::new(ShardedLedgerLeaseTable::new(10, secret)),
        budgets: Arc::new(ShardedTokenBudgetGuard::new(secret)),
        audit_tx: tx,
        sqlite_conn: conn,
    }))
}

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/healthz", get(handle_healthz))
        .route("/v1/decide", post(handle_decide))
        .route("/v1/settle", post(handle_settle))
        .route("/v1/stats", get(handle_stats))
        .route("/v1/mode", post(handle_set_mode))
        .route("/v1/webhooks/stripe", post(handle_stripe_webhook))
        .with_state(state)
}
