# Corklock — Brand System & Positioning Kit

> **Dominios Objetivo (Verificados Libres en RDAP):** `corklock.com` (corporativo / landing) + `corklock.dev` (docs / playground / data-plane)
> **Tienda Whop:** `https://whop.com/corklock` (migrada desde `biz_rRED8BHNpW2fo6`)
> **Categoría:** *L7 Decide-Only Circuit Breaker for AI & Credit APIs*

---

## 1. Narrativa de Marca (Del Día 1 a Escala Global)

* **Por qué "Corklock":**
  El ataque más devastador y silencioso contra apps de IA con sistema de créditos usa `socket.cork()` / `uncork()` en HTTP/2 para empaquetar 8 *frames* `END_STREAM` dentro de un único segmento TCP y vaciar saldos bajo Postgres `READ COMMITTED`. **Corklock** es el candado atómico en RAM (`7 µs`) que neutraliza el *cork* en el milisegundo cero — sin tocar jamás los *response bodies*, sin proxear streams SSE de 180s y con un *Fail-Open* duro de `15 ms`.
* **Tagline Principal (Hero / Show HN / X Bio):**
  > **Stop HTTP/2 credit drains in 7 microseconds.**
* **Subtítulo Técnico:**
  > *The zero-egress Rust L7 circuit breaker that locks in-flight AI generations & credit ledgers — with a hard 15ms fail-open.*
* **Tono de Voz:**
  Ingeniero de sistemas a ingeniero de sistemas (estilo Cloudflare / Tailscale / Fly.io). Cero humo "AI-powered cybersecurity". Siempre números medidos (`7 µs p50`, `0.39 ms p99`, `$0` doble egress, `15 ms` fail-open, `#![forbid(unsafe_code)]`).

---

## 2. Identidad Visual y Paleta Industrial

| Token | Hex | Uso |
| :--- | :--- | :--- |
| **Void Canvas** | `#090B0E` | Fondo principal (landing, playground, OG cards) |
| **Slate Surface** | `#11151B` | Tarjetas, bloques de código y paneles de telemetría |
| **Hairline Border** | `#1F2630` | Bordes sutiles de 1px |
| **Atomic Emerald** | `#10B981` | Tráfico autorizado (`ALLOW_OK`), candado sano, CTA principal |
| **Observe Amber** | `#F59E0B` | Modo `OBSERVE` (auditoría silenciosa sin bloqueos) |
| **Drain Crimson** | `#EF4444` | Ráfagas concurrentes bloqueadas (`429 LEDGER_LOCKED`) y dólares fugados |
| **Primary Ink** | `#F8FAFC` | Títulos y métricas clave |
| **Muted Ink** | `#94A3B8` | Subtítulos, metadatos y etiquetas |

* **Tipografía:** `Inter` / `Geist` (UI y titulares) + `JetBrains Mono` (microsegundos, códigos HTTP, comandos `curl`).
* **Assets Vectoriales Generados:**
  - Icono / Avatar (`512x512`): [`brand/corklock-icon.svg`](./corklock-icon.svg)
  - Wordmark Horizontal (`1200x320`): [`brand/corklock-logo.svg`](./corklock-logo.svg)
  - Avatar PNG para Whop / X / GitHub: [`brand/corklock-avatar.png`](./corklock-avatar.png)

---

## 3. Arquitectura de Subdominios (Cuando Registres `corklock.dev` / `corklock.com`)

| Subdominio | Destino Fly.io / Web | Propósito |
| :--- | :--- | :--- |
| `corklock.dev` / `corklock.com` | `aegis-l7-playground` (Fly `iad`) | Landing + Playground interactivo en vivo + `/source/corklock-guard.ts` |
| `api.corklock.dev` | `aegis-l7-dataplane` (Fly `iad`, `h2_backend = true`) | Endpoint `POST /v1/decide`, `POST /v1/settle`, `GET /v1/stats` |
| `github.com/Inova117/corklock` | Repo público OSS (renombrar cuando conectes dominio) | Código fuente Rust + SDK Next.js 1-archivo + script `node:http2` |

---

## 4. Planes Comerciales Oficiales (Whop)

| Plan | Precio | Incluye | Link de Checkout Activo |
| :--- | :---: | :--- | :--- |
| **Shadow Audit (`OBSERVE`)** | **Gratis (7 días)** | `0` bloqueos, auditoría en vivo de carreras HTTP/2 y dólares fugados en `/v1/stats`, *fail-open* duro `< 15 ms`. | Llaves pre-cargadas `pilot_01`..`pilot_15` |
| **Corklock Launch** | **$500 / mes** | Hasta `5M` requests protegidos/mes, Zero-Sleep Atomic Ledger Lease, `TokenBudgetGuard` con reembolso automático en `5xx`, escudo `ANON` IPv6 `/64`, soporte SSE `streamText`. | `https://whop.com/checkout/plan_YoVZVK5Nk2OCC` |
| **Corklock Growth** | **$1,500 / mes** | Hasta `25M` requests/mes, todo lo de Launch + clasificación Stripe Read-Only (`VIP` vs *Dollar-Sybil* `$1`), Canonical JSON Unicode Gate, afinidad multi-región (`iad`/`fra`) y canal Slack directo. | `https://whop.com/checkout/plan_z1ppKGCN01dun` |

---

## 5. Bios Listas para X, GitHub y Whop

* **X / Twitter Bio (`@corklock` o `@corklockdev`):**
  > 7µs Rust L7 circuit breaker for AI & credit APIs. Stop HTTP/2 single-packet credit drains without holding Postgres locks or proxying SSE streams. Hard 15ms fail-open.
* **GitHub Repo Description:**
  > 7µs Decide-Only Rust L7 circuit breaker & zero-dependency Next.js guard that stops HTTP/2 single-packet credit drains and AI API spend leaks with a hard 15ms fail-open.
