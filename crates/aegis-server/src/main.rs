#![forbid(unsafe_code)]
use aegis_server::{
    build_app_state, build_router, sync_stripe_readonly_charges, DefenseMode, TenantSeedConfig,
};
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder as AutoServerBuilder,
    service::TowerToHyperService,
};
use std::{env, net::SocketAddr};
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let region = env::var("FLY_REGION")
        .or_else(|_| env::var("AEGIS_REGION"))
        .unwrap_or_else(|_| "iad".to_string());
    let bind_addr: SocketAddr = env::var("AEGIS_BIND")
        .unwrap_or_else(|_| "[::]:8080".to_string())
        .parse()?;
    let db_path = env::var("AEGIS_SQLITE_PATH").unwrap_or_else(|_| "./aegis_wal.db".to_string());

    let default_key = env::var("AEGIS_DEFAULT_API_KEY")
        .unwrap_or_else(|_| "aegis_live_client0_default_key".to_string());
    let default_mode = match env::var("AEGIS_DEFAULT_MODE").as_deref() {
        Ok("OBSERVE") => DefenseMode::Observe,
        _ => DefenseMode::Enforce,
    };
    let stripe_ro = env::var("STRIPE_READONLY_KEY").ok();
    let stripe_wh = env::var("STRIPE_WEBHOOK_SECRET").ok();

    let mut seeds = vec![TenantSeedConfig {
        tenant_id: env::var("AEGIS_DEFAULT_TENANT").unwrap_or_else(|_| "client_zero".to_string()),
        api_key: default_key,
        home_region: env::var("AEGIS_HOME_REGION").unwrap_or_else(|_| region.clone()),
        mode: default_mode,
        stripe_readonly_key: stripe_ro.clone(),
        stripe_webhook_secret: stripe_wh,
    }];

    // Multi-tenant onboarding support via `AEGIS_TENANTS_JSON` (`fly secrets set AEGIS_TENANTS_JSON='[...]'`)
    if let Ok(extra_json) = env::var("AEGIS_TENANTS_JSON") {
        let extra: Vec<TenantSeedConfig> = serde_json::from_str(&extra_json)?;
        seeds.extend(extra);
    }

    let mut secret = [0xA7u8; 32];
    if let Ok(hex_sec) = env::var("AEGIS_MASTER_SECRET") {
        for (i, b) in hex_sec.as_bytes().iter().take(32).enumerate() {
            secret[i] = *b;
        }
    }

    let state = build_app_state(region.clone(), &db_path, secret, &seeds)?;

    // Optional pre-seeded Stripe customer tiers (`tenant_id:cus_id:settled_cents:age_days,...`)
    if let Ok(preseed_tiers) = env::var("AEGIS_PRESEED_TIERS") {
        for item in preseed_tiers.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let parts: Vec<&str> = item.split(':').collect();
            if parts.len() == 4 {
                if let (Ok(cents), Ok(days)) = (parts[2].parse::<u64>(), parts[3].parse::<u16>()) {
                    state.paid_store.upsert_single(parts[0], parts[1], cents, days);
                }
            }
        }
    }

    for seed in &seeds {
        if let Some(rk) = seed.stripe_readonly_key.clone() {
            let store = state.paid_store.clone();
            let tid = seed.tenant_id.clone();
            tokio::spawn(async move {
                let _ = sync_stripe_readonly_charges(&rk, "https://api.stripe.com", &tid, &store).await;
            });
        }
    }

    let app = build_router(state);
    let listener = TcpListener::bind(bind_addr).await?;
    println!(
        "aegis-server listening on {bind_addr} (HTTP/1.1 + HTTP/2 h2c, region={region}, tenants={})",
        seeds.len()
    );

    loop {
        let (stream, _) = listener.accept().await?;
        let _ = stream.set_nodelay(true);
        let io = TokioIo::new(stream);
        let svc = TowerToHyperService::new(app.clone());

        tokio::spawn(async move {
            let builder = AutoServerBuilder::new(TokioExecutor::new());
            let _ = builder.serve_connection(io, svc).await;
        });
    }
}
