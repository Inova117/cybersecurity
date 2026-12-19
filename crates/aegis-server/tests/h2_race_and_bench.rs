#![forbid(unsafe_code)]
use aegis_core::{AccountTier, RequestDomain};
use aegis_server::{
    build_app_state, build_router, sync_stripe_readonly_charges, DecideRequest, DecideResponse,
    DefenseMode, SetModeRequest, SettleRequest, TenantSeedConfig, TenantStatsResponse,
};
use axum::{routing::get, Json, Router};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use http_body_util::{BodyExt, Full};
use hyper::{body::Bytes, Request, StatusCode};
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder as AutoServerBuilder,
    service::TowerToHyperService,
};
use std::{
    net::SocketAddr,
    sync::{
        atomic::{AtomicI64, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::Barrier,
};

async fn spawn_aegis_h2_server(
    region: &str,
    seeds: Vec<TenantSeedConfig>,
) -> (SocketAddr, Arc<aegis_server::AppState>, String) {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let db_path = format!("/tmp/aegis_test_wal_{ts}.db");
    let state = build_app_state(region.to_string(), &db_path, [0x33; 32], &seeds).unwrap();
    let app = build_router(state.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let _ = stream.set_nodelay(true);
            let io = TokioIo::new(stream);
            let svc = TowerToHyperService::new(app.clone());
            tokio::spawn(async move {
                let builder = AutoServerBuilder::new(TokioExecutor::new());
                let _ = builder.serve_connection(io, svc).await;
            });
        }
    });

    (addr, state, db_path)
}

async fn open_h2_sender(
    addr: SocketAddr,
) -> hyper::client::conn::http2::SendRequest<Full<Bytes>> {
    let stream = TcpStream::connect(addr).await.unwrap();
    stream.set_nodelay(true).unwrap();
    let io = TokioIo::new(stream);
    let (sender, conn) = hyper::client::conn::http2::handshake(TokioExecutor::new(), io)
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    sender
}

async fn h2_post_json<TReq: serde::Serialize>(
    sender: &mut hyper::client::conn::http2::SendRequest<Full<Bytes>>,
    path: &str,
    api_key: &str,
    payload: &TReq,
) -> (StatusCode, hyper::HeaderMap, Bytes) {
    sender.ready().await.unwrap();
    let body_bytes = Bytes::from(serde_json::to_vec(payload).unwrap());
    let req = Request::builder()
        .method("POST")
        .uri(format!("http://localhost{path}"))
        .header("authorization", format!("Bearer {api_key}"))
        .header("content-type", "application/json")
        .body(Full::new(body_bytes))
        .unwrap();

    let resp = sender.send_request(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let collected = resp.into_body().collect().await.unwrap().to_bytes();
    (status, headers, collected)
}

async fn h2_get(
    sender: &mut hyper::client::conn::http2::SendRequest<Full<Bytes>>,
    path: &str,
    api_key: &str,
) -> (StatusCode, hyper::HeaderMap, Bytes) {
    sender.ready().await.unwrap();
    let req = Request::builder()
        .method("GET")
        .uri(format!("http://localhost{path}"))
        .header("authorization", format!("Bearer {api_key}"))
        .body(Full::new(Bytes::new()))
        .unwrap();

    let resp = sender.send_request(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let collected = resp.into_body().collect().await.unwrap().to_bytes();
    (status, headers, collected)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_e2e_8_http2_streams_single_packet_race_observe_vs_enforce() {
    let api_key = "aegis_live_kling_wrapper_01";
    let seeds = vec![TenantSeedConfig {
        tenant_id: "kling_wrapper_inc".to_string(),
        api_key: api_key.to_string(),
        home_region: "iad".to_string(),
        mode: DefenseMode::Observe, // Start in OBSERVE to prove 24h ROI counter!
        stripe_readonly_key: None,
        stripe_webhook_secret: None,
    }];
    let (addr, state, db_path) = spawn_aegis_h2_server("iad", seeds).await;

    // Seed both test attackers as $1.00 Dollar-Sybils (`settled_cents = 100`, `age_days = 0` -> `MICRO_PAID`):
    // Each legitimately paid $1.00 (entitled to 1 x $1.00 Kling render), then fires 8 H2 frames in 1 packet!
    state
        .paid_store
        .upsert_single("kling_wrapper_inc", "user_attacker_sybil", 100, 0);
    state
        .paid_store
        .upsert_single("kling_wrapper_inc", "user_attacker_sybil_2", 100, 0);

    // Shared HTTP/2 multiplexed connection (single TCP socket, just like `withAegisGuard` -> Fly.io!)
    let h2_client = open_h2_sender(addr).await;

    // Simulated Postgres `READ COMMITTED` credits column: user starts with 100 credits ($1.00)
    // Each video render costs 100 credits ($1.00 = 1_000_000 micros_usd).
    let pg_credits = Arc::new(AtomicI64::new(100));

    // =========================================================================
    // PHASE A: `OBSERVE` MODE — 8 concurrent H2 streams hit 25ms `READ COMMITTED` window
    // =========================================================================
    let barrier_obs = Arc::new(Barrier::new(8));
    let ok_obs = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::new();

    for stream_idx in 0..8 {
        let mut sender = h2_client.clone();
        let bar = barrier_obs.clone();
        let db = pg_credits.clone();
        let ok_cnt = ok_obs.clone();

        handles.push(tokio::spawn(async move {
            let raw_json = format!(r#"{{"model":"kling-v1.6","credits":100,"seed":{stream_idx}}}"#);
            let decide_req = DecideRequest {
                route_id: "/api/generate/video".to_string(),
                actor_id: "user_attacker_sybil".to_string(),
                stripe_customer_id: None,
                idempotency_key: None,
                promo_code: None,
                domain: RequestDomain::Ledger,
                estimated_micros_usd: 1_000_000, // $1.00 Fal/Kling GPU cost
                lease_ttl_ms: Some(3_000),
                raw_body_b64: Some(B64.encode(raw_json.as_bytes())),
            };

            // Synchronize all 8 HTTP/2 frames to fire simultaneously
            bar.wait().await;

            let (status, _, bytes) = h2_post_json(&mut sender, "/v1/decide", api_key, &decide_req).await;
            let verdict: DecideResponse = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(status, StatusCode::OK);
            assert!(verdict.allow, "OBSERVE mode must never block");

            // Mock `READ COMMITTED` SQL check -> 25ms async work -> UPDATE deduct
            let balance_seen = db.load(Ordering::SeqCst);
            if balance_seen >= 100 {
                tokio::time::sleep(Duration::from_millis(25)).await;
                db.fetch_sub(100, Ordering::SeqCst);
                ok_cnt.fetch_add(1, Ordering::SeqCst);
            }

            if verdict.lease_token != 0 {
                let settle = SettleRequest {
                    actor_id: "user_attacker_sybil".to_string(),
                    promo_code: None,
                    domain: RequestDomain::Ledger,
                    lease_token: verdict.lease_token,
                    actual_micros_usd: 1_000_000,
                    upstream_status: 200,
                };
                let _ = h2_post_json(&mut sender, "/v1/settle", api_key, &settle).await;
            }
        }));
    }
    for h in handles {
        h.await.unwrap();
    }

    // Without ENFORCE: all 8/8 streams drained 800 credits ($8.00) from a 100-credit ($1.00) balance!
    assert_eq!(ok_obs.load(Ordering::SeqCst), 8);
    assert_eq!(pg_credits.load(Ordering::SeqCst), -700);

    // Wait briefly for out-of-band SQLite WAL batch commit
    tokio::time::sleep(Duration::from_millis(45)).await;
    let mut stats_client = h2_client.clone();
    let (_, _, stats_bytes) = h2_get(&mut stats_client, "/v1/stats", api_key).await;
    let stats_obs: TenantStatsResponse = serde_json::from_slice(&stats_bytes).unwrap();
    assert_eq!(stats_obs.observe_would_blocks, 7);
    assert_eq!(stats_obs.observe_would_have_lost_micros_usd, 7_000_000); // $7.00 documented leak!
    assert_eq!(stats_obs.wal_persisted_events, 7);

    // =========================================================================
    // PHASE B: 1-CLICK SWITCH TO `ENFORCE` — Exact same 8-stream H2 race!
    // =========================================================================
    let _ = h2_post_json(
        &mut stats_client,
        "/v1/mode",
        api_key,
        &SetModeRequest {
            mode: DefenseMode::Enforce,
        },
    )
    .await;

    // Reset simulated Postgres balance to 100 credits ($1.00) for a fresh attacker account
    pg_credits.store(100, Ordering::SeqCst);
    let barrier_enf = Arc::new(Barrier::new(8));
    let ok_enf = Arc::new(AtomicUsize::new(0));
    let blocked_429_enf = Arc::new(AtomicUsize::new(0));
    let mut handles_enf = Vec::new();

    for stream_idx in 0..8 {
        let mut sender = h2_client.clone();
        let bar = barrier_enf.clone();
        let db = pg_credits.clone();
        let ok_cnt = ok_enf.clone();
        let blk_cnt = blocked_429_enf.clone();

        handles_enf.push(tokio::spawn(async move {
            let raw_json = format!(r#"{{"model":"kling-v1.6","credits":100,"seed":{stream_idx}}}"#);
            let decide_req = DecideRequest {
                route_id: "/api/generate/video".to_string(),
                actor_id: "user_attacker_sybil_2".to_string(),
                stripe_customer_id: None,
                idempotency_key: None,
                promo_code: None,
                domain: RequestDomain::Ledger,
                estimated_micros_usd: 1_000_000,
                lease_ttl_ms: Some(3_000),
                raw_body_b64: Some(B64.encode(raw_json.as_bytes())),
            };

            bar.wait().await;

            let (status, _, bytes) = h2_post_json(&mut sender, "/v1/decide", api_key, &decide_req).await;
            let verdict: DecideResponse = serde_json::from_slice(&bytes).unwrap();

            if !verdict.allow {
                assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
                blk_cnt.fetch_add(1, Ordering::SeqCst);
                return;
            }

            let balance_seen = db.load(Ordering::SeqCst);
            if balance_seen >= 100 {
                tokio::time::sleep(Duration::from_millis(25)).await;
                db.fetch_sub(100, Ordering::SeqCst);
                ok_cnt.fetch_add(1, Ordering::SeqCst);
            }

            let settle = SettleRequest {
                actor_id: "user_attacker_sybil_2".to_string(),
                promo_code: None,
                domain: RequestDomain::Ledger,
                lease_token: verdict.lease_token,
                actual_micros_usd: 1_000_000,
                upstream_status: 200,
            };
            let _ = h2_post_json(&mut sender, "/v1/settle", api_key, &settle).await;
        }));
    }
    for h in handles_enf {
        h.await.unwrap();
    }

    // EXACTLY 1 stream succeeded, 7 streams got 429 in microseconds, 0 credits overdrawn!
    assert_eq!(ok_enf.load(Ordering::SeqCst), 1);
    assert_eq!(blocked_429_enf.load(Ordering::SeqCst), 7);
    assert_eq!(pg_credits.load(Ordering::SeqCst), 0);

    let (_, _, stats_bytes_2) = h2_get(&mut stats_client, "/v1/stats", api_key).await;
    let stats_enf: TenantStatsResponse = serde_json::from_slice(&stats_bytes_2).unwrap();
    assert_eq!(stats_enf.enforced_blocks, 7);
    assert_eq!(stats_enf.enforced_saved_micros_usd, 7_000_000); // $7.00 saved!

    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(format!("{db_path}-wal"));
    let _ = std::fs::remove_file(format!("{db_path}-shm"));
}

#[tokio::test]
async fn test_blindaje_1_fly_replay_region_affinity_and_stripe_readonly_sync() {
    // Server boots in `fra` (Frankfurt), but tenant's backend & DB live in `iad` (Virginia)
    let api_key = "aegis_live_us_tenant_key";
    let seeds = vec![TenantSeedConfig {
        tenant_id: "us_video_saas".to_string(),
        api_key: api_key.to_string(),
        home_region: "iad".to_string(),
        mode: DefenseMode::Enforce,
        stripe_readonly_key: None,
        stripe_webhook_secret: None,
    }];
    let (fra_addr, _, fra_db) = spawn_aegis_h2_server("fra", seeds.clone()).await;
    let mut fra_client = open_h2_sender(fra_addr).await;

    let req = DecideRequest {
        route_id: "/api/generate".to_string(),
        actor_id: "u1".to_string(),
        stripe_customer_id: None,
        idempotency_key: None,
        promo_code: None,
        domain: RequestDomain::AiGen,
        estimated_micros_usd: 50_000,
        lease_ttl_ms: Some(90_000),
        raw_body_b64: None,
    };

    let (status, headers, _) = h2_post_json(&mut fra_client, "/v1/decide", api_key, &req).await;
    assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        headers.get("fly-replay").unwrap().to_str().unwrap(),
        "region=iad"
    );
    let _ = std::fs::remove_file(&fra_db);
    let _ = std::fs::remove_file(format!("{fra_db}-wal"));
    let _ = std::fs::remove_file(format!("{fra_db}-shm"));

    // Now boot home region `iad` and test mock Stripe Read-Only `/v1/charges` sync!
    let (iad_addr, iad_state, iad_db) = spawn_aegis_h2_server("iad", seeds).await;

    let now_sec = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mock_stripe = Router::new().route(
        "/v1/charges",
        get(move || async move {
            Json(serde_json::json!({
                "data": [
                    {
                        "paid": true,
                        "disputed": false,
                        "amount_captured": 45000, // $450.00 >= $250
                        "amount_refunded": 0,
                        "created": now_sec - (60 * 86_400), // 60 days old >= 30d -> VIP!
                        "customer": "cus_real_whale",
                        "metadata": { "user_id": "user_vip_99" }
                    },
                    {
                        "paid": true,
                        "disputed": false,
                        "amount_captured": 100, // $1.00 Dollar-Sybil!
                        "amount_refunded": 0,
                        "created": now_sec - 600,
                        "customer": "cus_sybil_1",
                        "metadata": { "user_id": "user_sybil_1" }
                    }
                ]
            }))
        }),
    );
    let stripe_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stripe_addr = stripe_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(stripe_listener, mock_stripe).await.unwrap();
    });

    let imported = sync_stripe_readonly_charges(
        "rk_live_mock",
        &format!("http://{stripe_addr}"),
        "us_video_saas",
        &iad_state.paid_store,
    )
    .await
    .unwrap();
    assert_eq!(imported, 4); // 2 customers + 2 user_ids indexed

    let mut iad_client = open_h2_sender(iad_addr).await;
    let vip_req = DecideRequest {
        route_id: "/api/generate".to_string(),
        actor_id: "user_vip_99".to_string(),
        stripe_customer_id: None,
        idempotency_key: None,
        promo_code: None,
        domain: RequestDomain::AiGen,
        estimated_micros_usd: 2_000_000, // $2.00 video job (allowed for VIP, blocked for ANON/Sybil 1m>$1!)
        lease_ttl_ms: Some(90_000),
        raw_body_b64: Some(B64.encode(br#"{"model":"flux-pro","credits":200}"#)),
    };
    let (st_vip, _, b_vip) = h2_post_json(&mut iad_client, "/v1/decide", api_key, &vip_req).await;
    let v_vip: DecideResponse = serde_json::from_slice(&b_vip).unwrap();
    assert_eq!(st_vip, StatusCode::OK);
    assert_eq!(v_vip.tier, AccountTier::VipEstablished);
    assert!(v_vip.allow);

    // Dollar-Sybil ($1) trying to spend $2.00 in 1 minute -> 429 BUDGET_WINDOW_1M_EXCEEDED_429!
    let sybil_req = DecideRequest {
        actor_id: "user_sybil_1".to_string(),
        ..vip_req
    };
    let (st_syb, _, b_syb) = h2_post_json(&mut iad_client, "/v1/decide", api_key, &sybil_req).await;
    let v_syb: DecideResponse = serde_json::from_slice(&b_syb).unwrap();
    assert_eq!(st_syb, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(v_syb.tier, AccountTier::MicroPaid);
    assert_eq!(v_syb.verdict_code, "BUDGET_WINDOW_1M_EXCEEDED_429");

    let _ = std::fs::remove_file(&iad_db);
    let _ = std::fs::remove_file(format!("{iad_db}-wal"));
    let _ = std::fs::remove_file(format!("{iad_db}-shm"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_release_latency_benchmark_p50_p99_http2_decide_settle() {
    let api_key = "aegis_live_bench_key";
    let seeds = vec![TenantSeedConfig {
        tenant_id: "bench_tenant".to_string(),
        api_key: api_key.to_string(),
        home_region: "iad".to_string(),
        mode: DefenseMode::Enforce,
        stripe_readonly_key: None,
        stripe_webhook_secret: None,
    }];
    let (addr, state, db_path) = spawn_aegis_h2_server("iad", seeds).await;
    state
        .paid_store
        .upsert_single("bench_tenant", "vip_bench_actor", 100_000, 90);

    let mut sender = open_h2_sender(addr).await;
    let payload_b64 = B64.encode(br#"{"model":"flux-pro-1.1","prompt":"astronaut riding a horse","credits":25,"amount":250}"#);

    // Warmup 300 iterations
    for i in 0..300 {
        let req = DecideRequest {
            route_id: "/api/generate".to_string(),
            actor_id: format!("actor_{}", i % 32),
            stripe_customer_id: Some("vip_bench_actor".to_string()),
            idempotency_key: None,
            promo_code: None,
            domain: RequestDomain::Ledger,
            estimated_micros_usd: 25_000,
            lease_ttl_ms: Some(3_000),
            raw_body_b64: Some(payload_b64.clone()),
        };
        let (_, _, bytes) = h2_post_json(&mut sender, "/v1/decide", api_key, &req).await;
        let dec: DecideResponse = serde_json::from_slice(&bytes).unwrap();
        let settle = SettleRequest {
            actor_id: format!("actor_{}", i % 32),
            promo_code: None,
            domain: RequestDomain::Ledger,
            lease_token: dec.lease_token,
            actual_micros_usd: 25_000,
            upstream_status: 200,
        };
        let _ = h2_post_json(&mut sender, "/v1/settle", api_key, &settle).await;
    }

    let n = 5_000usize;
    let mut engine_us = Vec::with_capacity(n);
    let mut wire_rtt_us = Vec::with_capacity(n);

    for i in 0..n {
        let actor = format!("bench_user_{}", i % 64);
        let req = DecideRequest {
            route_id: "/api/generate".to_string(),
            actor_id: actor.clone(),
            stripe_customer_id: Some("vip_bench_actor".to_string()),
            idempotency_key: None,
            promo_code: None,
            domain: RequestDomain::Ledger,
            estimated_micros_usd: 25_000,
            lease_ttl_ms: Some(3_000),
            raw_body_b64: Some(payload_b64.clone()),
        };

        let t0 = Instant::now();
        let (st, _, bytes) = h2_post_json(&mut sender, "/v1/decide", api_key, &req).await;
        let rtt = t0.elapsed().as_micros() as u64;
        assert_eq!(st, StatusCode::OK);
        let dec: DecideResponse = serde_json::from_slice(&bytes).unwrap();

        engine_us.push(dec.latency_us as u64);
        wire_rtt_us.push(rtt);

        let settle = SettleRequest {
            actor_id: actor,
            promo_code: None,
            domain: RequestDomain::Ledger,
            lease_token: dec.lease_token,
            actual_micros_usd: 25_000,
            upstream_status: 200,
        };
        let _ = h2_post_json(&mut sender, "/v1/settle", api_key, &settle).await;
    }

    engine_us.sort_unstable();
    wire_rtt_us.sort_unstable();

    let pct = |v: &[u64], p: f64| -> u64 {
        let idx = ((v.len() as f64 * p) as usize).min(v.len() - 1);
        v[idx]
    };

    println!(
        "\n=== AEGIS-L7 RELEASE BENCHMARK ({n} HTTP/2 `/v1/decide` EVALUATIONS) ===\n\
         [Fast-Path Core 4-Shield Engine] p50 = {} µs | p95 = {} µs | p99 = {} µs | p99.9 = {} µs\n\
         [Full H2 TCP Socket Round-Trip ] p50 = {} µs ({:.2} ms) | p95 = {} µs ({:.2} ms) | p99 = {} µs ({:.2} ms) | p99.9 = {} µs ({:.2} ms)\n",
        pct(&engine_us, 0.50),
        pct(&engine_us, 0.95),
        pct(&engine_us, 0.99),
        pct(&engine_us, 0.999),
        pct(&wire_rtt_us, 0.50),
        pct(&wire_rtt_us, 0.50) as f64 / 1000.0,
        pct(&wire_rtt_us, 0.95),
        pct(&wire_rtt_us, 0.95) as f64 / 1000.0,
        pct(&wire_rtt_us, 0.99),
        pct(&wire_rtt_us, 0.99) as f64 / 1000.0,
        pct(&wire_rtt_us, 0.999),
        pct(&wire_rtt_us, 0.999) as f64 / 1000.0,
    );

    // Guarantee sub-1.5ms p99 full HTTP/2 wire round-trip
    assert!(
        pct(&wire_rtt_us, 0.99) < 1_500,
        "Expected full H2 TCP p99 < 1,500 µs, got {} µs",
        pct(&wire_rtt_us, 0.99)
    );

    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(format!("{db_path}-wal"));
    let _ = std::fs::remove_file(format!("{db_path}-shm"));
}
