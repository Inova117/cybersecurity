import * as http2 from "node:http2";
import * as net from "node:net";
import * as tls from "node:tls";

const MAX_CONTROL_BYTES = 65_536;

class MultiplexedH2Pool {
  constructor() {
    this.sessions = new Map();
  }

  getOrConnect(origin) {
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

  postJson(baseUrl, path, apiKey, payload, timeoutMs, hops = 0) {
    if (typeof http2?.connect !== "function") {
      return this.fallbackFetch(baseUrl, path, apiKey, payload, timeoutMs);
    }

    return new Promise((resolve, reject) => {
      let settled = false;
      const urlObj = new URL(path, baseUrl);
      const origin = urlObj.origin;
      const bodyBuf = Buffer.from(JSON.stringify(payload), "utf8");

      let reqStream;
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
        const respHeaders = {};
        const chunks = [];

        reqStream.on("response", (hdrs) => {
          status = Number(hdrs[":status"] ?? 500);
          for (const [k, v] of Object.entries(hdrs)) {
            if (!k.startsWith(":") && v !== undefined) {
              respHeaders[k.toLowerCase()] = Array.isArray(v) ? v.join(", ") : String(v);
            }
          }
        });

        reqStream.on("data", (chunk) => {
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
            const parsed = raw ? JSON.parse(raw) : {};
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

  async fallbackFetch(baseUrl, path, apiKey, payload, timeoutMs) {
    const res = await fetch(new URL(path, baseUrl), {
      method: "POST",
      signal: AbortSignal.timeout(timeoutMs),
      headers: {
        "authorization": `Bearer ${apiKey}`,
        "content-type": "application/json",
      },
      body: JSON.stringify(payload),
    });
    const headers = {};
    res.headers.forEach((v, k) => {
      headers[k.toLowerCase()] = v;
    });
    const data = await res.json();
    return { status: res.status, headers, data };
  }
}

const globalH2Pool = new MultiplexedH2Pool();

function isValidIpv4(s) {
  const parts = s.split(".");
  if (parts.length !== 4) return false;
  for (const p of parts) {
    if (!/^\d{1,3}$/.test(p)) return false;
    const n = Number(p);
    if (n < 0 || n > 255) return false;
  }
  return true;
}

export function normalizeIpToSubnetKey(rawInput) {
  let ip = String(rawInput || "").trim();
  if (!ip) return null;

  if (ip.startsWith("[")) {
    const closeIdx = ip.indexOf("]");
    if (closeIdx === -1) return null;
    ip = ip.slice(1, closeIdx);
  }
  const zoneIdx = ip.indexOf("%");
  if (zoneIdx !== -1) {
    ip = ip.slice(0, zoneIdx);
  }

  const lower = ip.toLowerCase();
  if (lower.startsWith("::ffff:") && lower.includes(".")) {
    const v4Part = lower.slice(7);
    return isValidIpv4(v4Part) ? `v4:${v4Part}` : null;
  }

  if (!lower.includes(":")) {
    return isValidIpv4(lower) ? `v4:${lower}` : null;
  }
  if (lower.includes(".") && lower.split(":").length === 2) {
    const maybeV4 = lower.split(":")[0];
    return isValidIpv4(maybeV4) ? `v4:${maybeV4}` : null;
  }

  const doubleColonParts = lower.split("::");
  if (doubleColonParts.length > 2) return null;

  const left = doubleColonParts[0] ? doubleColonParts[0].split(":") : [];
  const right =
    doubleColonParts.length === 2 && doubleColonParts[1] ? doubleColonParts[1].split(":") : [];

  if (right.length > 0 && right[right.length - 1].includes(".")) {
    const v4 = right.pop();
    if (!isValidIpv4(v4)) return null;
    const octets = v4.split(".").map(Number);
    right.push(((octets[0] << 8) | octets[1]).toString(16));
    right.push(((octets[2] << 8) | octets[3]).toString(16));
  } else if (doubleColonParts.length === 1 && left.length > 0 && left[left.length - 1].includes(".")) {
    const v4 = left.pop();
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

  const padded = [];
  for (let i = 0; i < 4; i++) {
    const g = fullGroups[i];
    if (!/^[0-9a-f]{1,4}$/.test(g)) return null;
    padded.push(g.padStart(4, "0"));
  }
  for (let i = 4; i < 8; i++) {
    if (!/^[0-9a-f]{1,4}$/.test(fullGroups[i])) return null;
  }

  return `v6_64:${padded.join(":")}`;
}

export function resolvePreCheckoutActorId(req, opts) {
  const platformHeaders = [
    "x-nf-client-connection-ip",
    "x-vercel-forwarded-for",
    "fly-client-ip",
    "cf-connecting-ip",
  ];

  for (const hdr of platformHeaders) {
    const rawVal = req.headers.get(hdr);
    if (rawVal) {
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

async function inspectBodySafely(req, domain, maxInspectBytes) {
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
  const parts = [];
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

function scheduleBackground(ctx, task) {
  if (ctx && typeof ctx.waitUntil === "function") {
    ctx.waitUntil(task.catch(() => undefined));
    return;
  }
  if (typeof globalThis.waitUntil === "function") {
    globalThis.waitUntil(task.catch(() => undefined));
    return;
  }
  void task.catch(() => undefined);
}

export function withAegisGuard(options, handler) {
  const timeoutMs = options.timeoutMs ?? 15;
  const maxInspectBytes =
    options.maxInspectBytes ?? (options.domain === "AI_GEN" ? 262_144 : MAX_CONTROL_BYTES);
  const leaseTtlMs =
    options.leaseTtlMs ?? (options.domain === "AI_GEN" ? 90_000 : 3_000);

  return async function aegisGuardedHandler(req, ctx) {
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

    let verdict;

    try {
      const decideRes = await globalH2Pool.postJson(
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
    const enrichedCtx = Object.assign({}, ctx, { aegis: verdict });

    const fireSettle = (actualMicros, upstreamStatus) => {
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

    let res;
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

    if (isSseStream && res.body) {
      const upstreamReader = res.body.getReader();
      let settledOnce = false;
      const settleStreamOnce = (finalStatus) => {
        if (settledOnce) return;
        settledOnce = true;
        scheduleBackground(ctx, fireSettle(actualMicros, finalStatus));
      };

      const passThrough = new ReadableStream({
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
