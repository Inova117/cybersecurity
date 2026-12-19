/**
 * `@aegis-l7/next-guard` — Production Next.js App Router & Fetch Handler Wrapper (`v0.1.1`)
 *
 * Hardened against Next.js, Serverless, and Actor-Spoofing failure modes:
 * 1. Never consumes `req.body` (`Body is unusable` immunity): checks `content-length` first (`> 64 KB`
 *    on `LEDGER`/`PROMO` short-circuits with `413` in 0 allocations) and inspects via `req.clone()`.
 * 2. Persistent Multiplexed `node:http2` Keep-Alive Pool (`TCP_NODELAY`, dual-stack IPv6/IPv4) to
 *    `aegis-server`, with automatic `fetch` fallback on pure Edge Workers.
 * 3. Hard Fail-Open (`timeoutMs`, default `15 ms`): if `aegis-server` is killed (`kill -9`), unreachable,
 *    or misconfigured (`401/502`), executes the route handler normally with `0` `5xx` errors.
 * 4. SSE Stream & `waitUntil` Aware Settlement: holds `in_flight` lock for the full duration of
 *    `text/event-stream` (`streamText` / OpenAI SSE) releasing on EOF or client `cancel()`.
 * 5. Spoof-Proof Actor Resolution:
 *    - `resolvePreCheckoutActorId`: reads platform-verified headers (`x-nf-client-connection-ip`,
 *      `x-vercel-forwarded-for`, `fly-client-ip`, `cf-connecting-ip`) BEFORE `x-forwarded-for`,
 *      truncates IPv6 to its `/64` prefix, and NEVER concatenates unsigned client cookies.
 *    - Post-payment routes returning `null | undefined | ""` from `resolveActorId` reject with `401`
 *      immediately (never collapsing unauthenticated callers onto a shared `"missing_order"` lock).
 */

import * as http2 from "node:http2";
import * as net from "node:net";
import * as tls from "node:tls";

export type AegisDomain = "LEDGER" | "PROMO" | "AI_GEN";
export type AegisTier = "ANON" | "MICRO_PAID" | "VIP";
export type AegisMode = "OBSERVE" | "ENFORCE";

export interface DecideVerdict {
  allow: boolean;
  mode: AegisMode;
  verdict_code: string;
  tier: AegisTier;
  lease_token: number;
  latency_us: number;
  fail_open?: boolean;
}

export interface AegisRouteContext {
  waitUntil?: (promise: Promise<unknown>) => void;
  aegis?: DecideVerdict;
  [key: string]: unknown;
}

export type NextRouteHandler<TReq extends Request = Request> = (
  req: TReq,
  ctx?: AegisRouteContext
) => Response | Promise<Response>;

export interface PreCheckoutIpOptions {
  /**
   * Only set `>= 1` if running behind your own reverse proxy (ALB/Nginx) without Netlify/Vercel/Fly/CF headers.
   * Reads `ips[ips.length - trustedProxyHops]` from `x-forwarded-for` (never `ips[0]`, which is client-spoofable).
   * Default: `0` (raw `x-forwarded-for` ignored to prevent `curl -H "X-Forwarded-For: ..."` spoofing).
   */
  trustedProxyHops?: number;
}

export interface AegisGuardOptions<TReq extends Request = Request> {
  /** Base URL of `aegis-server`, e.g. `http://aegis-l7-dataplane.internal:8080` or `https://aegis-l7-dataplane.fly.dev` */
  aegisUrl: string;
  /** Tenant Bearer API key (`aegis_live_...`) */
  apiKey: string;
  /** Logical route identifier for telemetry & fingerprinting, e.g. `/api/generate/kling-video` */
  routeId: string;
  /** Serialization & hygiene domain (`LEDGER` | `PROMO` | `AI_GEN`) */
  domain: AegisDomain;
  /**
   * Extracts the server-verified `user_id` / signed `order_id` (or `resolvePreCheckoutActorId(req)` on ANON routes).
   * Returning `null`, `undefined`, or `""` immediately rejects with `HTTP 401` (prevents shared fallback Auto-DoS).
   */
  resolveActorId: (req: TReq) => string | null | undefined | Promise<string | null | undefined>;
  /** Optional server-verified Stripe `cus_...` extractor (NEVER read from raw unverified client headers!) */
  resolveStripeCustomerId?: (req: TReq) => string | undefined | Promise<string | undefined>;
  /** Pessimistic cost reservation in micro-USD (`$1.00 = 1_000_000`, `$0.05 = 50_000`) */
  estimatedMicrosUsd: number | ((req: TReq) => number | Promise<number>);
  /** Optional explicit lease TTL (`3_000` ms default for `LEDGER`/`PROMO`, `90_000` ms for `AI_GEN`) */
  leaseTtlMs?: number;
  /** Hard Fail-Open ceiling in milliseconds (default: `15` ms intra-region) */
  timeoutMs?: number;
  /** Max request bytes cloned for JSON canonical inspection (default `65_536` LEDGER, `262_144` AI_GEN) */
  maxInspectBytes?: number;
  /** Force SSE stream lifecycle tracking even if `content-type` is custom */
  streaming?: boolean;
  /** Optional post-execution hook to reconcile exact upstream spend */
  resolveActualMicrosUsd?: (res: Response, estimated: number) => number;
  /** Optional telemetry hook fired whenever Fail-Open bypass activates */
  onFailOpen?: (reason: unknown, routeId: string) => void;
}

const MAX_CONTROL_BYTES = 65_536;

// ============================================================================
// PERSISTENT MULTIPLEXED `node:http2` CLIENT SESSION POOL
// ============================================================================

class MultiplexedH2Pool {
  private sessions = new Map<string, http2.ClientHttp2Session>();

  private getOrConnect(origin: string): http2.ClientHttp2Session {
    const existing = this.sessions.get(origin);
    if (existing && !existing.closed && !existing.destroyed) {
      return existing;
    }
    const session = http2.connect(origin, {
      createConnection: (authority) => {
        const isHttps = authority.protocol === "https:";
        const port = Number(authority.port || (isHttps ? 443 : 80));
        const host = authority.hostname.replace(/^\[|\]$/g, "");
        const rawSock = isHttps
          ? tls.connect({ host, port, servername: host, ALPNProtocols: ["h2"] })
          : net.connect({ host, port, family: 0 });
        rawSock.setNoDelay(true);
        return rawSock;
      },
    });
    const cleanup = () => {
      if (this.sessions.get(origin) === session) {
        this.sessions.delete(origin);
      }
    };
    session.on("error", cleanup);
    session.on("close", cleanup);
    session.on("goaway", cleanup);
    session.unref?.();
    this.sessions.set(origin, session);
    return session;
  }

  public postJson<TResp>(
    baseUrl: string,
    path: string,
    apiKey: string,
    payload: unknown,
    timeoutMs: number,
    hops = 0
  ): Promise<{ status: number; headers: Record<string, string>; data: TResp }> {
    if (typeof http2?.connect !== "function") {
      return this.fallbackFetch<TResp>(baseUrl, path, apiKey, payload, timeoutMs);
    }

    return new Promise((resolve, reject) => {
      let settled = false;
      const urlObj = new URL(path, baseUrl);
      const origin = urlObj.origin;
      const bodyBuf = Buffer.from(JSON.stringify(payload), "utf8");

      let reqStream: http2.ClientHttp2Stream | undefined;
      const timer = setTimeout(() => {
        if (!settled) {
          settled = true;
          try {
            reqStream?.close(http2.constants.NGHTTP2_CANCEL);
          } catch {
            // ignore
          }
          reject(new Error(`AEGIS_TIMEOUT_${timeoutMs}MS`));
        }
      }, timeoutMs);
      timer.unref?.();

      try {
        const session = this.getOrConnect(origin);
        reqStream = session.request({
          ":method": "POST",
          ":path": urlObj.pathname + urlObj.search,
          "authorization": `Bearer ${apiKey}`,
          "content-type": "application/json",
          "content-length": String(bodyBuf.byteLength),
        });

        let status = 500;
        const respHeaders: Record<string, string> = {};
        const chunks: Buffer[] = [];

        reqStream.on("response", (hdrs) => {
          status = Number(hdrs[":status"] ?? 500);
          for (const [k, v] of Object.entries(hdrs)) {
            if (!k.startsWith(":") && v !== undefined) {
              respHeaders[k.toLowerCase()] = Array.isArray(v) ? v.join(", ") : String(v);
            }
          }
        });

        reqStream.on("data", (chunk: Buffer) => {
          chunks.push(Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk));
        });

        reqStream.on("end", () => {
          if (settled) return;
          settled = true;
          clearTimeout(timer);

          if (status === 307 && respHeaders["fly-replay"] && hops === 0) {
            reject(new Error(`AEGIS_FLY_REPLAY_${respHeaders["fly-replay"]}`));
            return;
          }

          try {
            const raw = Buffer.concat(chunks).toString("utf8");
            const parsed = (raw ? JSON.parse(raw) : {}) as TResp;
            resolve({ status, headers: respHeaders, data: parsed });
          } catch (parseErr) {
            reject(parseErr);
          }
        });

        reqStream.on("error", (err) => {
          if (settled) return;
          settled = true;
          clearTimeout(timer);
          reject(err);
        });

        reqStream.end(bodyBuf);
      } catch (err) {
        if (!settled) {
          settled = true;
          clearTimeout(timer);
          reject(err);
        }
      }
    });
  }

  private async fallbackFetch<TResp>(
    baseUrl: string,
    path: string,
    apiKey: string,
    payload: unknown,
    timeoutMs: number
  ): Promise<{ status: number; headers: Record<string, string>; data: TResp }> {
    const res = await fetch(new URL(path, baseUrl), {
      method: "POST",
      signal: AbortSignal.timeout(timeoutMs),
      headers: {
        "authorization": `Bearer ${apiKey}`,
        "content-type": "application/json",
      },
      body: JSON.stringify(payload),
    });
    const headers: Record<string, string> = {};
    res.headers.forEach((v, k) => {
      headers[k.toLowerCase()] = v;
    });
    const data = (await res.json()) as TResp;
    return { status: res.status, headers, data };
  }
}

const globalH2Pool = new MultiplexedH2Pool();

// ============================================================================
// SPOOF-PROOF IP EXTRACTION & IPv6 `/64` SUBNET NORMALIZATION
// ============================================================================

/**
 * Normalizes an IPv4 or IPv6 literal into a quota-safe actor key:
 * - Unwraps IPv4-mapped IPv6 (`::ffff:203.0.113.9` -> `v4:203.0.113.9`)
 * - Expands compressed IPv6 (`::`) to full 16-bit groups and truncates strictly to `/64`
 *   (first 4 hextets, e.g. `v6_64:2600:1f18:0400:a100`), neutralizing $2^{64}$ host rotation.
 */
export function normalizeIpToSubnetKey(rawInput: string): string | null {
  let ip = rawInput.trim();
  if (!ip) return null;

  // Strip `[ipv6]:port` brackets and `%zone` suffixes
  if (ip.startsWith("[")) {
    const closeIdx = ip.indexOf("]");
    if (closeIdx === -1) return null;
    ip = ip.slice(1, closeIdx);
  }
  const zoneIdx = ip.indexOf("%");
  if (zoneIdx !== -1) {
    ip = ip.slice(0, zoneIdx);
  }

  // Unwrap IPv4-mapped IPv6 (`::ffff:1.2.3.4`)
  const lower = ip.toLowerCase();
  if (lower.startsWith("::ffff:") && lower.includes(".")) {
    const v4Part = lower.slice(7);
    return isValidIpv4(v4Part) ? `v4:${v4Part}` : null;
  }

  // IPv4 (`1.2.3.4` or `1.2.3.4:port`)
  if (!lower.includes(":")) {
    return isValidIpv4(lower) ? `v4:${lower}` : null;
  }
  if (lower.includes(".") && lower.split(":").length === 2) {
    const maybeV4 = lower.split(":")[0];
    return isValidIpv4(maybeV4) ? `v4:${maybeV4}` : null;
  }

  // IPv6: expand `::` zero-compression into 8 canonical 16-bit hextets, then take `/64` (first 4)
  const doubleColonParts = lower.split("::");
  if (doubleColonParts.length > 2) return null;

  const left = doubleColonParts[0] ? doubleColonParts[0].split(":") : [];
  const right =
    doubleColonParts.length === 2 && doubleColonParts[1] ? doubleColonParts[1].split(":") : [];

  // Handle embedded trailing IPv4 in IPv6 (e.g. `64:ff9b::192.0.2.33`)
  if (right.length > 0 && right[right.length - 1].includes(".")) {
    const v4 = right.pop()!;
    if (!isValidIpv4(v4)) return null;
    const octets = v4.split(".").map(Number);
    right.push(((octets[0] << 8) | octets[1]).toString(16));
    right.push(((octets[2] << 8) | octets[3]).toString(16));
  } else if (doubleColonParts.length === 1 && left.length > 0 && left[left.length - 1].includes(".")) {
    const v4 = left.pop()!;
    if (!isValidIpv4(v4)) return null;
    const octets = v4.split(".").map(Number);
    left.push(((octets[0] << 8) | octets[1]).toString(16));
    left.push(((octets[2] << 8) | octets[3]).toString(16));
  }

  const missing = 8 - (left.length + right.length);
  if ((doubleColonParts.length === 1 && missing !== 0) || missing < 0) {
    return null;
  }

  const fullGroups = [
    ...left,
    ...Array.from({ length: doubleColonParts.length === 2 ? missing : 0 }, () => "0"),
    ...right,
  ];
  if (fullGroups.length !== 8) return null;

  const padded: string[] = [];
  for (let i = 0; i < 4; i++) {
    const g = fullGroups[i];
    if (!/^[0-9a-f]{1,4}$/.test(g)) return null;
    padded.push(g.padStart(4, "0"));
  }
  // Validate remaining 4 groups so malformed strings cannot slip through
  for (let i = 4; i < 8; i++) {
    if (!/^[0-9a-f]{1,4}$/.test(fullGroups[i])) return null;
  }

  return `v6_64:${padded.join(":")}`;
}

function isValidIpv4(s: string): boolean {
  const parts = s.split(".");
  if (parts.length !== 4) return false;
  for (const p of parts) {
    if (!/^\d{1,3}$/.test(p)) return false;
    const n = Number(p);
    if (n < 0 || n > 255) return false;
  }
  return true;
}

/**
 * Spoof-proof `actor_id` resolver for anonymous pre-checkout preview routes (`flux-pro`):
 * 1. Prioritizes platform-injected headers (`x-nf-client-connection-ip`, `x-vercel-forwarded-for`,
 *    `fly-client-ip`, `cf-connecting-ip`) BEFORE `x-forwarded-for`.
 * 2. Truncates IPv6 addresses to `/64` (`v6_64:xxxx:xxxx:xxxx:xxxx`).
 * 3. NEVER concatenates unsigned client cookies (eliminating `Cookie: vid=1..9999` quota multiplication).
 */
export function resolvePreCheckoutActorId(req: Request, opts?: PreCheckoutIpOptions): string | null {
  const platformHeaders = [
    "x-nf-client-connection-ip",
    "x-vercel-forwarded-for",
    "fly-client-ip",
    "cf-connecting-ip",
  ];

  for (const hdr of platformHeaders) {
    const rawVal = req.headers.get(hdr);
    if (rawVal) {
      // Take the rightmost entry if platform header contains comma-separated chain
      const parts = rawVal.split(",").map((s) => s.trim()).filter(Boolean);
      const candidate = parts[parts.length - 1];
      if (candidate) {
        const normalized = normalizeIpToSubnetKey(candidate);
        if (normalized) return `pre_${normalized}`;
      }
    }
  }

  const hops = opts?.trustedProxyHops ?? 0;
  if (hops >= 1) {
    const xff = req.headers.get("x-forwarded-for");
    if (xff) {
      const parts = xff.split(",").map((s) => s.trim()).filter(Boolean);
      const idx = Math.max(0, parts.length - hops);
      const normalized = normalizeIpToSubnetKey(parts[idx] ?? "");
      if (normalized) return `pre_${normalized}`;
    }
  }

  return null;
}

// ============================================================================
// NON-DESTRUCTIVE BODY CLONE & OVERSIZE GUARD (`0` `Body is unusable` ERRORS)
// ============================================================================

async function inspectBodySafely(
  req: Request,
  domain: AegisDomain,
  maxInspectBytes: number
): Promise<{ reject413: boolean; rawBodyB64?: string }> {
  if (req.method === "GET" || req.method === "HEAD") {
    return { reject413: false };
  }
  const isStrictControl = domain === "LEDGER" || domain === "PROMO";
  if (!isStrictControl && maxInspectBytes <= 0) {
    return { reject413: false };
  }
  const clHeader = req.headers.get("content-length");
  if (clHeader !== null) {
    const contentLength = Number(clHeader);
    if (Number.isFinite(contentLength)) {
      if (isStrictControl && contentLength > MAX_CONTROL_BYTES) {
        return { reject413: true };
      }
      if (!isStrictControl && contentLength > maxInspectBytes) {
        return { reject413: false };
      }
    }
  }

  const cloned = req.clone();
  if (!cloned.body) {
    return { reject413: false };
  }

  const reader = cloned.body.getReader();
  const limit = isStrictControl ? MAX_CONTROL_BYTES : maxInspectBytes;
  const parts: Uint8Array[] = [];
  let total = 0;

  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      if (value) {
        total += value.byteLength;
        if (total > limit) {
          await reader.cancel().catch(() => undefined);
          return isStrictControl ? { reject413: true } : { reject413: false };
        }
        parts.push(value);
      }
    }
  } finally {
    reader.releaseLock();
  }

  if (total === 0) {
    return { reject413: false };
  }
  const merged = Buffer.concat(parts.map((u) => Buffer.from(u.buffer, u.byteOffset, u.byteLength)));
  return {
    reject413: false,
    rawBodyB64: merged.toString("base64"),
  };
}

function scheduleBackground(ctx: AegisRouteContext | undefined, task: Promise<unknown>): void {
  if (ctx && typeof ctx.waitUntil === "function") {
    ctx.waitUntil(task.catch(() => undefined));
    return;
  }
  const globalWaitUntil = (globalThis as Record<string, unknown>).waitUntil;
  if (typeof globalWaitUntil === "function") {
    (globalWaitUntil as (p: Promise<unknown>) => void)(task.catch(() => undefined));
    return;
  }
  void task.catch(() => undefined);
}

// ============================================================================
// MAIN ROUTE WRAPPER: `withAegisGuard`
// ============================================================================

export function withAegisGuard<TReq extends Request = Request>(
  options: AegisGuardOptions<TReq>,
  handler: NextRouteHandler<TReq>
): NextRouteHandler<TReq> {
  const timeoutMs = options.timeoutMs ?? 15;
  const maxInspectBytes =
    options.maxInspectBytes ?? (options.domain === "AI_GEN" ? 262_144 : MAX_CONTROL_BYTES);
  const leaseTtlMs =
    options.leaseTtlMs ?? (options.domain === "AI_GEN" ? 90_000 : 3_000);

  return async function aegisGuardedHandler(req: TReq, ctx?: AegisRouteContext): Promise<Response> {
    // 1. Resolve verified actor identity BEFORE body/upstream work (rejects null/empty with 401 — zero shared lock Auto-DoS!)
    const rawActorId = await options.resolveActorId(req);
    const actorId = typeof rawActorId === "string" ? rawActorId.trim() : "";
    if (!actorId) {
      return new Response(
        JSON.stringify({
          error: "UNAUTHENTICATED_ACTOR_401",
          message: "Verified actor or platform client IP required",
        }),
        {
          status: 401,
          headers: { "content-type": "application/json" },
        }
      );
    }

    // 2. Pre-check `content-length` & safely clone body without touching `req.body`
    const inspected = await inspectBodySafely(req, options.domain, maxInspectBytes);
    if (inspected.reject413) {
      return new Response(
        JSON.stringify({
          error: "CANONICAL_PAYLOAD_TOO_LARGE_413",
          message: "Control payload exceeds 64 KB canonical inspection limit",
        }),
        {
          status: 413,
          headers: { "content-type": "application/json" },
        }
      );
    }

    const stripeCustomerId = options.resolveStripeCustomerId
      ? await options.resolveStripeCustomerId(req)
      : undefined;
    const estimatedMicros =
      typeof options.estimatedMicrosUsd === "function"
        ? await options.estimatedMicrosUsd(req)
        : options.estimatedMicrosUsd;

    const idempotencyKey = req.headers.get("idempotency-key") ?? undefined;
    const promoCode = req.headers.get("x-promo-code") ?? undefined;

    let verdict: DecideVerdict | undefined;

    // 3. Fast-Path `/v1/decide` over persistent multiplexed HTTP/2 with hard Fail-Open guarantee
    try {
      const decideRes = await globalH2Pool.postJson<DecideVerdict>(
        options.aegisUrl,
        "/v1/decide",
        options.apiKey,
        {
          route_id: options.routeId,
          actor_id: actorId,
          stripe_customer_id: stripeCustomerId,
          idempotency_key: idempotencyKey,
          promo_code: promoCode,
          domain: options.domain,
          estimated_micros_usd: estimatedMicros,
          lease_ttl_ms: leaseTtlMs,
          raw_body_b64: inspected.rawBodyB64,
        },
        timeoutMs
      );

      if (!decideRes.data || typeof decideRes.data.allow !== "boolean") {
        throw new Error(`AEGIS_INVALID_DECIDE_RESPONSE_HTTP_${decideRes.status}`);
      }

      verdict = decideRes.data;

      if (!verdict.allow) {
        return new Response(
          JSON.stringify({
            error: verdict.verdict_code,
            tier: verdict.tier,
            latency_us: verdict.latency_us,
          }),
          {
            status: decideRes.status >= 400 ? decideRes.status : 429,
            headers: {
              "content-type": "application/json",
              "retry-after": "1",
              "x-aegis-verdict": verdict.verdict_code,
              "x-aegis-latency-us": String(verdict.latency_us),
            },
          }
        );
      }
    } catch (err) {
      options.onFailOpen?.(err, options.routeId);
      verdict = {
        allow: true,
        mode: "ENFORCE",
        verdict_code: "FAIL_OPEN_BYPASS",
        tier: "ANON",
        lease_token: 0,
        latency_us: 0,
        fail_open: true,
      };
    }

    const leaseToken = verdict.lease_token;
    const enrichedCtx: AegisRouteContext = Object.assign({}, ctx, { aegis: verdict });

    const fireSettle = (actualMicros: number, upstreamStatus: number): Promise<unknown> => {
      if (!leaseToken || leaseToken === 0) {
        return Promise.resolve();
      }
      return globalH2Pool.postJson(
        options.aegisUrl,
        "/v1/settle",
        options.apiKey,
        {
          actor_id: actorId,
          promo_code: promoCode,
          domain: options.domain,
          lease_token: leaseToken,
          actual_micros_usd: actualMicros,
          upstream_status: upstreamStatus,
        },
        Math.max(timeoutMs * 4, 150)
      );
    };

    // 4. Execute Customer's Route Handler (`req.body` is still 100% unread and pristine!)
    let res: Response;
    try {
      res = await handler(req, enrichedCtx);
    } catch (handlerErr) {
      scheduleBackground(ctx, fireSettle(0, 500));
      throw handlerErr;
    }

    const actualMicros = options.resolveActualMicrosUsd
      ? options.resolveActualMicrosUsd(res, estimatedMicros)
      : Number(res.headers.get("x-aegis-actual-micros-usd") ?? estimatedMicros);

    const contentType = res.headers.get("content-type") ?? "";
    const isSseStream =
      (options.streaming === true || contentType.includes("text/event-stream")) && res.body !== null;

    // 5A. SSE Streaming (`streamText` / OpenAI): Hold `in_flight` lock until stream EOF or client cancel!
    if (isSseStream && res.body) {
      const upstreamReader = res.body.getReader();
      let settledOnce = false;
      const settleStreamOnce = (finalStatus: number) => {
        if (settledOnce) return;
        settledOnce = true;
        scheduleBackground(ctx, fireSettle(actualMicros, finalStatus));
      };

      const passThrough = new ReadableStream<Uint8Array>({
        async pull(controller) {
          try {
            const { done, value } = await upstreamReader.read();
            if (done) {
              settleStreamOnce(res.status);
              controller.close();
              return;
            }
            if (value) {
              controller.enqueue(value);
            }
          } catch (streamErr) {
            settleStreamOnce(500);
            controller.error(streamErr);
          }
        },
        async cancel(reason) {
          settleStreamOnce(res.status);
          await upstreamReader.cancel(reason).catch(() => undefined);
        },
      });

      const outHeaders = new Headers(res.headers);
      outHeaders.set("x-aegis-verdict", verdict.verdict_code);
      return new Response(passThrough, {
        status: res.status,
        statusText: res.statusText,
        headers: outHeaders,
      });
    }

    // 5B. Standard Request (`fal.subscribe` / `kling-video` / JSON checkout): Non-blocking `waitUntil` settle.
    // Mutate headers in-place when possible so `NextResponse` instances (`res.cookies`) remain 100% intact!
    scheduleBackground(ctx, fireSettle(actualMicros, res.status));

    try {
      res.headers.set("x-aegis-verdict", verdict.verdict_code);
      if (verdict.fail_open) {
        res.headers.set("x-aegis-fail-open", "1");
      }
      return res;
    } catch {
      const outHeaders = new Headers(res.headers);
      outHeaders.set("x-aegis-verdict", verdict.verdict_code);
      if (verdict.fail_open) {
        outHeaders.set("x-aegis-fail-open", "1");
      }
      return new Response(res.body, {
        status: res.status,
        statusText: res.statusText,
        headers: outHeaders,
      });
    }
  };
}
