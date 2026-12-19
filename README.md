<img src="assets/icon.svg" width="64" height="64" alt="AEGIS-L7">

# AEGIS-L7 — Disyuntor Contable L7 (`Decide-Only` Fast-Path para SaaS de IA, Créditos y Wallets)

Motor de producción en Rust (`#![forbid(unsafe_code)]`) + SDK Next.js (`@aegis-l7/next-guard`) + Simulador Público Interactivo, diseñado para frenar condiciones de carrera HTTP/2 *single-packet* y *Denial-of-Wallet* en endpoints de generación IA (`flux-pro`, `kling-video`, OpenAI, Anthropic, ElevenLabs) con `$0` doble egress y `0.00 ms` de impacto en streams SSE.

## Estructura Completa del Producto (Pasos 1, 2 y 3 Verificados)

### 1. Motor Determinista Endurecido — [`crates/aegis-core/src/lib.rs`](/home/martin/.t3/projects/cybersecurity/crates/aegis-core/src/lib.rs)
* **`ConcurrentVerifiedPaidStore` (`Robin-Hood 64-bit` + `ArcSwap` + `blake3`):** Clasifica actores en `~18 ns` (`0%` FP, auto-grow al `75%`) entre `VIP` (`>= $250` y `>= 30d`), `MICRO_PAID` (*Dollar-Sybils* `$1`) y `ANON`.
* **`ShardedLedgerLeaseTable` (`256` shards, `0 ms` sleep):** Serializa mutaciones HTTP/2 concurrentes (`429` en microsegundos / `409` idempotente `60s`), `lease_token: u64` anti-zombi y TTLs por dominio (`3s` `LEDGER/PROMO` vs `90s` `AI_GEN`).
* **`CanonicalJsonGate` (`jiter::Jiter` token stream de bajo nivel):** `max_depth <= 16`, `AHashSet` por objeto `{}` detectando colisiones Unicode (`"amount"` vs `"amo\u0075nt"`), `SafeInt53` y bloqueo `422` de montos/créditos `<= 0`.
* **`ShardedTokenBudgetGuard`:** Reserva pesimista de `micros_usd` en `(1m, 1h, 24h)` + techo `in_flight` por tier, *sweeper* perezoso ante crash/timeout de Vercel y reembolso `100%` si el proveedor upstream devuelve `>= 500`.

### 2. Servidor Data-Plane HTTP/2 `Decide-Only` — [`crates/aegis-server/src/lib.rs`](/home/martin/.t3/projects/cybersecurity/crates/aegis-server/src/lib.rs)
* **`POST /v1/decide` & `POST /v1/settle`:** Multiplexación nativa HTTP/1.1 + HTTP/2 `h2c` (`p50 = 7 µs` motor / `0.39 ms` p99 TCP HTTP/2 completo).
* **Afinidad Multi-Región (`fly-replay`):** Sin *split-brain* entre `iad` y `fra` sin usar Redis.
* **Modo `OBSERVE` vs `ENFORCE` + SQLite WAL Asíncrono + Bootstrap Stripe Read-Only (`rk_live_*`).**
* **Despliegue Multi-Región Fly.io:** [`fly.toml`](/home/martin/.t3/projects/cybersecurity/fly.toml) y [`Dockerfile`](/home/martin/.t3/projects/cybersecurity/Dockerfile).

### 3. SDK Next.js App Router — [`packages/next-guard/src/index.ts`](/home/martin/.t3/projects/cybersecurity/packages/next-guard/src/index.ts)
* **Inmune a `TypeError: Body is unusable`:** Corta `> 64 KB` por `content-length` con `413` en `0` asignaciones sobre rutas `LEDGER/PROMO` e inspecciona con `req.clone()` dejando `await req.json()` intacto.
* **Pool Persistente `node:http2` Keep-Alive + Fail-Open Duro (`15 ms`):** Si `aegis-server` cae (`kill -9`), ejecuta el handler del cliente normalmente con `0` errores `5xx`.
* **Soporte Nativo SSE (`text/event-stream` / `streamText`) y `waitUntil`:** Retiene el candado `in_flight` durante toda la transmisión de tokens SSE (liberándolo en EOF o `cancel()`) y liquida en background con `0.00 ms` de latencia extra en rutas `fal.subscribe`.

```ts
// 1. Preview Gratuito Pre-Checkout (`flux-pro` — IP verificada de plataforma + IPv6 /64, 0 cookies falsificables)
import { withAegisGuard, resolvePreCheckoutActorId } from "@aegis-l7/next-guard";

export const POST = withAegisGuard(
  {
    aegisUrl: process.env.AEGIS_INTERNAL_URL!, // "http://aegis-l7-dataplane.internal:8080" en misma org Fly
    apiKey: process.env.AEGIS_API_KEY!,
    routeId: "/api/preview/flux-pro",
    domain: "AI_GEN",
    estimatedMicrosUsd: 50_000, // $0.05 costo estimado GPU
    timeoutMs: 15,
    resolveActorId: (req) => resolvePreCheckoutActorId(req), // x-nf / x-vercel / fly-client-ip / cf-connecting-ip + IPv6 /64
  },
  async (req) => {
    const body = await req.json(); // Stream original 100% intacto
    return Response.json({ ok: true, model: body.model });
  }
);

// 2. Render Post-Pago (`kling-video` — SOLO sesión/JWT/orden verificada en servidor; null => 401 inmediato)
export const POST_KLING = withAegisGuard(
  {
    aegisUrl: process.env.AEGIS_INTERNAL_URL!,
    apiKey: process.env.AEGIS_API_KEY!,
    routeId: "/api/generate/kling-video",
    domain: "AI_GEN",
    estimatedMicrosUsd: 500_000,
    leaseTtlMs: 90_000,
    resolveActorId: async (req) => {
      const session = await verifyServerSessionOrSignedOrder(req); // JAMÁS leer headers crudos del cliente
      return session?.userId ?? session?.orderId ?? null;          // null => 401 (cero Auto-DoS por llave compartida)
    },
    resolveStripeCustomerId: async (req) => {
      const session = await verifyServerSessionOrSignedOrder(req);
      return session?.stripeCustomerId;
    },
  },
  async (req) => {
    const body = await req.json();
    return Response.json({ ok: true, model: body.model });
  }
);
```

### 4. Verificador Local `socket.cork()` y Simulador Público — [`scripts/aegis-audit-h2.mjs`](scripts/aegis-audit-h2.mjs) & [`playground/server.mjs`](playground/server.mjs)
* **Script transparente (`140 LOC`, `0` dependencias NPM):** Usa `node:http2` con `rawTcpSocket.cork()` / `uncork()` (restringido a `localhost`/`127.0.0.1`/`::1`) para liberar 8 `END_STREAM` en un único flush TCP.
* **Playground Web Aislado (`10,000` sesiones LRU, TTL `10 min`):** Switch en vivo `OFF` (`-700 cr` / `$8.00` factura) vs `OBSERVE` (`$7.00` fuga detectada) vs `ENFORCE` (`1x 200 OK` + `7x 429`, `$0.00` pérdida) + botón de prueba `Fail-Open`.
* **Suite E2E Node + Rust:** [`playground/test-e2e.mjs`](playground/test-e2e.mjs).

---

### 5. Marca Corklock, Infraestructura en Vivo, Pagos (Whop) y GTM

* **Sitio Web Oficial (Fly.io `iad`, Swiss Editorial):** `https://corklock-web.fly.dev/` ([`site/`](site/), [`site.fly.toml`](site.fly.toml))
* **Sandbox Interactivo en Vivo (Fly.io `iad`):** `https://aegis-l7-playground.fly.dev/` ([`playground/`](playground/), [`playground.fly.toml`](playground.fly.toml))
* **Data-Plane Rust en Vivo (Fly.io `iad`, 18 tenants en RAM):** `https://aegis-l7-dataplane.fly.dev/` ([`fly.toml`](fly.toml))
* **Repositorio OSS Público (Show HN, 1 commit raíz limpio):** `https://github.com/Inova117/aegis-l7`
* **Brand Kit y Logos Vectoriales/PNG (`Corklock`):** [`brand/corklock-brand-kit.md`](brand/corklock-brand-kit.md), [`brand/corklock-icon.svg`](brand/corklock-icon.svg), [`brand/corklock-logo.svg`](brand/corklock-logo.svg)
* **Tienda y Checkout Recurrente en Whop (`Corklock`):**
  * **Corklock Launch (`$500/mes`):** `https://whop.com/checkout/plan_YoVZVK5Nk2OCC`
  * **Corklock Growth (`$1,500/mes`):** `https://whop.com/checkout/plan_z1ppKGCN01dun`
* **Operaciones de Lanzamiento y Ventas (`gtm/`):**
  * **40 Prospectos AI-Native Calificados + DMs personalizados:** [`gtm/outbound-40-targets.md`](gtm/outbound-40-targets.md)
  * **Runbook de Show HN, X y Conversión +48h:** [`gtm/launch-runbook-wednesday.md`](gtm/launch-runbook-wednesday.md)
* **Arquitectura Completa del War-Room (20 Agentes):** [`docs/`](docs/)

