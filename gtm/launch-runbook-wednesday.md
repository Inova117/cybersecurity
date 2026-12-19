# Runbook Operativo de Lanzamiento y Ventas — Miércoles (Show HN + X + 30 DMs)

> **ESTADO DE INGENIERÍA:** `100% CONGELADO` (`crates/`, `packages/`, `playground/` e `Inova117/aegis-l7` intocables).
> **REGLA OPERATIVA #1 (CERO REINICIOS EN PORTADA):**
> Durante todo el miércoles está **PROHIBIDO** correr `fly deploy` o `fly secrets set` sobre `aegis-l7-dataplane`. Ya tienes **15 llaves `OBSERVE` reales pre-cargadas en RAM** (`pilot_01` a `pilot_15`) dentro de [`.pilot-keys.local.md`](../.pilot-keys.local.md). Entrégalas copiando y pegando en **5 segundos con `0` reinicios de VM**.

---

## 1. Cronograma Exacto por Hora (Miércoles — Hora EST)

### `08:15 AM EST` — Pre-Flight Healthcheck (3 Minutos)

Corre este bloque único en tu terminal local para confirmar que las 2 máquinas en Fly (`iad`) y el repo OSS responden `200 OK` antes de abrir Hacker News:

```bash
curl -fsSL https://aegis-l7-dataplane.fly.dev/healthz && echo ""
curl -fsSL -o /dev/null -w "PLAYGROUND_GET=%{http_code}\n" https://aegis-l7-playground.fly.dev/
curl -fsSI -o /dev/null -w "PLAYGROUND_HEAD=%{http_code}\n" https://aegis-l7-playground.fly.dev/
curl -fsSL -o /dev/null -w "VENDOR_GUARD_TS=%{http_code}\n" https://aegis-l7-playground.fly.dev/source/next-guard.ts
curl -fsSL -o /dev/null -w "AUDIT_SCRIPT_MJS=%{http_code}\n" https://aegis-l7-playground.fly.dev/source/aegis-audit-h2.mjs
curl -fsSL -o /dev/null -w "GITHUB_OSS_REPO=%{http_code}\n" https://github.com/Inova117/aegis-l7
~/.fly/bin/fly status -a aegis-l7-dataplane
~/.fly/bin/fly status -a aegis-l7-playground
```

*Criterio de luz verde:* `{"engine":"aegis-l7-v0.1","ok":true,"region":"iad"}` y los cinco códigos HTTP en **`200`**.

---

### `08:30 AM EST` — Publicación Exacta en Show HN (`news.ycombinator.com/submit`)

* **Title (`70` caracteres — límite duro HN: 80):**
  ```text
  Show HN: Corklock – Stop HTTP/2 single-packet credit drains on AI APIs
  ```
* **URL:**
  ```text
  https://aegis-l7-playground.fly.dev
  ```
* **Leave `text` blank** (en HN si llenas URL + text a la vez, HN descarta la URL; publica primero con `Title + URL` y **a los 10 segundos** pega este texto como el primer comentario del hilo):

```text
Hi HN,

While building an AI video app calling paid upstream APIs (Fal/Kling/OpenAI), I noticed how easy it is to drain credits on standard Next.js + Postgres/Supabase stacks even when auth, TLS, and Cloudflare WAF are properly configured.

Most credit checks run under Postgres's default READ COMMITTED isolation (`SELECT credits >= cost` -> call upstream API or deduct credits). If a client opens a single HTTP/2 connection, pre-sends 8 request bodies minus the last byte, and flushes all 8 final bytes in one TCP segment using `socket.cork()` / `uncork()`, all 8 `END_STREAM` frames hit the backend within ~200-300 microseconds. Every request reads the initial balance before the first write commits, turning $1 of credits into $8 of real upstream GPU/LLM spend. Standard WAFs and IP rate limiters miss it because it's 8 valid requests over one authenticated session.

Yes, you can fix individual SQL transactions with `SELECT ... FOR UPDATE` or `SERIALIZABLE`, but across dozens of AI/webhook/promo routes—especially when holding DB locks across 30s-90s upstream SSE or video generation calls would exhaust your Postgres connection pool—we wanted a stateless-feeling L7 circuit breaker in front of the routes.

So I built Corklock (`#![forbid(unsafe_code)]` Rust dataplane + a single-file zero-dependency Next.js App Router wrapper):

- Decide-Only architecture: inspects request metadata + <=64KB control JSON and returns a 32-byte verdict (`POST /v1/decide`). Response bodies and 180s SSE streams never pass through Corklock ($0 double egress). For SSE (`text/event-stream`), the wrapper holds the in-flight slot and settles on stream EOF/cancel.
- Zero-Sleep Atomic Ledger Lease: 256-shard lock table in RAM (`7 µs` p50 / `17 µs` p99 core evaluation; `~0.39 ms` p99 H2 round-trip). Frame #1 acquires the lease; frames #2..#8 immediately get `429 LEDGER_LOCKED` without sleeping threads.
- TokenBudgetGuard & Canonical JSON Gate: pessimistic micro-USD in-flight reservation (refunded on upstream >=500, lazy-swept if a serverless function dies before `/v1/settle`) + SIMD `jiter` token walker that catches `\uXXXX` duplicate-key smuggling (`"amount"` vs `"amo\u0075nt"`).
- Strict Fail-Open (`<15ms`): if our dataplane dies (`kill -9`) or times out, the wrapper bypasses cleanly so your checkout/app never throws a 5xx.

The link above is an isolated per-tab live sandbox running against the Rust binary where you can trigger an 8-stream `socket.cork()` single-packet burst with Aegis OFF, OBSERVE, ENFORCE, and simulate a 5s server kill to test Fail-Open.

Source code + a 140-line dependency-free `node:http2` script (`localhost` only) to test your own local endpoints: https://github.com/Inova117/aegis-l7

Curious to hear how others are handling in-flight budget locking for long-running LLM/video calls without tying up Postgres connections, and happy to have you try to break the sandbox.
```

---

### `08:35 AM – 11:30 AM EST` — Respuestas Técnicas de Respaldo (Anti-Objeciones HN)

Ten estas 3 respuestas listas para adaptar (responde técnico, conciso y sin tono defensivo):

#### Objeción A: *"Why not just use `SELECT ... FOR UPDATE`, atomic `UPDATE credits = credits - $1 WHERE credits >= $1`, or `SERIALIZABLE` in Postgres?"*
```text
100% agree that atomic `UPDATE ... WHERE credits >= cost RETURNING credits` (or `SELECT ... FOR UPDATE`) is the right foundation when the cost is fixed upfront and you own a single clean SQL transaction.

Where we kept seeing teams get burned in practice on AI apps:

1. Long-running variable/streaming calls + connection pool exhaustion: On LLM SSE streams (`streamText`) or multi-step agent runs, you don't know actual token spend until EOF 20-60s later, and if upstream Fal/OpenAI 500s at second 45 you have to refund. Holding a Postgres row lock + PgBouncer/Supabase transaction connection open for 60s across concurrent users starves the DB pool fast, whereas writing custom 2-phase reservation/reconciliation/timeout-sweeper tables across 15 Next.js routes is basically rebuilding a ledger state machine by hand.
2. Pre-checkout anonymous previews (`ANON`): Free preview routes (e.g. 1 free Flux/audio preview before signup) often have no user row in Postgres yet — locking in RAM by platform-verified IP / IPv6 `/64` prefix stops GPU burn before touching Postgres at all.
3. Legacy / ORM velocity: Most fast-shipping AI teams use Prisma/Drizzle/Supabase JS client calls (`findUnique` -> `fal.subscribe` -> `update`) across dozens of endpoints. Wrapping the route handler gives them an immediate L7 circuit breaker (`OBSERVE` first, then `ENFORCE`) while they refactor SQL at their own pace.
```

#### Objeción B: *"Why not just use Upstash / Redis Lua scripts for distributed locking?"*
```text
Redis + Lua definitely works if you already run a low-latency Redis cluster in the same region and write the pessimistic reservation + 5xx refund + crashed-worker sweeper Lua scripts yourself.

Two reasons we went with a purpose-built Rust `Decide-Only` process instead:
1. Tail latency & region affinity without distributed consensus: Inside the tenant's home region (`fly-replay` pins each tenant's 256-shard lock table to one machine's RAM), core evaluation is `7 µs` p50 (`17 µs` p99) and full H2 round-trip is `~0.39 ms` p99, with zero Redis serialization overhead.
2. Domain-specific L7 guards bundled in the same 32-byte call: Besides the in-flight lease and `(1m, 1h, 24h)` micro-USD sliding windows, `/v1/decide` runs a low-level `jiter` token-stream check for `\uXXXX` duplicate-key JSON smuggling (`"amount": 100` vs `"amo\u0075nt": 1`) and classifies Stripe customers into `MICRO_PAID (<$250)` vs `VIP (>=$250 & >=30d)` so $1 virtual-card sybils don't get paid-tier concurrency.
```

#### Objeción C: *"Putting an external network hop in front of my API routes sounds like a reliability risk / single point of failure."*
```text
That was our #1 constraint when designing it:

1. Decide-Only (`$0` payload/stream proxying): Aegis never sits in front of your DNS and never proxies response bodies or 180s SSE/video streams. Your route handler sends metadata + `<=64KB` control JSON over a persistent multiplexed `node:http2` connection and gets a 32-byte verdict.
2. Hard 15ms Fail-Open: `withAegisGuard` enforces a strict timeout (default `15ms` intra-region) and treats any timeout, TCP reset, `502`, or `401` as `FAIL_OPEN_BYPASS` — executing your route handler normally. You can test this right now in the sandbox with the "Kill Aegis Server (5s)" button: even with the dataplane dead, requests still return `200 OK` without dropping user traffic.
3. Single-file zero-dependency wrapper: Instead of pulling an opaque NPM dependency tree, `aegis-guard.ts` is one readable TypeScript file using only built-in `node:http2`, `node:net`, and `node:tls`.
```

---

### `09:00 AM EST` — Post en X + Guion Exacto de 35s para Video de Pantalla (Sin Cámara)

#### Guion de Grabación de Pantalla (`35 segundos`, `1080p`, zoom del navegador al `125%`, cero voz/cámara)
1. **`00:00 – 00:10` (El Problema en Vivo — `AEGIS: OFF`):**
   - Abre `https://aegis-l7-playground.fly.dev` (saldo inicial: **`$1.00 / 100 credits`**, factura API upstream: **`$0.00`**).
   - Haz clic en **"Fire 8-Stream Corked HTTP/2 Burst"**.
   - Deja 2 segundos en pantalla el resultado rojo: **`8x 200 OK`** en `< 300 µs`, saldo drenado a **`-700 credits`** y **`$8.00` quemados en GPU upstream con `$1.00` pagado**.
2. **`00:10 – 00:20` (Modo Auditoría Silenciosa — `AEGIS: OBSERVE`):**
   - Haz clic en **`Reset Sandbox`**, cambia el switch grande a **`OBSERVE`** y dispara el mismo burst.
   - Señala con el cursor el banner: **`0 requests blocked`** pero **`7 race conditions detected — Would have lost $7.00`**.
3. **`00:20 – 00:28` (Bloqueo en Microsegundos — `AEGIS: ENFORCE`):**
   - Haz clic en **`Reset Sandbox`**, cambia el switch a **`ENFORCE`** y dispara el burst.
   - Resultado instantáneo: **`Stream #1 -> 200 OK`**, **`Streams #2..#8 -> 429 LEDGER_LOCKED`** en microsegundos, saldo exacto **`0 credits`**, pérdida **`$0.00`**.
4. **`00:28 – 00:35` (Prueba Anti-Caídas — `Kill Aegis Server` + 1-Line Install):**
   - Haz clic en **"Kill Aegis Server (Test Fail-Open)"** y dispara un checkout normal: responde **`200 OK (FAIL_OPEN_BYPASS)`** sin tumbar la app. Baja 1 segundo al comando `curl -fsSL .../next-guard.ts` y corta.

#### Copy Exacto del Hilo en X (2 Tweets)

**Tweet 1 (con el video nativo de 35s adjunto):**
```text
If your Next.js AI app checks credits in Postgres (READ COMMITTED) before calling Fal, Replicate, ElevenLabs, or OpenAI:

8 HTTP/2 streams flushed in 1 `socket.cork()` TCP packet hit your balance check ~250µs apart — turning $1 of credits into $8 of real GPU/LLM spend.

Try it live in 1 click (no signup): https://aegis-l7-playground.fly.dev
```

**Tweet 2 (respuesta inmediata al Tweet 1):**
```text
We open-sourced Corklock to fix this without holding Postgres row locks across 60s video/SSE calls:

- `#![forbid(unsafe_code)]` Rust Decide-Only lock (`7µs` p50, $0 stream proxy)
- Holds `in_flight` across `text/event-stream` until EOF/cancel
- Strict 15ms Fail-Open (`kill -9` safe)
- 1-file zero-NPM-dep Next.js guard + 140-line localhost H2 tester:

https://github.com/Inova117/aegis-l7
```

---

### `09:30 AM – 04:30 PM EST` — Envío de los Primeros 30 DMs Personalizados

Usa los textos listos de [`gtm/outbound-40-targets.md`](./outbound-40-targets.md) en 3 bloques espaciados (para evitar *rate-limits* de X/LinkedIn y responder en caliente a cada founder):

* **`09:30 AM – 10:15 AM EST` (Ola 1 — 10 DMs):** Prospectos **`#1` al `#10`** (Arcads, StoryShort, Revid.ai, Submagic, Argil, Creatify, Crayo, Klap, Lumier, Hypernatural).
* **`01:00 PM – 01:45 PM EST` (Ola 2 — 10 DMs):** Prospectos **`#11` al `#20`** (Syllaby, AutoShorts, Faceless.video, Vizard, Hedra, Sync Labs, Simli, Tavus, Wondercraft, Jellypod).
* **`03:30 PM – 04:15 PM EST` (Ola 3 — 10 DMs):** Prospectos **`#21` al `#30`** (Bland AI, Vapi, Retell AI, HeadshotPro, Aragon AI, PhotoAI, Astria, Scenario, OpenArt, Dzine).
* *(Jueves `09:00 AM EST` — Ola 4: Prospectos **`#31` al `#40`** — Meshy, Tripo3D, Firecrawl, Gumloop, Chatbase, SiteGPT, PDF.ai, Jenni AI, Julius AI, Wordware).*

---

### Revisión de Leads Entrantes y Entrega de Llaves en `< 5 Segundos`

1. **Ver todos los leads capturados por el Playground en vivo:**
   ```bash
   ~/.fly/bin/fly ssh console -a aegis-l7-playground -q -C "cat /data/leads.jsonl"
   ```
2. **Cuando un founder responda *"send key"* o deje su correo en el Playground:**
   - Abre [`.pilot-keys.local.md`](../.pilot-keys.local.md).
   - Toma el siguiente `pilot_XX` libre (`pilot_01` .. `pilot_15`), escribe el nombre de la startup y hora en la columna **`Asignado a`**, y pégale su bloque de bienvenida pre-armado.
   - **Tiempo de respuesta:** `< 60 segundos`. **Reinicios de `aegis-l7-dataplane`:** `0`.

---

## 2. Playbook de Conversión a las +48 Horas (`OBSERVE` $\rightarrow$ `$500` / `$1,500` MRR)

### Paso A: Escaneo Automático de los 15 Pilotos (Viernes por la Mañana)

Corre este comando desde `/home/martin/.t3/projects/cybersecurity` para ver en una sola tabla cuántos requests evaluó cada piloto y cuántos dólares de API habría perdido en sus primeras 48 horas:

```bash
node -e '
const fs = require("fs");
(async () => {
  const tenants = JSON.parse(fs.readFileSync(".tenants.fly.local.json", "utf8"))
    .filter(t => t.tenant_id.startsWith("pilot_"));
  for (const t of tenants) {
    const r = await fetch("https://aegis-l7-dataplane.fly.dev/v1/stats", {
      headers: { authorization: `Bearer ${t.api_key}` }
    });
    const s = await r.json();
    if (s.total_evaluated > 0) {
      console.log(
        `${s.tenant_id.padEnd(10)} | mode=${s.mode} | evaluated=${s.total_evaluated} | would_block=${s.observe_would_blocks} | leaked_usd=$${s.observe_would_have_lost_usd.toFixed(2)}`
      );
    }
  }
})();
'
```

---

### Paso B: Plantilla de Cierre a las 48 Horas (DM o Email con sus Propios Números)

* **Subject (si es Email):** `[Product] 48h shadow-audit results: $[LEAKED_USD] in duplicate/raced upstream calls`

```text
Hey [Name],

Quick 48-hour readout from your OBSERVE key (`[PILOT_ID]`) on `[ROUTE_ID]`:

- Total generation calls evaluated: [TOTAL_EVALUATED] (0 blocked, 0ms stream impact)
- Concurrent HTTP/2 races / duplicate in-flight triggers caught: [OBSERVE_WOULD_BLOCKS]
- Estimated upstream API spend that would have been saved in 48h: $[LEAKED_USD] (~$[MONTHLY_PROJECTED_USD]/mo run-rate)

Right now Corklock is still in OBSERVE mode, so those [OBSERVE_WOULD_BLOCKS] colliding calls still hit your upstream provider.

If you want me to flip your tenant key `[PILOT_ID]` to ENFORCE today (zero code changes or redeploys on your side — I flip it hot on the dataplane in 1 second):

- Corklock Launch ($500/mo — up to 5M protected requests/mo, Atomic Ledger Lease + TokenBudgetGuard + IPv6 /64 pre-checkout shield): https://whop.com/checkout/plan_YoVZVK5Nk2OCC
- Corklock Growth ($1,500/mo — up to 25M requests/mo + Stripe Read-Only VIP vs $1 Dollar-Sybil tiering + dedicated Slack channel): https://whop.com/checkout/plan_z1ppKGCN01dun

Want me to flip `[PILOT_ID]` to ENFORCE once you grab Launch, or keep OBSERVE running through Day 7 first?
```

---

### Paso C: Activación Instantánea de `ENFORCE` Tras el Pago (`0` Cambios en el Cliente)

Apenas entre el pago en Stripe/Polar, cambia su llave de `OBSERVE` a `ENFORCE` en caliente sin que el cliente tenga que redesplegar su app en Vercel/Fly:

```bash
# 1. Cambio en caliente en memoria RAM (< 1 ms, 0 reinicios):
curl -fsSL -X POST \
  -H "Authorization: Bearer <PILOT_API_KEY>" \
  -H "Content-Type: application/json" \
  -d '{"mode":"ENFORCE"}' \
  https://aegis-l7-dataplane.fly.dev/v1/mode

# 2. Verificación inmediata:
curl -fsSL -H "Authorization: Bearer <PILOT_API_KEY>" https://aegis-l7-dataplane.fly.dev/v1/stats
```

*(Nota: Por la noche, fuera de horario pico, actualiza `"mode": "ENFORCE"` para ese `pilot_XX` en `.tenants.fly.local.json` para que persista ante futuros despliegues).*
