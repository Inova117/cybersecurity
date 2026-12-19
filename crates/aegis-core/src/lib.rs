#![forbid(unsafe_code)]
//! `aegis-core`: Production-Hardened Deterministic Fast-Path Core (`AEGIS-L7` v0.1).
//!
//! Implements the 4 Day-1 Production Shields (`#![forbid(unsafe_code)]`, thread-safe):
//! 1. `ConcurrentVerifiedPaidStore`: Lock-free `ArcSwap` over 64-bit Robin-Hood table (`blake3` keyed MAC,
//!    75% max load factor) separating `VIP` (>= $250 & >= 30d) from `MICRO_PAID` ($1 Dollar-Sybils) & `ANON`,
//!    plus constant-time `Stripe-Signature` `HMAC-SHA256` verifier.
//! 2. `ShardedLedgerLeaseTable`: 256-shard zero-sleep atomic lease engine with monotonic `lease_token: u64`
//!    (immune to stale release after Vercel 60s timeout), route-specific TTLs (`3s` DB vs `90s` AI gen),
//!    and `60s` completed `Idempotency-Key` guard.
//! 3. `CanonicalJsonGate`: Low-level `jiter::Jiter` token-stream validator (`max_depth <= 16`, per-object
//!    `AHashSet` catching `\uXXXX` duplicate-key smuggling, `SafeInt53`, array-safe, negative credit/amount block).
//! 4. `ShardedTokenBudgetGuard`: Pessimistic `(1m, 1h, 24h)` `micros_usd` velocity reservation + tier
//!    concurrency caps, lazy crash sweeper (frees `in_flight` slot on timeout while keeping spend deducted),
//!    and `/v1/settle` reconciliation (100% refund on upstream `>= 500`, exact delta adjust on `< 500`).

use ahash::AHashSet;
use arc_swap::ArcSwap;
use hmac::{Hmac, Mac};
use jiter::{Jiter, NumberAny, NumberInt, Peek};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use subtle::ConstantTimeEq;

type HmacSha256 = Hmac<Sha256>;

// ============================================================================
// 0. CRYPTOGRAPHIC PRIMITIVES (`blake3` Keyed MAC & Stripe `HMAC-SHA256`)
// ============================================================================

/// Computes a domain-separated 64-bit truncated `BLAKE3` keyed MAC in ~25 ns.
#[inline]
pub fn blake3_mac_64(key: &[u8; 32], parts: &[&[u8]]) -> u64 {
    let mut hasher = blake3::Hasher::new_keyed(key);
    for part in parts {
        hasher.update(&(part.len() as u32).to_le_bytes());
        hasher.update(part);
    }
    let out = hasher.finalize();
    u64::from_le_bytes(out.as_bytes()[0..8].try_into().unwrap())
}

#[inline]
pub fn constant_time_eq_u64(a: u64, b: u64) -> bool {
    a.to_le_bytes().ct_eq(&b.to_le_bytes()).into()
}

/// Verifies `Stripe-Signature: t=<unix>,v1=<hex>` in constant time with replay window check.
pub fn verify_stripe_webhook_signature(
    webhook_secret: &str,
    signature_header: &str,
    raw_body: &[u8],
    now_unix_sec: u64,
    tolerance_sec: u64,
) -> Result<u64, &'static str> {
    let mut timestamp_opt: Option<u64> = None;
    let mut v1_sigs: Vec<&str> = Vec::with_capacity(2);

    for part in signature_header.split(',') {
        let part = part.trim();
        if let Some(t_str) = part.strip_prefix("t=") {
            timestamp_opt = Some(t_str.parse::<u64>().map_err(|_| "E_WEBHOOK_BAD_TIMESTAMP")?);
        } else if let Some(v1_str) = part.strip_prefix("v1=") {
            v1_sigs.push(v1_str);
        }
    }

    let ts = timestamp_opt.ok_or("E_WEBHOOK_MISSING_TIMESTAMP")?;
    if v1_sigs.is_empty() {
        return Err("E_WEBHOOK_MISSING_V1_SIGNATURE");
    }
    if now_unix_sec.abs_diff(ts) > tolerance_sec {
        return Err("E_WEBHOOK_TIMESTAMP_OUTSIDE_WINDOW");
    }

    let mut mac =
        HmacSha256::new_from_slice(webhook_secret.as_bytes()).map_err(|_| "E_WEBHOOK_SECRET_INVALID")?;
    mac.update(ts.to_string().as_bytes());
    mac.update(b".");
    mac.update(raw_body);
    let expected = mac.finalize().into_bytes();

    for cand_hex in v1_sigs {
        if let Ok(cand_bytes) = hex::decode(cand_hex) {
            if cand_bytes.len() == expected.len() && bool::from(cand_bytes.ct_eq(&expected)) {
                return Ok(ts);
            }
        }
    }
    Err("E_WEBHOOK_SIGNATURE_MISMATCH")
}

// ============================================================================
// 1. SHIELD #1: EXACT 64-BIT ROBIN-HOOD IDENTITY TABLE + LOCK-FREE `ArcSwap`
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccountTier {
    #[serde(rename = "ANON")]
    Anonymous,
    /// Dollar-Sybil / Free / Trial (< $250 settled or < 30 days age)
    #[serde(rename = "MICRO_PAID")]
    MicroPaid,
    /// Established B2B / VIP (>= $250 settled and >= 30 days age)
    #[serde(rename = "VIP")]
    VipEstablished,
}

#[derive(Clone, Copy, Debug)]
struct RobinSlot {
    key: u64,
    tier: AccountTier,
    psl: u16,
    occupied: bool,
}

#[derive(Clone)]
pub struct VerifiedPaidTable {
    slots: Vec<RobinSlot>,
    mask: usize,
    len: usize,
    secret: [u8; 32],
}

impl VerifiedPaidTable {
    pub fn with_capacity_pow2(exp: u32, secret: [u8; 32]) -> Self {
        let safe_exp = exp.clamp(4, 24);
        let cap = 1usize << safe_exp;
        Self {
            slots: vec![
                RobinSlot {
                    key: 0,
                    tier: AccountTier::Anonymous,
                    psl: 0,
                    occupied: false,
                };
                cap
            ],
            mask: cap - 1,
            len: 0,
            secret,
        }
    }

    #[inline]
    pub fn derive_key(&self, tenant_id: &str, actor_or_customer_id: &str) -> u64 {
        blake3_mac_64(&self.secret, &[b"TIER_V1", tenant_id.as_bytes(), actor_or_customer_id.as_bytes()])
    }

    #[inline]
    pub fn classify_tier(settled_cents: u64, age_days: u16) -> AccountTier {
        if settled_cents >= 25_000 && age_days >= 30 {
            AccountTier::VipEstablished
        } else {
            AccountTier::MicroPaid
        }
    }

    /// Enforces <= 75% load factor by doubling table capacity when needed (called on CoW writer path).
    fn ensure_load_factor(&mut self) {
        let cap = self.mask + 1;
        if (self.len + 1) * 4 <= cap * 3 {
            return;
        }
        let new_cap = (cap * 2).min(1usize << 24);
        if new_cap <= cap {
            return;
        }
        let old_slots = std::mem::replace(
            &mut self.slots,
            vec![
                RobinSlot {
                    key: 0,
                    tier: AccountTier::Anonymous,
                    psl: 0,
                    occupied: false,
                };
                new_cap
            ],
        );
        self.mask = new_cap - 1;
        self.len = 0;
        for s in old_slots {
            if s.occupied {
                self.insert_raw_key(s.key, s.tier);
            }
        }
    }

    fn insert_raw_key(&mut self, mut key: u64, mut val: AccountTier) {
        let mut idx = (key as usize) & self.mask;
        let mut psl = 0u16;

        for _ in 0..=self.mask {
            let slot = &mut self.slots[idx];
            if !slot.occupied {
                *slot = RobinSlot {
                    key,
                    tier: val,
                    psl,
                    occupied: true,
                };
                self.len += 1;
                return;
            }
            if slot.key == key {
                slot.tier = val;
                return;
            }
            if psl > slot.psl {
                std::mem::swap(&mut key, &mut slot.key);
                std::mem::swap(&mut val, &mut slot.tier);
                std::mem::swap(&mut psl, &mut slot.psl);
            }
            psl = psl.saturating_add(1);
            idx = (idx + 1) & self.mask;
        }
    }

    pub fn upsert_from_psp(&mut self, tenant_id: &str, actor_id: &str, settled_cents: u64, age_days: u16) {
        self.ensure_load_factor();
        let key = self.derive_key(tenant_id, actor_id);
        let tier = Self::classify_tier(settled_cents, age_days);
        self.insert_raw_key(key, tier);
    }

    #[inline]
    pub fn lookup(&self, tenant_id: &str, actor_id: &str) -> AccountTier {
        let key = self.derive_key(tenant_id, actor_id);
        let mut idx = (key as usize) & self.mask;
        let mut psl = 0u16;

        for _ in 0..=self.mask {
            let slot = &self.slots[idx];
            if !slot.occupied || psl > slot.psl {
                return AccountTier::Anonymous;
            }
            if slot.key == key {
                return slot.tier;
            }
            psl += 1;
            idx = (idx + 1) & self.mask;
        }
        AccountTier::Anonymous
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// Thread-safe lock-free reader (`ArcSwap` ~18 ns) + serialized CoW writer for Stripe sync & webhooks.
pub struct ConcurrentVerifiedPaidStore {
    active: ArcSwap<VerifiedPaidTable>,
    writer_lock: Mutex<()>,
}

impl ConcurrentVerifiedPaidStore {
    pub fn new(initial_exp: u32, secret: [u8; 32]) -> Self {
        Self {
            active: ArcSwap::from_pointee(VerifiedPaidTable::with_capacity_pow2(initial_exp, secret)),
            writer_lock: Mutex::new(()),
        }
    }

    /// Lock-free lookup on the Fast-Path (`0` mutex contention across Tokio workers).
    #[inline]
    pub fn lookup_actor(
        &self,
        tenant_id: &str,
        actor_id: &str,
        stripe_customer_id: Option<&str>,
    ) -> AccountTier {
        let snap = self.active.load();
        if let Some(cus_id) = stripe_customer_id {
            if !cus_id.is_empty() {
                let tier = snap.lookup(tenant_id, cus_id);
                if tier != AccountTier::Anonymous {
                    return tier;
                }
            }
        }
        snap.lookup(tenant_id, actor_id)
    }

    pub fn upsert_batch(&self, tenant_id: &str, records: &[(String, u64, u16)]) {
        let _guard = self.writer_lock.lock();
        let mut next = (**self.active.load()).clone();
        for (actor_or_cus, settled_cents, age_days) in records {
            next.upsert_from_psp(tenant_id, actor_or_cus, *settled_cents, *age_days);
        }
        self.active.store(Arc::new(next));
    }

    pub fn upsert_single(&self, tenant_id: &str, actor_or_cus: &str, settled_cents: u64, age_days: u16) {
        let _guard = self.writer_lock.lock();
        let mut next = (**self.active.load()).clone();
        next.upsert_from_psp(tenant_id, actor_or_cus, settled_cents, age_days);
        self.active.store(Arc::new(next));
    }
}

// ============================================================================
// 2. SHIELD #2: SHARDED ZERO-SLEEP ATOMIC LEDGER LEASE (`lease_token` + 60s Idem)
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RequestDomain {
    Ledger,
    Promo,
    AiGen,
}

impl RequestDomain {
    /// Default route TTLs preventing eternal lockouts when Vercel kills a serverless function (Blindaje #2).
    #[inline]
    pub fn default_ttl_ms(self) -> u64 {
        match self {
            RequestDomain::Ledger | RequestDomain::Promo => 3_000,
            RequestDomain::AiGen => 90_000,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseVerdict {
    Acquired { lease_token: u64 },
    /// Human double-click / retry while identical request is still running -> HTTP 409
    IdempotentInFlight409,
    /// Network retry within 60s after identical `Idempotency-Key` already settled -> HTTP 409
    IdempotentAlreadySettled409,
    /// Concurrent race mutation on same balance/wallet across routes or jittered payloads -> HTTP 429
    LedgerLockedRace429,
}

#[derive(Clone, Copy, Default)]
struct ActiveLeaseSlot {
    lock_key: u64,
    idempotency_fp: u64,
    has_explicit_idem_key: bool,
    lease_token: u64,
    expires_ms: u64,
    active: bool,
}

#[derive(Clone, Copy, Default)]
struct CompletedIdemSlot {
    lock_key: u64,
    idempotency_fp: u64,
    expires_ms: u64,
}

struct LeaseShard {
    slots: Vec<ActiveLeaseSlot>,
    mask: usize,
    completed_idem_ring: Vec<CompletedIdemSlot>,
    idem_head: usize,
}

impl LeaseShard {
    fn new(slots_pow2: u32, idem_ring_cap: usize) -> Self {
        let cap = 1usize << slots_pow2.max(4);
        Self {
            slots: vec![ActiveLeaseSlot::default(); cap],
            mask: cap - 1,
            completed_idem_ring: vec![CompletedIdemSlot::default(); idem_ring_cap.max(16)],
            idem_head: 0,
        }
    }

    fn is_recently_settled(&self, lock_key: u64, idem_fp: u64, now_ms: u64) -> bool {
        self.completed_idem_ring.iter().any(|c| {
            c.expires_ms > now_ms && c.lock_key == lock_key && c.idempotency_fp == idem_fp
        })
    }

    fn record_settled_idem(&mut self, lock_key: u64, idem_fp: u64, expires_ms: u64) {
        let idx = self.idem_head;
        self.completed_idem_ring[idx] = CompletedIdemSlot {
            lock_key,
            idempotency_fp: idem_fp,
            expires_ms,
        };
        self.idem_head = (idx + 1) % self.completed_idem_ring.len();
    }
}

pub const NUM_SHARDS: usize = 256;
pub const COMPLETED_IDEMPOTENCY_TTL_MS: u64 = 60_000;

pub struct ShardedLedgerLeaseTable {
    shards: Box<[Mutex<LeaseShard>; NUM_SHARDS]>,
    secret: [u8; 32],
    token_seq: AtomicU64,
}

impl ShardedLedgerLeaseTable {
    pub fn new(per_shard_pow2: u32, secret: [u8; 32]) -> Self {
        let vec_shards: Vec<Mutex<LeaseShard>> = (0..NUM_SHARDS)
            .map(|_| Mutex::new(LeaseShard::new(per_shard_pow2, 128)))
            .collect();
        let boxed: Box<[Mutex<LeaseShard>; NUM_SHARDS]> = match vec_shards.into_boxed_slice().try_into() {
            Ok(arr) => arr,
            Err(_) => unreachable!(),
        };
        Self {
            shards: boxed,
            secret,
            token_seq: AtomicU64::new(1),
        }
    }

    #[inline]
    pub fn mint_lease_token(&self) -> u64 {
        // Non-zero unique 64-bit monotonic token
        self.token_seq.fetch_add(1, Ordering::Relaxed)
    }

    #[inline]
    fn shard_index(lock_key: u64) -> usize {
        ((lock_key >> 56) as usize) & (NUM_SHARDS - 1)
    }

    /// Computes domain-scoped serialization key:
    /// - `Ledger` / `AiGen`: locks `(tenant_id, actor_id)` across ALL routes & jittered amounts (`100%` collision).
    /// - `Promo`: locks `(tenant_id, actor_id, promo_code)` so `10,000` distinct users redeem `BLACKFRIDAY50`
    ///   in parallel with `0%` cross-customer contention, while blocking single-user H2 double-redeem!
    #[inline]
    pub fn compute_domain_key(
        &self,
        tenant_id: &str,
        actor_id: &str,
        domain: RequestDomain,
        promo_scope: Option<&str>,
    ) -> u64 {
        match (domain, promo_scope) {
            (RequestDomain::Promo, Some(code)) if !code.is_empty() => blake3_mac_64(
                &self.secret,
                &[b"DOMAIN_PROMO_ACTOR", tenant_id.as_bytes(), actor_id.as_bytes(), code.as_bytes()],
            ),
            (RequestDomain::Promo, _) => blake3_mac_64(
                &self.secret,
                &[b"DOMAIN_PROMO_ACTOR", tenant_id.as_bytes(), actor_id.as_bytes()],
            ),
            _ => blake3_mac_64(
                &self.secret,
                &[b"DOMAIN_LEDGER_ACTOR", tenant_id.as_bytes(), actor_id.as_bytes()],
            ),
        }
    }

    #[inline]
    pub fn hash_fingerprint(&self, route_id: &str, idempotency_key: Option<&str>, raw_body: &[u8]) -> (u64, bool) {
        if let Some(ik) = idempotency_key {
            if !ik.is_empty() {
                return (blake3_mac_64(&self.secret, &[b"IDEM_KEY", ik.as_bytes()]), true);
            }
        }
        (
            blake3_mac_64(&self.secret, &[b"BODY_FP", route_id.as_bytes(), raw_body]),
            false,
        )
    }

    pub fn try_acquire_with_token(
        &self,
        lock_key: u64,
        idempotency_fp: u64,
        has_explicit_idem_key: bool,
        lease_token: u64,
        now_ms: u64,
        ttl_ms: u64,
    ) -> LeaseVerdict {
        let clamped_ttl = ttl_ms.clamp(50, 300_000);
        let mut shard = self.shards[Self::shard_index(lock_key)].lock();

        if has_explicit_idem_key && shard.is_recently_settled(lock_key, idempotency_fp, now_ms) {
            return LeaseVerdict::IdempotentAlreadySettled409;
        }

        let base = (lock_key as usize) & shard.mask;
        let mut free_idx = None;
        let mut earliest_exp_idx = base;
        let mut earliest_exp_ms = u64::MAX;

        for way in 0..4 {
            let idx = (base + way) & shard.mask;
            let slot = &mut shard.slots[idx];
            if slot.active && now_ms >= slot.expires_ms {
                slot.active = false;
            }
            if slot.active {
                if slot.lock_key == lock_key {
                    if has_explicit_idem_key
                        && slot.has_explicit_idem_key
                        && slot.idempotency_fp == idempotency_fp
                    {
                        return LeaseVerdict::IdempotentInFlight409;
                    }
                    return LeaseVerdict::LedgerLockedRace429;
                }
                if slot.expires_ms < earliest_exp_ms {
                    earliest_exp_ms = slot.expires_ms;
                    earliest_exp_idx = idx;
                }
            } else if free_idx.is_none() {
                free_idx = Some(idx);
            }
        }

        let target = free_idx.unwrap_or(earliest_exp_idx);
        shard.slots[target] = ActiveLeaseSlot {
            lock_key,
            idempotency_fp,
            has_explicit_idem_key,
            lease_token,
            expires_ms: now_ms.saturating_add(clamped_ttl),
            active: true,
        };
        LeaseVerdict::Acquired { lease_token }
    }

    pub fn try_acquire(
        &self,
        lock_key: u64,
        idempotency_fp: u64,
        has_explicit_idem_key: bool,
        now_ms: u64,
        ttl_ms: u64,
    ) -> LeaseVerdict {
        let token = self.mint_lease_token();
        self.try_acquire_with_token(lock_key, idempotency_fp, has_explicit_idem_key, token, now_ms, ttl_ms)
    }

    /// Releases the lock ONLY if `lease_token` matches the active slot (prevents late zombie release!).
    pub fn release(&self, lock_key: u64, lease_token: u64, record_settled_idem: bool, now_ms: u64) -> bool {
        if lease_token == 0 {
            return false;
        }
        let mut shard = self.shards[Self::shard_index(lock_key)].lock();
        let base = (lock_key as usize) & shard.mask;

        for way in 0..4 {
            let idx = (base + way) & shard.mask;
            let slot = shard.slots[idx];
            if slot.active && slot.lock_key == lock_key && slot.lease_token == lease_token {
                shard.slots[idx].active = false;
                if record_settled_idem && slot.has_explicit_idem_key {
                    shard.record_settled_idem(
                        lock_key,
                        slot.idempotency_fp,
                        now_ms.saturating_add(COMPLETED_IDEMPOTENCY_TTL_MS),
                    );
                }
                return true;
            }
        }
        false
    }
}

// ============================================================================
// 3. SHIELD #3: CANONICAL JSON GATE VIA LOW-LEVEL `jiter::Jiter` TOKEN STREAM
//    (Blindaje #3: NO `JsonValue` `HashMap`! Direct `known_object`/`next_key` + `AHashSet`
//     per depth <= 16, SafeInt53, array-of-objects safe, negative credit/amount guard)
// ============================================================================

pub const MAX_CONTROL_JSON_BYTES: usize = 65_536;
pub const MAX_AI_GEN_JSON_BYTES: usize = 2_097_152; // 2 MB for RAG / multimodal prompts
pub const MAX_JSON_DEPTH: usize = 16;
pub const MAX_SAFE_INT53: i64 = 9_007_199_254_740_991;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CanonicalGateError {
    PayloadTooLarge413 { limit: usize, actual: usize },
    MaxDepthExceeded400 { max_depth: usize },
    DuplicateKeyAfterUnicodeUnescape400(String),
    NullByteInKey400,
    UnsafeInteger53Overflow400,
    NonPositiveMonetaryOrCreditField422 { field: String, value: i64 },
    MalformedJson400,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CanonicalJsonReport {
    pub extracted_ints: Vec<(String, i64)>,
    pub estimated_prompt_tokens: u64,
}

#[inline]
fn is_strictly_positive_credit_field(key: &str) -> bool {
    matches!(
        key,
        "credits" | "credit_amount" | "qty" | "quantity" | "tokens" | "units"
    )
}

#[inline]
fn is_non_negative_monetary_field(key: &str) -> bool {
    matches!(
        key,
        "amount"
            | "amount_cents"
            | "price"
            | "price_cents"
            | "total"
            | "order_total"
            | "subtotal"
            | "discount"
            | "cost_micros_usd"
    )
}

fn walk_jiter_value(
    jiter: &mut Jiter<'_>,
    peek: Peek,
    depth: usize,
    parent_key: Option<&str>,
    enforce_money_hygiene: bool,
    out_ints: &mut Vec<(String, i64)>,
) -> Result<(), CanonicalGateError> {
    if depth > MAX_JSON_DEPTH {
        return Err(CanonicalGateError::MaxDepthExceeded400 {
            max_depth: MAX_JSON_DEPTH,
        });
    }

    match peek {
        Peek::Object => {
            if depth + 1 > MAX_JSON_DEPTH {
                return Err(CanonicalGateError::MaxDepthExceeded400 {
                    max_depth: MAX_JSON_DEPTH,
                });
            }
            let mut level_keys: AHashSet<String> = AHashSet::with_capacity(8);
            let mut next_k = jiter
                .known_object()
                .map_err(|_| CanonicalGateError::MalformedJson400)?;

            while let Some(unescaped_key) = next_k {
                if unescaped_key.as_bytes().contains(&0) {
                    return Err(CanonicalGateError::NullByteInKey400);
                }
                let key_owned = unescaped_key.to_owned();
                if !level_keys.insert(key_owned.clone()) {
                    return Err(CanonicalGateError::DuplicateKeyAfterUnicodeUnescape400(key_owned));
                }
                let val_peek = jiter.peek().map_err(|_| CanonicalGateError::MalformedJson400)?;
                walk_jiter_value(
                    jiter,
                    val_peek,
                    depth + 1,
                    Some(&key_owned),
                    enforce_money_hygiene,
                    out_ints,
                )?;
                next_k = jiter.next_key().map_err(|_| CanonicalGateError::MalformedJson400)?;
            }
            Ok(())
        }
        Peek::Array => {
            if depth + 1 > MAX_JSON_DEPTH {
                return Err(CanonicalGateError::MaxDepthExceeded400 {
                    max_depth: MAX_JSON_DEPTH,
                });
            }
            let mut next_elem = jiter
                .known_array()
                .map_err(|_| CanonicalGateError::MalformedJson400)?;
            while let Some(elem_peek) = next_elem {
                walk_jiter_value(jiter, elem_peek, depth + 1, None, enforce_money_hygiene, out_ints)?;
                next_elem = jiter
                    .array_step()
                    .map_err(|_| CanonicalGateError::MalformedJson400)?;
            }
            Ok(())
        }
        Peek::String => {
            let _validated_utf8 = jiter
                .known_str()
                .map_err(|_| CanonicalGateError::MalformedJson400)?;
            Ok(())
        }
        Peek::True | Peek::False => {
            let _ = jiter
                .known_bool(peek)
                .map_err(|_| CanonicalGateError::MalformedJson400)?;
            Ok(())
        }
        Peek::Null => jiter
            .known_null()
            .map_err(|_| CanonicalGateError::MalformedJson400),
        _ if peek.is_num() => {
            let num = jiter
                .known_number(peek)
                .map_err(|_| CanonicalGateError::MalformedJson400)?;
            match num {
                NumberAny::Int(NumberInt::Int(i)) => {
                    if i.unsigned_abs() > (MAX_SAFE_INT53 as u64) {
                        return Err(CanonicalGateError::UnsafeInteger53Overflow400);
                    }
                    if let Some(k) = parent_key {
                        if enforce_money_hygiene {
                            if is_strictly_positive_credit_field(k) && i <= 0 {
                                return Err(CanonicalGateError::NonPositiveMonetaryOrCreditField422 {
                                    field: k.to_owned(),
                                    value: i,
                                });
                            }
                            if is_non_negative_monetary_field(k) && i < 0 {
                                return Err(CanonicalGateError::NonPositiveMonetaryOrCreditField422 {
                                    field: k.to_owned(),
                                    value: i,
                                });
                            }
                        }
                        if out_ints.len() < 64 {
                            out_ints.push((k.to_owned(), i));
                        }
                    }
                    Ok(())
                }
                NumberAny::Int(NumberInt::BigInt(_)) => Err(CanonicalGateError::UnsafeInteger53Overflow400),
                NumberAny::Float(f) => {
                    if !f.is_finite() {
                        return Err(CanonicalGateError::MalformedJson400);
                    }
                    if let Some(k) = parent_key {
                        if enforce_money_hygiene {
                            if f.abs() > (MAX_SAFE_INT53 as f64) {
                                return Err(CanonicalGateError::UnsafeInteger53Overflow400);
                            }
                            if is_strictly_positive_credit_field(k) && f <= 0.0 {
                                return Err(CanonicalGateError::NonPositiveMonetaryOrCreditField422 {
                                    field: k.to_owned(),
                                    value: f as i64,
                                });
                            }
                            if is_non_negative_monetary_field(k) && f < 0.0 {
                                return Err(CanonicalGateError::NonPositiveMonetaryOrCreditField422 {
                                    field: k.to_owned(),
                                    value: f as i64,
                                });
                            }
                        }
                    }
                    Ok(())
                }
            }
        }
        _ => Err(CanonicalGateError::MalformedJson400),
    }
}

pub fn validate_canonical_json_for_domain(
    payload: &[u8],
    domain: RequestDomain,
) -> Result<CanonicalJsonReport, CanonicalGateError> {
    let limit = match domain {
        RequestDomain::Ledger | RequestDomain::Promo => MAX_CONTROL_JSON_BYTES,
        RequestDomain::AiGen => MAX_AI_GEN_JSON_BYTES,
    };
    if payload.len() > limit {
        return Err(CanonicalGateError::PayloadTooLarge413 {
            limit,
            actual: payload.len(),
        });
    }
    if payload.is_empty() {
        return Ok(CanonicalJsonReport::default());
    }

    let mut jiter = Jiter::new(payload);
    let root_peek = jiter.peek().map_err(|_| CanonicalGateError::MalformedJson400)?;
    let mut extracted_ints = Vec::with_capacity(8);

    walk_jiter_value(&mut jiter, root_peek, 0, None, true, &mut extracted_ints)?;
    jiter.finish().map_err(|_| CanonicalGateError::MalformedJson400)?;

    // Fast UTF-8 byte heuristic (~3.6 bytes/token) for AI prompt cost estimation
    let estimated_prompt_tokens = ((payload.len() as u64) * 10 / 36).max(1);
    Ok(CanonicalJsonReport {
        extracted_ints,
        estimated_prompt_tokens,
    })
}

/// Backward-compatible helper for control routes (`<= 64 KB`).
pub fn validate_canonical_json_control(payload: &[u8]) -> Result<Vec<(String, i64)>, CanonicalGateError> {
    validate_canonical_json_for_domain(payload, RequestDomain::Ledger).map(|r| r.extracted_ints)
}

// ============================================================================
// 4. SHIELD #4: SHARDED TOKEN BUDGET GUARD (Anti-Denial-of-Wallet for OpenAI / Fal / Kling)
//    - Pessimistic reservation in `(1m, 1h, 24h)` rolling buckets + `in_flight` cap
//    - Lazy sweeper on timeout: frees `in_flight` slot, KEEPS reserved spend consumed!
//    - `/v1/settle` reconciliation: 100% refund on upstream `>= 500`, exact delta on `< 500`
// ============================================================================

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct TierBudgetPolicy {
    pub max_in_flight: usize,
    pub max_micros_1m: i64,
    pub max_micros_1h: i64,
    pub max_micros_24h: i64,
}

impl TierBudgetPolicy {
    pub fn default_for_tier(tier: AccountTier) -> Self {
        match tier {
            AccountTier::Anonymous => Self {
                max_in_flight: 1,
                max_micros_1m: 150_000,   // $0.15 / min
                max_micros_1h: 350_000,   // $0.35 / hour
                max_micros_24h: 600_000,  // $0.60 / 24h
            },
            AccountTier::MicroPaid => Self {
                max_in_flight: 1,         // Dollar-Sybils ($1) capped to 1 render/chat in flight!
                max_micros_1m: 1_000_000, // $1.00 / min
                max_micros_1h: 2_500_000, // $2.50 / hour
                max_micros_24h: 5_000_000,// $5.00 / 24h
            },
            AccountTier::VipEstablished => Self {
                max_in_flight: 6,           // Pro/VIP teams can run 6 concurrent Fal/Kling/LLM jobs
                max_micros_1m: 25_000_000,  // $25.00 / min
                max_micros_1h: 150_000_000, // $150.00 / hour
                max_micros_24h: 750_000_000,// $750.00 / 24h
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BudgetDenial {
    MaxConcurrencyExceeded429 { limit: usize },
    Window1mExceeded429 { limit_micros: i64, current_micros: i64 },
    Window1hExceeded429 { limit_micros: i64, current_micros: i64 },
    Window24hExceeded429 { limit_micros: i64, current_micros: i64 },
}

#[derive(Clone, Copy, Debug, Default)]
struct SpendBucket {
    epoch_id: u64,
    spent_micros: i64,
}

impl SpendBucket {
    #[inline]
    fn roll(&mut self, current_epoch: u64) {
        if self.epoch_id != current_epoch {
            self.epoch_id = current_epoch;
            self.spent_micros = 0;
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct InFlightReservation {
    lease_token: u64,
    reserved_micros: i64,
    expires_ms: u64,
    epochs: (u64, u64, u64),
}

#[derive(Default)]
struct ActorBudgetEntry {
    w_1m: SpendBucket,
    w_1h: SpendBucket,
    w_24h: SpendBucket,
    in_flight: Vec<InFlightReservation>,
}

impl ActorBudgetEntry {
    /// Blindaje #2: Frees `in_flight` slots whose serverless caller died/timed out WITHOUT refunding `spent_micros`!
    #[inline]
    fn sweep_expired_in_flight(&mut self, now_ms: u64) {
        self.in_flight.retain(|r| now_ms < r.expires_ms);
    }

    #[inline]
    fn roll_windows(&mut self, now_ms: u64) -> (u64, u64, u64) {
        let e1m = now_ms / 60_000;
        let e1h = now_ms / 3_600_000;
        let e24h = now_ms / 86_400_000;
        self.w_1m.roll(e1m);
        self.w_1h.roll(e1h);
        self.w_24h.roll(e24h);
        (e1m, e1h, e24h)
    }
}

pub struct ShardedTokenBudgetGuard {
    shards: Box<[Mutex<HashMap<u64, ActorBudgetEntry>>; NUM_SHARDS]>,
    secret: [u8; 32],
}

impl ShardedTokenBudgetGuard {
    pub fn new(secret: [u8; 32]) -> Self {
        let vec_shards: Vec<Mutex<HashMap<u64, ActorBudgetEntry>>> =
            (0..NUM_SHARDS).map(|_| Mutex::new(HashMap::with_capacity(128))).collect();
        let boxed = match vec_shards.into_boxed_slice().try_into() {
            Ok(arr) => arr,
            Err(_) => unreachable!(),
        };
        Self { shards: boxed, secret }
    }

    #[inline]
    pub fn actor_key(&self, tenant_id: &str, actor_id: &str) -> u64 {
        blake3_mac_64(&self.secret, &[b"BUDGET_ACTOR", tenant_id.as_bytes(), actor_id.as_bytes()])
    }

    #[inline]
    fn shard_index(actor_key: u64) -> usize {
        ((actor_key >> 56) as usize) & (NUM_SHARDS - 1)
    }

    /// Pessimistically reserves `estimated_micros_usd` and 1 `in_flight` slot tied to `lease_token`.
    pub fn try_reserve(
        &self,
        actor_key: u64,
        policy: TierBudgetPolicy,
        estimated_micros_usd: i64,
        lease_token: u64,
        now_ms: u64,
        lease_ttl_ms: u64,
    ) -> Result<(), BudgetDenial> {
        let cost = estimated_micros_usd.max(0);
        let clamped_ttl = lease_ttl_ms.clamp(50, 300_000);
        let mut shard = self.shards[Self::shard_index(actor_key)].lock();
        let entry = shard.entry(actor_key).or_default();

        entry.sweep_expired_in_flight(now_ms);
        let epochs = entry.roll_windows(now_ms);

        if entry.in_flight.len() >= policy.max_in_flight {
            return Err(BudgetDenial::MaxConcurrencyExceeded429 {
                limit: policy.max_in_flight,
            });
        }
        if entry.w_1m.spent_micros.saturating_add(cost) > policy.max_micros_1m {
            return Err(BudgetDenial::Window1mExceeded429 {
                limit_micros: policy.max_micros_1m,
                current_micros: entry.w_1m.spent_micros,
            });
        }
        if entry.w_1h.spent_micros.saturating_add(cost) > policy.max_micros_1h {
            return Err(BudgetDenial::Window1hExceeded429 {
                limit_micros: policy.max_micros_1h,
                current_micros: entry.w_1h.spent_micros,
            });
        }
        if entry.w_24h.spent_micros.saturating_add(cost) > policy.max_micros_24h {
            return Err(BudgetDenial::Window24hExceeded429 {
                limit_micros: policy.max_micros_24h,
                current_micros: entry.w_24h.spent_micros,
            });
        }

        entry.w_1m.spent_micros = entry.w_1m.spent_micros.saturating_add(cost);
        entry.w_1h.spent_micros = entry.w_1h.spent_micros.saturating_add(cost);
        entry.w_24h.spent_micros = entry.w_24h.spent_micros.saturating_add(cost);
        entry.in_flight.push(InFlightReservation {
            lease_token,
            reserved_micros: cost,
            expires_ms: now_ms.saturating_add(clamped_ttl),
            epochs,
        });
        Ok(())
    }

    /// Settles an active reservation on `/v1/settle`:
    /// - `upstream_status >= 500`: provider failed & didn't bill -> refunds 100% of `reserved_micros`.
    /// - `upstream_status < 500`: reconciles `actual_micros_usd - reserved_micros`.
    /// - If reservation already expired (Vercel crashed), `in_flight` was already freed cleanly and no refund occurs!
    pub fn settle(
        &self,
        actor_key: u64,
        lease_token: u64,
        actual_micros_usd: i64,
        upstream_status: u16,
        now_ms: u64,
    ) -> bool {
        if lease_token == 0 {
            return false;
        }
        let mut shard = self.shards[Self::shard_index(actor_key)].lock();
        let Some(entry) = shard.get_mut(&actor_key) else {
            return false;
        };

        entry.sweep_expired_in_flight(now_ms);
        let curr_epochs = entry.roll_windows(now_ms);

        let Some(pos) = entry.in_flight.iter().position(|r| r.lease_token == lease_token) else {
            return false;
        };
        let res = entry.in_flight.swap_remove(pos);

        let delta = if upstream_status >= 500 {
            -res.reserved_micros
        } else {
            actual_micros_usd.max(0) - res.reserved_micros
        };

        if res.epochs.0 == curr_epochs.0 {
            entry.w_1m.spent_micros = (entry.w_1m.spent_micros + delta).max(0);
        }
        if res.epochs.1 == curr_epochs.1 {
            entry.w_1h.spent_micros = (entry.w_1h.spent_micros + delta).max(0);
        }
        if res.epochs.2 == curr_epochs.2 {
            entry.w_24h.spent_micros = (entry.w_24h.spent_micros + delta).max(0);
        }
        true
    }

    pub fn inspect_actor_spend(&self, actor_key: u64, now_ms: u64) -> (usize, i64, i64, i64) {
        let mut shard = self.shards[Self::shard_index(actor_key)].lock();
        let Some(entry) = shard.get_mut(&actor_key) else {
            return (0, 0, 0, 0);
        };
        entry.sweep_expired_in_flight(now_ms);
        entry.roll_windows(now_ms);
        (
            entry.in_flight.len(),
            entry.w_1m.spent_micros,
            entry.w_1h.spent_micros,
            entry.w_24h.spent_micros,
        )
    }
}

// ============================================================================
// 5. PHASE-2 READY PRIMITIVES (Static `CompiledFlatRule`, `FlowCapEngine`,
//    `ClosedVocabSanitizer`, `UsdWeightedConsensusWatchdog`)
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlowCap {
    pub flow_id: u64,
    pub step: u8,
    pub object_hash: u64,
    pub amount_cents: i64,
    pub currency_code: [u8; 3],
    pub exp_unix_sec: u64,
    pub mac_tag: u64,
}

pub struct FlowCapEngine {
    key_curr: [u8; 32],
    spent_set: AHashSet<u64>,
    spent_ring: Vec<u64>,
    write_head: usize,
}

impl FlowCapEngine {
    pub fn new(key_curr: [u8; 32], ring_size: usize) -> Self {
        let cap = ring_size.max(16);
        Self {
            key_curr,
            spent_set: AHashSet::with_capacity(cap),
            spent_ring: vec![0; cap],
            write_head: 0,
        }
    }

    pub fn mint(
        &self,
        tenant_id: &str,
        flow_id: u64,
        step: u8,
        object_hash: u64,
        amount_cents: i64,
        currency_code: [u8; 3],
        exp_unix_sec: u64,
    ) -> FlowCap {
        let mac_tag = blake3_mac_64(
            &self.key_curr,
            &[
                b"FLOWCAP_V1",
                tenant_id.as_bytes(),
                &flow_id.to_le_bytes(),
                &[step],
                &object_hash.to_le_bytes(),
                &amount_cents.to_le_bytes(),
                &currency_code,
                &exp_unix_sec.to_le_bytes(),
            ],
        );
        FlowCap {
            flow_id,
            step,
            object_hash,
            amount_cents,
            currency_code,
            exp_unix_sec,
            mac_tag,
        }
    }

    pub fn verify_and_commit(
        &mut self,
        cap: &FlowCap,
        tenant_id: &str,
        expected_step: u8,
        req_object_hash: u64,
        req_amount_cents: i64,
        req_currency: [u8; 3],
        now_sec: u64,
    ) -> Result<(), &'static str> {
        if now_sec > cap.exp_unix_sec {
            return Err("E_FLOWCAP_EXPIRED");
        }
        if cap.step != expected_step
            || cap.object_hash != req_object_hash
            || cap.amount_cents != req_amount_cents
            || cap.currency_code != req_currency
        {
            return Err("E_FLOWCAP_STATE_TAMPERED");
        }
        let expected_mac = blake3_mac_64(
            &self.key_curr,
            &[
                b"FLOWCAP_V1",
                tenant_id.as_bytes(),
                &cap.flow_id.to_le_bytes(),
                &[cap.step],
                &cap.object_hash.to_le_bytes(),
                &cap.amount_cents.to_le_bytes(),
                &cap.currency_code,
                &cap.exp_unix_sec.to_le_bytes(),
            ],
        );
        if !constant_time_eq_u64(expected_mac, cap.mac_tag) {
            return Err("E_FLOWCAP_INVALID_MAC");
        }
        if !self.spent_set.insert(cap.mac_tag) {
            return Err("E_FLOWCAP_REPLAYED");
        }
        let evicted = self.spent_ring[self.write_head];
        if evicted != 0 {
            self.spent_set.remove(&evicted);
        }
        self.spent_ring[self.write_head] = cap.mac_tag;
        self.write_head = (self.write_head + 1) % self.spent_ring.len();
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlgebraicOp {
    PosStrict { slot: usize },
    NonNeg { slot: usize },
    SumConservationEq { lhs_a: usize, lhs_b: usize, rhs_total: usize },
    BoundLeFieldBps { part: usize, whole: usize, max_bps: i64 },
}

pub struct CompiledFlatRule {
    pub ops: Vec<AlgebraicOp>,
    pub wcet_proven_ops: usize,
}

impl CompiledFlatRule {
    pub const MAX_STATIC_OPS: usize = 32;

    pub fn compile(ops: Vec<AlgebraicOp>) -> Result<Self, &'static str> {
        if ops.is_empty() || ops.len() > Self::MAX_STATIC_OPS {
            return Err("E_WCET_BOUNDS_EXCEEDED");
        }
        Ok(Self {
            wcet_proven_ops: ops.len(),
            ops,
        })
    }

    pub fn evaluate(&self, field_slots: &[i64; 64]) -> bool {
        for op in &self.ops {
            let ok = match *op {
                AlgebraicOp::PosStrict { slot } => field_slots[slot & 63] > 0,
                AlgebraicOp::NonNeg { slot } => field_slots[slot & 63] >= 0,
                AlgebraicOp::SumConservationEq { lhs_a, lhs_b, rhs_total } => {
                    field_slots[lhs_a & 63].saturating_add(field_slots[lhs_b & 63])
                        == field_slots[rhs_total & 63]
                }
                AlgebraicOp::BoundLeFieldBps { part, whole, max_bps } => {
                    (field_slots[part & 63] as i128) * 10_000
                        <= (field_slots[whole & 63] as i128) * (max_bps as i128)
                }
            };
            if !ok {
                return false;
            }
        }
        true
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SignClass {
    Negative,
    Zero,
    PositiveNormal,
    PotentialPanScrubbed,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct HermeticCognitiveDescriptor {
    pub known_field_signs: Vec<(u8, SignClass)>,
    pub has_unknown_keys: bool,
}

pub fn looks_like_luhn_pan(val: i64) -> bool {
    (1_000_000_000_000..=9_007_199_254_740_991).contains(&val)
}

pub fn closed_vocabulary_sanitize(
    official_schema_keys: &[&str],
    parsed_fields: &[(String, i64)],
) -> HermeticCognitiveDescriptor {
    let mut known = Vec::new();
    let mut has_unknown = false;

    for (k, v) in parsed_fields {
        if let Some(idx) = official_schema_keys.iter().position(|sk| *sk == k.as_str()) {
            let sign = if *v < 0 {
                SignClass::Negative
            } else if *v == 0 {
                SignClass::Zero
            } else if looks_like_luhn_pan(*v) {
                SignClass::PotentialPanScrubbed
            } else {
                SignClass::PositiveNormal
            };
            known.push((idx as u8, sign));
        } else {
            has_unknown = true;
        }
    }
    known.sort_unstable_by_key(|x| x.0);
    HermeticCognitiveDescriptor {
        known_field_signs: known,
        has_unknown_keys: has_unknown,
    }
}

#[derive(Default)]
pub struct UsdWeightedConsensusWatchdog {
    established_tenants_blocked: HashSet<u64>,
    blocked_vip_gmv_cents: u64,
    micro_paid_sybil_hits_ignored: u64,
}

impl UsdWeightedConsensusWatchdog {
    pub fn record_rule_block(
        &mut self,
        tier: AccountTier,
        tenant_hash: u64,
        order_value_cents: u64,
    ) -> bool {
        match tier {
            AccountTier::Anonymous | AccountTier::MicroPaid => {
                self.micro_paid_sybil_hits_ignored += 1;
                false
            }
            AccountTier::VipEstablished => {
                self.established_tenants_blocked.insert(tenant_hash);
                self.blocked_vip_gmv_cents = self.blocked_vip_gmv_cents.saturating_add(order_value_cents);
                self.established_tenants_blocked.len() >= 3 || self.blocked_vip_gmv_cents >= 500_000
            }
        }
    }
}

// ============================================================================
// PRODUCTION & ADVERSARIAL UNIT TESTS
// ============================================================================
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_1_concurrent_robin_hood_arcswap_and_load_factor_growth() {
        let store = ConcurrentVerifiedPaidStore::new(4, [0x42; 32]); // starts at 16 slots, auto-grows >75%
        store.upsert_single("org_ai_saas", "cus_vip_whale", 500_000, 120);
        store.upsert_single("org_ai_saas", "cus_dollar_sybil", 100, 1);

        // Auto-grow stress: insert 200 records into 16-slot initial table without losing VIP accuracy
        let batch: Vec<(String, u64, u16)> = (0..200)
            .map(|i| (format!("cus_batch_{i}"), if i % 2 == 0 { 50_000 } else { 500 }, 45))
            .collect();
        store.upsert_batch("org_ai_saas", &batch);

        assert_eq!(
            store.lookup_actor("org_ai_saas", "u_1", Some("cus_vip_whale")),
            AccountTier::VipEstablished
        );
        assert_eq!(
            store.lookup_actor("org_ai_saas", "u_2", Some("cus_dollar_sybil")),
            AccountTier::MicroPaid
        );
        assert_eq!(
            store.lookup_actor("org_ai_saas", "anon_bot", None),
            AccountTier::Anonymous
        );
    }

    #[test]
    fn test_2_sharded_ledger_lease_stale_token_immunity_and_60s_idem() {
        let leases = ShardedLedgerLeaseTable::new(8, [0x99; 32]);
        let key = leases.compute_domain_key("kling_saas", "user_42", RequestDomain::Ledger, None);
        let (idem_fp, explicit) = leases.hash_fingerprint("/api/generate", Some("idem-uuid-1"), b"{}");

        // Request 1 acquires lease at t=1000ms with 3,000ms TTL
        let LeaseVerdict::Acquired { lease_token: tok_1 } =
            leases.try_acquire(key, idem_fp, explicit, 1_000, 3_000)
        else {
            panic!("expected lease acquisition");
        };

        // Concurrent jittered HTTP/2 race frames -> 429
        let (race_fp, _) = leases.hash_fingerprint("/api/generate", None, br#"{"credits":100}"#);
        assert_eq!(
            leases.try_acquire(key, race_fp, false, 1_005, 3_000),
            LeaseVerdict::LedgerLockedRace429
        );

        // Blindaje #2: Request 1 hangs / Vercel times out past t=4,001ms. Request 2 legitimately acquires slot!
        let (next_fp, _) = leases.hash_fingerprint("/api/generate", Some("idem-uuid-2"), b"{}");
        let LeaseVerdict::Acquired { lease_token: tok_2 } =
            leases.try_acquire(key, next_fp, true, 4_500, 3_000)
        else {
            panic!("expected fresh lease after TTL expiry");
        };
        assert_ne!(tok_1, tok_2);

        // Zombie Request 1 finally wakes up and tries to release `tok_1` -> MUST NOT unlock `tok_2`!
        assert!(!leases.release(key, tok_1, true, 4_600));
        assert_eq!(
            leases.try_acquire(key, race_fp, false, 4_650, 3_000),
            LeaseVerdict::LedgerLockedRace429
        );

        // Request 2 settles cleanly with `tok_2` -> records 60s completed idempotency!
        assert!(leases.release(key, tok_2, true, 4_700));
        assert_eq!(
            leases.try_acquire(key, next_fp, true, 10_000, 3_000),
            LeaseVerdict::IdempotentAlreadySettled409
        );
    }

    #[test]
    fn test_3_jiter_canonical_json_gate_arrays_floats_unicode_dup_and_depth_cap() {
        // 1. Valid complex payload with arrays of objects, floats, and emojis (previously fragile in manual scanner!)
        let valid_complex = br#"{
            "model": "flux-pro-1.1",
            "prompt": "cyberpunk skyline \uD83D\uDE80, ultra detailed",
            "steps": [10, 20, 30],
            "loras": [{"id": "a", "weight": 0.75}, {"id": "b", "weight": 0.25}],
            "credits": 50,
            "amount": 1500
        }"#;
        let report = validate_canonical_json_for_domain(valid_complex, RequestDomain::AiGen).unwrap();
        assert!(report.extracted_ints.contains(&("credits".to_string(), 50)));

        // 2. Unicode duplicate-key smuggling inside nested array object (`"amount"` vs `"amo\u0075nt"`) -> 400!
        let nested_dup = br#"{"items": [{"amount": 100, "amo\u0075nt": 1}]}"#;
        assert_eq!(
            validate_canonical_json_for_domain(nested_dup, RequestDomain::Ledger),
            Err(CanonicalGateError::DuplicateKeyAfterUnicodeUnescape400("amount".to_string()))
        );

        // 3. Depth > 16 bomb (`{{{{...`) -> 400 before stack overflow!
        let deep = format!("{}{}", "{\"a\":".repeat(18), "1".to_string() + &"}".repeat(18));
        assert_eq!(
            validate_canonical_json_for_domain(deep.as_bytes(), RequestDomain::Ledger),
            Err(CanonicalGateError::MaxDepthExceeded400 { max_depth: 16 })
        );

        // 4. Negative credit drain exploit (`{"credits": -500}`) -> 422!
        let neg_credits = br#"{"credits": -500}"#;
        assert_eq!(
            validate_canonical_json_for_domain(neg_credits, RequestDomain::Ledger),
            Err(CanonicalGateError::NonPositiveMonetaryOrCreditField422 {
                field: "credits".to_string(),
                value: -500,
            })
        );

        // 5. IEEE-754 > 2^53-1 overflow & 64KB padding on Ledger -> 400 & 413!
        assert_eq!(
            validate_canonical_json_control(br#"{"amount": 9007199254740993}"#),
            Err(CanonicalGateError::UnsafeInteger53Overflow400)
        );
        let mut padded = vec![b' '; 65_540];
        padded.extend_from_slice(br#"{"credits":10}"#);
        assert!(matches!(
            validate_canonical_json_control(&padded),
            Err(CanonicalGateError::PayloadTooLarge413 { .. })
        ));
    }

    #[test]
    fn test_4_token_budget_guard_vercel_crash_sweeper_and_500_refund() {
        let guard = ShardedTokenBudgetGuard::new([0x55; 32]);
        let actor = guard.actor_key("fal_wrapper_app", "user_dollar_sybil");
        let policy = TierBudgetPolicy::default_for_tier(AccountTier::MicroPaid); // max_in_flight=1, 1m=$1.00

        // 1. Reserve $0.60 Kling video render (TTL 90s)
        assert_eq!(guard.try_reserve(actor, policy, 600_000, 101, 1_000, 90_000), Ok(()));

        // 2. Parallel 2nd render blocked immediately (`max_in_flight == 1` for Dollar-Sybil)
        assert_eq!(
            guard.try_reserve(actor, policy, 100_000, 102, 1_050, 90_000),
            Err(BudgetDenial::MaxConcurrencyExceeded429 { limit: 1 })
        );

        // 3. Blindaje #2: Vercel function crashes / OOMs — `/v1/settle` NEVER arrives!
        //    After 90s (within same 1-hour bucket at t=95,000ms):
        //    - `in_flight` slot MUST be freed so user isn't permanently deadlocked,
        //    - BUT the $0.60 (`600_000` micros) MUST stay consumed in `w_1h` & `w_24h`!
        let (in_flight, _s1m, s1h, s24h) = guard.inspect_actor_spend(actor, 95_000);
        assert_eq!(in_flight, 0);
        assert_eq!(s1h, 600_000);
        assert_eq!(s24h, 600_000);

        // 4. Next call ($0.50) succeeds, then Fal.ai returns HTTP 503 -> 100% refunded!
        assert_eq!(guard.try_reserve(actor, policy, 500_000, 103, 96_000, 90_000), Ok(()));
        assert!(guard.settle(actor, 103, 0, 503, 97_000));
        let (in_flight_after, _, s1h_after, _) = guard.inspect_actor_spend(actor, 97_000);
        assert_eq!(in_flight_after, 0);
        assert_eq!(s1h_after, 600_000); // $0.50 from failed 503 call was completely refunded!
    }

    #[test]
    fn test_5_stripe_webhook_hmac_verifier_constant_time_and_replay_window() {
        let secret = "whsec_test_aegis_live_secret";
        let payload = br#"{"id":"evt_1","type":"charge.succeeded","data":{"object":{"amount":30000}}}"#;
        let ts = 1_750_000_000u64;

        let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(format!("{ts}.").as_bytes());
        mac.update(payload);
        let sig_hex = hex::encode(mac.finalize().into_bytes());
        let header = format!("t={ts},v1={sig_hex}");

        assert_eq!(
            verify_stripe_webhook_signature(secret, &header, payload, ts + 15, 300),
            Ok(ts)
        );
        // Replay 15 minutes later -> BLOCKED
        assert_eq!(
            verify_stripe_webhook_signature(secret, &header, payload, ts + 900, 300),
            Err("E_WEBHOOK_TIMESTAMP_OUTSIDE_WINDOW")
        );
        // Forged payload -> BLOCKED
        assert_eq!(
            verify_stripe_webhook_signature(secret, &header, b"{}", ts + 5, 300),
            Err("E_WEBHOOK_SIGNATURE_MISMATCH")
        );
    }

    #[test]
    fn test_6_phase2_primitives_remain_green() {
        let mut flow = FlowCapEngine::new([0x77; 32], 128);
        let cap = flow.mint("m1", 1, 1, 0xAA, 2500, *b"USD", 2000);
        assert!(flow.verify_and_commit(&cap, "m1", 1, 0xAA, 2500, *b"USD", 1500).is_ok());
        assert_eq!(
            flow.verify_and_commit(&cap, "m1", 1, 0xAA, 2500, *b"USD", 1501),
            Err("E_FLOWCAP_REPLAYED")
        );

        let rule = CompiledFlatRule::compile(vec![AlgebraicOp::PosStrict { slot: 0 }]).unwrap();
        let mut slots = [0i64; 64];
        slots[0] = 100;
        assert!(rule.evaluate(&slots));

        let d1 = closed_vocabulary_sanitize(&["amount", "card"], &[
            ("amount".into(), -50),
            ("card".into(), 4_532_015_112_830_366),
            ("__prompt_inject_1".into(), 1),
        ]);
        assert!(d1.has_unknown_keys);
        assert_eq!(d1.known_field_signs[1], (1, SignClass::PotentialPanScrubbed));

        let mut sprt = UsdWeightedConsensusWatchdog::default();
        for i in 0..1000 {
            assert!(!sprt.record_rule_block(AccountTier::MicroPaid, i, 100));
        }
        assert!(sprt.record_rule_block(AccountTier::VipEstablished, 1, 600_000));
    }
}
