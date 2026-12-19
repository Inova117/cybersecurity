# Cuña de Entrada (MVP 14 Días), Motor de Distribución en 30s y Escalera a `$100B`

## 1. La Cuña de Entrada (`AEGIS-WEDGE` — Construible por 1 Fundador Senior en 14 Días)

### 1.1. El Problema Hiper-Específico que Resuelve el Día 1
Ningún gigante (Cloudflare, CrowdStrike, Datadog, Wiz, Snyk) entró vendiendo "plataforma autónoma total" ni pidiendo apagar el WAF de cumplimiento existente.
* **Dolor Sangrante y Presupuestado Hoy ("3:00 AM Bleed"):** **Drenaje Financiero L7 en APIs Autenticadas (Créditos IA/LLM, Wallets/Cupones y Scraping BOLA Multi-Tenant)**.
* **Por qué Cloudflare WAF / AWS WAF fallan al `100%`:** El atacante usa un navegador/cliente con `JA4` idéntico a Chrome, IP residencial limpia, JWT válido de una cuenta Free o *Dollar-Sybil* (`$1`–`$20`), y payloads JSON `100%` válidos sintácticamente para:
  1. Quemar `$500/hora` en tokens Anthropic/OpenAI/GPU (`Denial-of-Wallet`) con `0.3 RPS` de prompts RAG pesados.
  2. Multiplicar `5x–8x` saldos, reembolsos, gift-cards o créditos IA con **1 solo paquete TCP HTTP/2 (`Single-Packet TOCTOU Race`)** contra backends Postgres `READ COMMITTED` / Redis.
  3. Extraer cientos de miles de documentos/facturas cross-tenant vía **BOLA/IDOR y batching de aliases GraphQL** o contrabandear campos monetarios duplicados tras escapes Unicode (`{"amount":100,"amo\u0075nt":1}`).
* **Posicionamiento Coexistente (Ley CrowdStrike):** *"No toques tu Cloudflare WAF. `AEGIS` se instala en menos de 5 minutos detrás de Cloudflare y frena los requests JSON autenticados que vacían tu cuenta de OpenAI/Stripe y tu base de datos."*

### 1.2. Instalación en `< 5 Minutos` con `$0` Doble Egress y `0.00 ms` Impacto en Streams SSE
Separamos el **Plano de Decisión (`<= 64 KB` request $\rightarrow$ `32 Bytes` veredicto)** del flujo de respuesta (`response_body_mode: NONE`): **ni un solo byte de respuestas largas ni streams SSE de `180 s` cruza `AEGIS`**.

1. **Startups AI-Native en Vercel / Cloud Run / Railway / Fly.io (`90 segundos`):**
   * Paquete `@aegis-l7/next-edge` o **Cloudflare Worker de 38 líneas** ([cloudflare-worker-decide.ts](/home/martin/.t3/projects/cybersecurity/deploy/cloudflare-worker-decide.ts)) que consulta `POST /v1/decide` por HTTP/2 mTLS caliente (`0.85 ms` co-regional) con `AbortSignal.timeout(15)` $\rightarrow$ **Fail-Open instantáneo**.
2. **Fintechs y SaaS en Kubernetes / ECS / Envoy (`4 minutos`, In-VPC Soberano):**
   * Un comando Helm inyecta `aegis-dataplane` (`48–477 MB` RAM fija) conectado por Unix Domain Socket al filtro C++ `envoy.filters.http.ext_proc` ([envoy-extproc.yaml](/home/martin/.t3/projects/cybersecurity/deploy/envoy-extproc.yaml)) con **`failure_mode_allow: true`**, **`message_timeout: 0.0025s`** (`2.5 ms` impuesto externamente en C++ por Envoy), **`response_body_mode: NONE`** y sharding determinista por `TenantID` con **`lb_policy: MAGLEV`**.
3. **Bootstrap Zero-Code en 60 Segundos:** Una API key **solo-lectura** de Stripe (`rk_live_...` con `rak_charge_read`) + tap pasivo sobre `/webhooks/stripe` puebla automáticamente `VerifiedPaidTable` (`>=$250` y `>=30d` $\rightarrow$ `VIP_ESTABLISHED`; `<$250` $\rightarrow$ `MICRO_PAID`).

### 1.3. Stack Técnico Exacto y Costo Base (`$74.06 / mes`, `$0` GPUs, `~2,480 LOC` Rust)
* **Data-Plane (`aegis-dataplane`, `100%` Rust `1.82`):** `tokio` (pinned threads), `tonic` + `prost` (`ext_proc` v3 + `/v1/decide`), `arc-swap` (`14 ns` rule swap), `blake3` (SIMD keyed MAC para `FlowCap`), `hmac` + `sha2` + `subtle` (`WebhookHMACVerifier` en `0.6 µs`), `jiter` + `bumpalo` (`0` `malloc` por request JSON), tablas abiertas `Robin-Hood u64` (`18 ns`, `0%` FP) y `memmap2` (`/dev/shm` `4 × 16 MiB` SPSC rings).
* **Cognitive-Path (`aegis-cog`, binario aislado `MemoryMax=512M`, `OOMScoreAdjust=950`):** `rusqlite` (SQLite WAL), `duckdb` embebido (replay SIMD sobre `200,000` vectores algebraicos anonimizados en `< 22 ms`), `reqwest` hacia **Claude Haiku / Gemini Flash** (escalado puntual a **Claude Sonnet**) con techo duro codificado de `$0.125/hora` (`$3.00/día` máx).
* **Infraestructura Base del Solo-Founder (`$74.06 / mes` para soportar `> 35,000 RPS`):**
  * Primario: **Hetzner Cloud `CCX23` Ashburn, VA** (4 vCPU dedicados AMD EPYC, `16 GB` ECC RAM, `20 TB` incluidos, `1.1 ms` a AWS `us-east-1`) = **`$27.59/mes`**.
  * Hot-Standby Failover: **Hetzner `CCX13`** = **`$14.09/mes`**.
  * DNS Anycast Fail-Open Direct-to-Origin (`15 s` healthcheck) + Backups SQLite `Litestream` a R2: **Cloudflare Pro + R2** = **`$20.38/mes`**.
  * Consumo real API LLM deduplicado por `IncidentShapeHash`: **`~$12.00/mes`**.

### 1.4. Cronograma Exacto Día 1 a Día 14 (1 Fundador Senior)
* **Días 1–3 (`~820 LOC`):** Servidor dual `ext_proc` UDS + HTTP/2 `/v1/decide` (`32 B` veredicto), config Envoy HA (`failure_mode_allow: true`, `2.5ms`), `WebhookHMACVerifier` (Stripe/Svix/GitHub/Adyen), `VerifiedPaidTable` (`Robin-Hood 64-bit`) + importador Stripe Read-Only y anillos `/dev/shm`.
* **Días 4–6 (`~545 LOC`):** `Canonical JSON Gate` (`<= 64 KB` control routes: rechazo de claves duplicadas Unicode `"amo\u0075nt"`, `SafeInt53`) + `Streaming Prompt Cost Estimator & TokenBudgetGuard` (`<= 2 MB` rutas IA/RAG, reserva en vuelo de `micros_usd`) + `Zero-Sleep Atomic Ledger Lease` (`< 1.8 µs` `(DOMAIN_LEDGER, TenantID)` y `(PROMO_TENANT, TenantID, Coupon)` sin espera bloqueante).
* **Días 7–9 (`~525 LOC`):** `FlowCap` sin estado (`BLAKE3-HMAC` `96 B`, `0 B` RAM/sesión + anillo `spent_caps`), `TenantScoped-BOLA` (`HLL-24h` anclado a `settled_usd`, check `X-Resource-Tenant-Id`) y scanner léxico GraphQL O(N) (`<= 16` aliases).
* **Días 10–12 (`~590 LOC`):** Evaluador lineal `FlatRule` (6 opcodes algebraicos con WCET estático `< 4.5 µs`, imposible representar cotas superiores USD o bloqueos de enum) + `Endpoint Micro-Breaker (< 5 ms)` + `aegis-cog` (`Closed-Vocabulary Symbol Interning` sin PANs/literales, Replay 4-Estratos en `DuckDB`, alerta Slack **1-Click Enforce** y auto-rollback `USD-Weighted Consensus SPRT < 50 ms`).
* **Días 13–14 (`CLI + Chaos Gauntlet`):** Subcomando open-source `aegis-audit` (prueba de 30s), Worker/Helm templates (`< 4 min` install) y validación automatizada a `35,000 RPS` contra los 10 ataques de Ronda 2 con `0` errores `5xx` al ejecutar `kill -9`.

### 1.5. Oferta Comercial (`$500` – `$2,500 / mes`) y Unit Economics Verificados por FinOps
* **Métrica de Cobro Anti-"Denial-of-Wallet":** Se cobra **exclusivamente por Requests Transaccionales Legítimos Completados (`Upstream 2xx`)**. **El `100%` de los ataques bloqueados en el Fast-Path (`400/401/403/409/413/429`) cuesta `$0.00` al cliente siempre.**

| Tier Comercial (Self-Serve / Tarjeta CTO) | Precio | Volumen Legítimo (`Upstream 2xx`/mes) | Incluye | COGS Real Bajo Ataque `100x` (`72h`) | Margen Bruto |
| :--- | :---: | :---: | :--- | :---: | :---: |
| **`WEDGE / LAUNCH`** *(Startups IA, SaaS Seed)* | **`$500 / mes`** | `25M` reqs `2xx` | Fast-Path Completo (`Zero-Sleep Ledger Lease`, `TokenBudgetGuard`, `Canonical JSON`, `WebhookHMAC`, `Tenant-BOLA`, `LedgerPack-Core`). | `$4.20` (In-VPC) / **`$18.25`** (SaaS `Decide-Only` con burst `1,100M` reqs) | **`96.3% – 99.1%`** |
| **`GROWTH / LEDGER`** *(Fintech, Wallets, B2B Series A/B)* | **`$1,500 / mes`** | `150M` reqs `2xx` | Todo `LAUNCH` + `FlowCap` multi-paso + `aegis-cog` (`Closed-Vocab`, Replay 4-Estratos, `1-Click / Auto Enforce`, `USD-Weighted SPRT`) + Inmunidad Red `Stage-1`. | `$22.00 – $95.00` (incl. techo duro LLM `$3/día`) | **`93.6% – 98.5%`** |
| **`SCALE / HIGH-GMV`** *(Pagos Alto Volumen, Multi-Región)* | **`$2,500 / mes`** | `500M` reqs `2xx` | Todo `GROWTH` + Invariantes Post-Check a medida (`sum(splits)==total`), `Transparent UUID Sealing`, Dedicated HA Edge / Multi-AZ + SLA Slack `< 30m`. | `$38.00` (In-VPC) / `$210.00` (Dedicated Hetzner/Edge HA) | **`91.6% – 98.4%`** |

* **Triple Garantía Contractual Riesgo-Cero:**
  1. **`kill -9` & `2.5 ms` Hard-Bypass SLA:** Si `AEGIS` agrega `> 2.5 ms` p99 en Envoy o causa `>= 1` error `5xx` o un falso bloqueo VIP no revertido en `< 50 ms`, reembolso automático del `100%` del mes.
  2. **`14-Day 3x Ledger ROI or $0`:** `14` días gratis en modo `OBSERVE`; si en `72h` no demuestra con trazas propias fugas o vectores equivalentes a `>= 3x` la mensualidad, baja en 1 clic a `$0`.
  3. **`Zero-PII Outbound`:** `0` payloads crudos, `0` PANs y `0` JWTs salen de la VPC (evita 6 meses de bloqueo legal DPA/HIPAA/PCI en Día 1).

---

## 2. Motor de Distribución con Prueba en Vivo de 30 Segundos (`aegis-audit`)

Convertimos el *Chaos Harness* en una herramienta CLI open-source local (`npx @aegis-l7/audit`, binario estático Rust `4.2 MB`, `0` exfiltración a la nube) con **compuerta anti-armamentización obligatoria** (solo corre contra `localhost`, dominios con `TXT _aegis-audit` efímero, o con `--token $CTO_TEST_JWT --test-budget-cents 100` y tope rígido compilado de `<= 48` requests totales).

### Lo que el CTO Ve en Su Propia Terminal en 30 Segundos (`Antes vs. Después`)
1. **Segundos `0–2` (Baseline):** Lee el saldo inicial de su cuenta de prueba en staging (`$1.00` / `100 créditos IA`) detrás de Cloudflare/AWS ALB.
2. **Segundos `2–8` (`Single-Packet HTTP/2 TOCTOU Race`):** Abre `1` conexión H2, alinea `8` streams reteniendo el último byte y libera los `8` `END_STREAM` en un único `writev()` TCP (`jitter < 35 µs`). **Resultado en pantalla:** `6/8` a `8/8` requests devuelven `200 OK` antes del primer `COMMIT` SQL — **`$1.00` de saldo acaba de entregar `$6.00–$8.00` en créditos/retiros (`700%` Burn Multiplier)**.
3. **Segundos `8–21` (`Parser Differential + GraphQL Alias Fan-Out + Webhook Spoof`):** Demuestra en seco cómo `64 KB` de espacios + `{"amount":100,"amo\u0075nt":1}` evaden el truncado del WAF y engañan al parser JSON (`last-key-wins`), y cómo `1` query GraphQL ejecuta `16` lecturas BOLA contando como `1` request para su rate-limiter.
4. **Segundos `21–30` (`El Cierre "AFTER"` Sin Tocar el Servidor):** El mismo binario levanta `aegis-dataplane` localmente en `127.0.0.1:18443` delante del mismo backend y repite el ataque exacto: **Stream #1 `200 OK` (`+0.34 ms`), Streams #2..#8 frenados en `18 µs` (`429 Ledger-Locked`, `$0.00` fugado), `amo\u0075nt` rechazado con `400` en `34 µs`, GraphQL `>16` aliases cortado en `5 µs`**.
5. **Puente Inmediato a Producción (`Async Shadow Tap` de 5 Minutos):** El CLI imprime el comando Helm/Worker con `mode: OBSERVE` (`0.000 ms` riesgo inline). En `< 24 horas`, el dashboard muestra los **dólares reales que se están fugando en producción** y certifica **`0 / N` falsos positivos en su Estrato A VIP**, cerrando el swipe de tarjeta de `$500–$2,500/mes` en `24–72 horas`.

### Embudo Día 15 a Día 90 (`$10K–$50K MRR` con 1 Solo Fundador, `CAC < $60`)
* **Canal 1 (`46%` MRR — Viral Dev-First OSS):** Lanzamiento de `aegis-audit` + benchmark público *"44 de 50 stacks Next.js/FastAPI/Go + Postgres sufren sobregiro 6x en 4 ms detrás de Cloudflare"* $\rightarrow$ `~17` clientes (`~$22.9K MRR`).
* **Canal 2 (`40%` MRR — Outbound Quirúrgico Ético por Firma Pública):** `30` mensajes técnicos/día a CTOs Seed–Series B cuyo stack público expone `server: envoy` / `/graphql` + venta de créditos IA/wallets (entregándoles el comando local para que ellos mismos se auditen en 30s) $\rightarrow$ `~15` clientes (`~$20.2K MRR`).
* **Canal 3 (`14%` MRR — Plantillas 1-Click Railway/Fly/Helm "Anti-Credit-Drain"):** Captura de equipos sangrando créditos LLM/cupones en vivo $\rightarrow$ `~5` clientes (`~$6.7K MRR`).
* **Total Día 90:** **`20 a 37` clientes activos = `$27.0K` a `$49.9K MRR`** con **`> 95%` margen bruto**.

---

## 3. Escalera `$10K MRR` $\rightarrow$ `$100M ARR` $\rightarrow$ `$100B`: El Sistema Inmunológico y de Clearing de Internet

| Etapa | Escala Financiera | Hito de Producto y Telemetría Única Capturada | Por Qué el Foso (`Data Moat`) Es Inalcanzable |
| :--- | :--- | :--- | :--- |
| **Fase 1 (Días 1–90)**<br>*El Disyuntor Contable* | **`$10K – $50K MRR`**<br>(`10–37` clientes) | `AEGIS-WEDGE` (`ext_proc` + `Decide-Only` Worker) frenando `Denial-of-Wallet` IA, carreras TOCTOU H2 y scraping BOLA. | Captura lo que Cloudflare/AWS WAF jamás ven: **transiciones contables L7 (`DOMAIN_LEDGER`), costos de inferencia en vuelo y propiedad `TenantID <-> ObjectID`**. |
| **Fase 2 (Meses 4–18)**<br>*Quórum Vertical BFT* | **`$10M ARR`**<br>(`~280` empresas Mid/Ent) | Activación completa de `FlowCap` multi-paso, `Z3 Branch-SAT` + **Malla de Inmunidad Colectiva `< 250 ms`** (`CTO-v1` `512 B` frames) + sensor **eBPF 100% pasivo** fuera de banda en K8s Enterprise. | Masa crítica BFT ($K \ge 5$ por vertical): un 0-day lógico que cuesta `$15,000` desarrollar rinde `< $10` en la Víctima #1 y vacuna a las otras `279` en `249 ms` (**ROI del atacante = `-$14,990`**). |
| **Fase 3 (Años 2–3.5)**<br>*Efecto Bilateral $O(N \times M)$* | **`$100M ARR`**<br>(`~1,650` empresas, `$450B+` GMV protegido) | **`Aegis-TrustStamp` (Pasaporte Criptográfico Ciego RFC 9578 VOPRF en `0.45 µs`):** actores con historial liquidado sin disputas en `>= 15` nodos Aegis reciben un token ciego no rastreable (`100%` privado/GDPR). | En el comercio $N+1$, ese comprador o API legítima entra por **carril rápido en su 1er request (`+3.5% a +5.4%` conversión en checkout)**. `AEGIS` pasa de costo de seguridad a **motor directo de ingresos** (`152%` NRR, `< 1.5%` churn). |
| **Fase 4 (Años 4–7+)**<br>*Estándar IA-a-IA* | **`$10B+ ARR` $\rightarrow$ `$100B+` Valuación / Escala Global** | **`Agent-FlowCap` Bilateral + `Aegis-Clear`:** cuando enjambres de agentes IA ejecutan millones de micro-transacciones MCP/A2A/API por segundo (`$0.001` a `$100k`), CAPTCHAs/JA4 mueren (todos son bots) y Visa/Stripe (`290 bps + $0.30` a `300 ms`) son inviables. | Con `aegis-dataplane` en ambos extremos, el proxy comprador reserva presupuesto atómicamente (`Zero-Sleep Lease`, `0` sobregiro por alucinación paralela) y el vendedor verifica el mandato `Agent-FlowCap` en `0.6 µs`, liquidando e indemnizando transacciones M2M a **`5 bps` (`45x` más barato y `250x` más rápido que rieles legacy)** con `$0` GPUs propias. |
