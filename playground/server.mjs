/**
 * AEGIS-L7 Public Concurrency Sandbox (`playground/server.mjs`)
 *
 * - Per-tab ephemeral `sandbox_id` isolation (`10m` TTL, `10,000` max LRU sessions).
 * - Real HTTP/2 (`node:http2`) simulated AI credits endpoint wrapped with `withAegisGuard`
 *   connected to the Rust `aegis-server` binary over Fly `.internal:8080`.
 * - Built-in auditable source endpoints (`/source/aegis-audit-h2.mjs`, `/source/next-guard.ts`)
 *   + durable `OBSERVE` API-key lead capture (`/api/leads` -> `/data/leads.jsonl`).
 */

import * as http from "node:http";
import * as http2 from "node:http2";
import * as fs from "node:fs";
import * as path from "node:path";
import * as crypto from "node:crypto";
import { fileURLToPath } from "node:url";
import { withAegisGuard } from "../packages/next-guard/dist/index.mjs";
import { verifyCoalescedH2Concurrency } from "../scripts/aegis-audit-h2.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const INDEX_HTML_PATH = path.join(__dirname, "public", "index.html");
const AUDIT_SCRIPT_PATH = path.resolve(__dirname, "..", "scripts", "aegis-audit-h2.mjs");
const NEXT_GUARD_TS_PATH = path.resolve(__dirname, "..", "packages", "next-guard", "src", "index.ts");

const SANDBOX_TTL_MS = 10 * 60_000;
const MAX_SANDBOX_SESSIONS = 10_000;
const MAX_LEAD_BODY_BYTES = 2_048;
const LEAD_RATE_WINDOW_MS = 60 * 60_000; // 1 hour
const LEAD_MAX_PER_IP_PER_HOUR = 3;
const MAX_TRACKED_LEAD_IPS = 20_000;

function sanitizeField(val, maxLen = 200) {
  return String(val || "")
    .replace(/[\x00-\x1f\x7f]/g, " ")
    .trim()
    .slice(0, maxLen);
}

export class LruSandboxRegistry {
  constructor(maxEntries = MAX_SANDBOX_SESSIONS, ttlMs = SANDBOX_TTL_MS) {
    this.maxEntries = maxEntries;
    this.ttlMs = ttlMs;
    this.map = new Map();
  }

  getOrCreate(sandboxId) {
    const now = Date.now();
    const id =
      typeof sandboxId === "string" && /^sbx_[a-zA-Z0-9_-]{6,48}$/.test(sandboxId)
        ? sandboxId
        : `sbx_${crypto.randomBytes(8).toString("hex")}`;

    const existing = this.map.get(id);
    if (existing && now < existing.expiresAt) {
      this.map.delete(id);
      existing.expiresAt = now + this.ttlMs;
      this.map.set(id, existing);
      return existing;
    }

    if (this.map.size >= this.maxEntries) {
      for (const [k, v] of this.map) {
        if (now >= v.expiresAt || this.map.size >= this.maxEntries) {
          this.map.delete(k);
        }
        if (this.map.size < this.maxEntries) break;
      }
    }

    const fresh = {
      sandboxId: id,
      mode: "OFF", // "OFF" | "OBSERVE" | "ENFORCE"
      credits: 100, // $1.00 initial paid balance (100 credits)
      paidUsd: 1.0,
      providerInvoiceUsd: 0.0,
      lastObserveWouldBlockCount: 0,
      lastObserveWouldLoseUsd: 0.0,
      lastSavedUsd: 0.0,
      runCounter: 1,
      failOpenUntilMs: 0,
      expiresAt: now + this.ttlMs,
    };
    this.map.set(id, fresh);
    return fresh;
  }

  resetWallet(sandboxId) {
    const s = this.getOrCreate(sandboxId);
    s.credits = 100;
    s.paidUsd = 1.0;
    s.providerInvoiceUsd = 0.0;
    s.lastObserveWouldBlockCount = 0;
    s.lastObserveWouldLoseUsd = 0.0;
    s.lastSavedUsd = 0.0;
    s.runCounter += 1;
    return s;
  }
}

export async function startPlaygroundServers({
  uiPort = 0,
  uiBind = process.env.PLAYGROUND_BIND || "127.0.0.1",
  h2TargetPort = 0,
  aegisServerUrl = process.env.AEGIS_SERVER_URL || "http://127.0.0.1:8080",
  observeApiKey = process.env.AEGIS_OBSERVE_KEY || "aegis_live_playground_observe",
  enforceApiKey = process.env.AEGIS_ENFORCE_KEY || "aegis_live_playground_enforce",
  leadsFilePath = process.env.LEADS_FILE_PATH || "/tmp/aegis_leads.jsonl",
  githubRepoUrl = process.env.GITHUB_REPO_URL || "https://github.com/Inova117/aegis-l7",
  leadWebhookUrl = process.env.LEAD_WEBHOOK_URL || "",
} = {}) {
  const registry = new LruSandboxRegistry();
  const leadIpBuckets = new Map();

  function checkLeadIpRateLimit(ip) {
    const now = Date.now();
    if (leadIpBuckets.size >= MAX_TRACKED_LEAD_IPS && !leadIpBuckets.has(ip)) {
      const oldestKey = leadIpBuckets.keys().next().value;
      if (oldestKey !== undefined) leadIpBuckets.delete(oldestKey);
    }
    const timestamps = (leadIpBuckets.get(ip) || []).filter((t) => now - t < LEAD_RATE_WINDOW_MS);
    if (timestamps.length >= LEAD_MAX_PER_IP_PER_HOUR) {
      leadIpBuckets.set(ip, timestamps);
      return false;
    }
    timestamps.push(now);
    leadIpBuckets.set(ip, timestamps);
    return true;
  }

  async function rawCreditsRouteHandler(req, ctx) {
    const sandboxId = req.headers.get("x-sandbox-id") || "";
    const session = registry.getOrCreate(sandboxId);
    const body = await req.json();
    const costCredits = Number(body.credits || 100);

    if (ctx?.aegis && ctx.aegis.mode === "OBSERVE" && ctx.aegis.verdict_code !== "ALLOW_OK") {
      session.lastObserveWouldBlockCount += 1;
      session.lastObserveWouldLoseUsd = Number((session.lastObserveWouldLoseUsd + 1.0).toFixed(2));
    }

    const currentCredits = session.credits;
    if (currentCredits < costCredits) {
      return new Response(
        JSON.stringify({
          ok: false,
          error: "INSUFFICIENT_CREDITS_402",
          credits_remaining: session.credits,
        }),
        { status: 402, headers: { "content-type": "application/json" } }
      );
    }

    await new Promise((r) => setTimeout(r, 25));

    session.credits -= costCredits;
    session.providerInvoiceUsd = Number((session.providerInvoiceUsd + 1.0).toFixed(2));

    return new Response(
      JSON.stringify({
        ok: true,
        model: body.model || "kling-v1.6",
        credits_remaining: session.credits,
        provider_invoice_usd: session.providerInvoiceUsd,
        aegis_verdict: ctx?.aegis?.verdict_code || "UNPROTECTED_OFF",
        fail_open: Boolean(ctx?.aegis?.fail_open),
      }),
      { status: 200, headers: { "content-type": "application/json" } }
    );
  }

  async function dispatchSandboxGeneration(webReq) {
    const sandboxId = webReq.headers.get("x-sandbox-id") || "";
    const session = registry.getOrCreate(sandboxId);

    if (session.mode === "OFF") {
      return rawCreditsRouteHandler(webReq, {});
    }

    const isSimulatedOutage = Date.now() < session.failOpenUntilMs;
    const effectiveAegisUrl = isSimulatedOutage ? "http://127.0.0.1:1" : aegisServerUrl;
    const effectiveKey = session.mode === "OBSERVE" ? observeApiKey : enforceApiKey;

    const guarded = withAegisGuard(
      {
        aegisUrl: effectiveAegisUrl,
        apiKey: effectiveKey,
        routeId: "/api/generate/kling-video",
        domain: "LEDGER",
        timeoutMs: 15,
        estimatedMicrosUsd: 1_000_000,
        resolveActorId: () => `${session.sandboxId}_run_${session.runCounter}`,
        resolveStripeCustomerId: () => "cus_playground_1usd_sybil",
      },
      rawCreditsRouteHandler
    );

    const res = await guarded(webReq);
    if ((res.status === 429 || res.status === 409) && session.mode === "ENFORCE") {
      session.lastSavedUsd = Number((session.lastSavedUsd + 1.0).toFixed(2));
    }
    return res;
  }

  const h2Server = http2.createServer();
  h2Server.on("stream", (stream, headers) => {
    const chunks = [];
    stream.on("data", (c) => chunks.push(Buffer.isBuffer(c) ? c : Buffer.from(c)));
    stream.on("end", async () => {
      const arrivalUs = Math.round(performance.now() * 1000);
      const rawBody = Buffer.concat(chunks);
      const pathStr = String(headers[":path"] || "/api/generate");
      const methodStr = String(headers[":method"] || "POST");

      const hdrObj = new Headers();
      for (const [k, v] of Object.entries(headers)) {
        if (!k.startsWith(":") && v !== undefined) {
          hdrObj.set(k, Array.isArray(v) ? v.join(", ") : String(v));
        }
      }

      const webReq = new Request(`http://127.0.0.1${pathStr}`, {
        method: methodStr,
        headers: hdrObj,
        body: methodStr === "GET" || methodStr === "HEAD" ? undefined : rawBody,
      });

      const webRes = await dispatchSandboxGeneration(webReq);
      const resBytes = Buffer.from(await webRes.arrayBuffer());
      const outHeaders = {
        ":status": webRes.status,
        "content-type": webRes.headers.get("content-type") || "application/json",
        "x-arrival-us": String(arrivalUs),
      };
      const verdictHdr = webRes.headers.get("x-aegis-verdict");
      if (verdictHdr) outHeaders["x-aegis-verdict"] = verdictHdr;
      const failOpenHdr = webRes.headers.get("x-aegis-fail-open");
      if (failOpenHdr) outHeaders["x-aegis-fail-open"] = failOpenHdr;

      if (!stream.closed && !stream.destroyed) {
        stream.respond(outHeaders);
        stream.end(resBytes);
      }
    });
  });

  await new Promise((resolve) => h2Server.listen(h2TargetPort, "127.0.0.1", resolve));
  const actualH2Port = h2Server.address().port;

  const uiServer = http.createServer(async (req, res) => {
    const url = new URL(req.url || "/", "http://127.0.0.1");

    if ((req.method === "GET" || req.method === "HEAD") && url.pathname === "/healthz") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(req.method === "HEAD" ? undefined : JSON.stringify({ ok: true, service: "aegis-l7-playground" }));
      return;
    }

    if ((req.method === "GET" || req.method === "HEAD") && url.pathname === "/") {
      const html = fs
        .readFileSync(INDEX_HTML_PATH, "utf8")
        .replaceAll("__GITHUB_REPO_URL__", githubRepoUrl);
      res.writeHead(200, { "content-type": "text/html; charset=utf-8" });
      res.end(req.method === "HEAD" ? undefined : html);
      return;
    }

    // Auditable unminified source viewers for HN / security engineers
    if (req.method === "GET" && url.pathname === "/source/aegis-audit-h2.mjs") {
      const src = fs.readFileSync(AUDIT_SCRIPT_PATH, "utf8");
      res.writeHead(200, { "content-type": "text/plain; charset=utf-8" });
      res.end(src);
      return;
    }
    if (req.method === "GET" && url.pathname === "/source/next-guard.ts") {
      const src = fs.readFileSync(NEXT_GUARD_TS_PATH, "utf8");
      res.writeHead(200, { "content-type": "text/plain; charset=utf-8" });
      res.end(src);
      return;
    }

    // Protected admin endpoint to fetch captured leads (`Bearer $AEGIS_ENFORCE_KEY`)
    if (req.method === "GET" && url.pathname === "/api/admin/leads") {
      const auth = req.headers["authorization"] || "";
      if (auth !== `Bearer ${enforceApiKey}`) {
        res.writeHead(401, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: "unauthorized" }));
        return;
      }
      const lines = fs.existsSync(leadsFilePath)
        ? fs
            .readFileSync(leadsFilePath, "utf8")
            .split("\n")
            .filter(Boolean)
            .map((l) => JSON.parse(l))
        : [];
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ count: lines.length, leads: lines }));
      return;
    }

    const isLeadEndpoint = url.pathname === "/api/leads";
    const maxBodyBytes = isLeadEndpoint ? MAX_LEAD_BODY_BYTES : 16_384;

    const clHdr = Number(req.headers["content-length"] || "0");
    if (Number.isFinite(clHdr) && clHdr > maxBodyBytes) {
      res.writeHead(413, { "content-type": "application/json" });
      res.end(JSON.stringify({ ok: false, error: "payload_too_large_413" }));
      req.destroy();
      return;
    }

    const bodyChunks = [];
    let totalBody = 0;
    for await (const c of req) {
      totalBody += c.length;
      if (totalBody > maxBodyBytes) {
        res.writeHead(413, { "content-type": "application/json" });
        res.end(JSON.stringify({ ok: false, error: "payload_too_large_413" }));
        req.destroy();
        return;
      }
      bodyChunks.push(c);
    }
    let bodyJson = {};
    if (bodyChunks.length) {
      try {
        bodyJson = JSON.parse(Buffer.concat(bodyChunks).toString("utf8"));
      } catch {
        res.writeHead(400, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: "invalid_json" }));
        return;
      }
    }

    // Conversion CTA: Free 7-Day `OBSERVE` API Key Request (Hardened against HN disk-fill floods)
    if (req.method === "POST" && isLeadEndpoint) {
      const clientIp = sanitizeField(
        req.headers["fly-client-ip"] || req.headers["cf-connecting-ip"] || req.socket.remoteAddress || "unknown",
        64
      );
      if (!checkLeadIpRateLimit(clientIp)) {
        res.writeHead(429, { "content-type": "application/json", "retry-after": "3600" });
        res.end(
          JSON.stringify({
            ok: false,
            error: "Rate limit exceeded (max 3 requests per hour per IP).",
          })
        );
        return;
      }

      const email = sanitizeField(bodyJson.email, 160);
      const appDomain = sanitizeField(bodyJson.app_domain, 200);
      const stack = sanitizeField(bodyJson.stack, 200);

      if (!email.includes("@") || !email.includes(".")) {
        res.writeHead(400, { "content-type": "application/json" });
        res.end(JSON.stringify({ ok: false, error: "Please enter a valid work email." }));
        return;
      }

      const record = {
        ts: new Date().toISOString(),
        email,
        app_domain: appDomain,
        stack,
        sandbox_id: sanitizeField(bodyJson.sandbox_id, 64),
        ip: clientIp,
      };

      try {
        fs.mkdirSync(path.dirname(leadsFilePath), { recursive: true });
        fs.appendFileSync(leadsFilePath, JSON.stringify(record) + "\n", "utf8");
      } catch (writeErr) {
        console.error("[LEAD_WRITE_ERR]", writeErr);
      }

      if (leadWebhookUrl) {
        fetch(leadWebhookUrl, {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({
            text: `[AEGIS-L7 Lead] ${email} | App: ${appDomain || "n/a"} | Stack: ${stack || "n/a"}`,
            lead: record,
          }),
        }).catch(() => undefined);
      }

      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ ok: true }));
      return;
    }

    if (url.pathname === "/api/sandbox/state") {
      const s = registry.getOrCreate(url.searchParams.get("sandbox_id") || bodyJson.sandbox_id);
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ ...s, outageActive: Date.now() < s.failOpenUntilMs }));
      return;
    }

    if (req.method === "POST" && url.pathname === "/api/sandbox/mode") {
      const s = registry.getOrCreate(bodyJson.sandbox_id);
      if (["OFF", "OBSERVE", "ENFORCE"].includes(bodyJson.mode)) {
        s.mode = bodyJson.mode;
      }
      registry.resetWallet(s.sandboxId);
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ ...s, outageActive: Date.now() < s.failOpenUntilMs }));
      return;
    }

    if (req.method === "POST" && url.pathname === "/api/sandbox/reset") {
      const s = registry.resetWallet(bodyJson.sandbox_id);
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ ...s, outageActive: Date.now() < s.failOpenUntilMs }));
      return;
    }

    if (req.method === "POST" && url.pathname === "/api/sandbox/simulate-outage") {
      const s = registry.getOrCreate(bodyJson.sandbox_id);
      s.failOpenUntilMs = Date.now() + 5_000;
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ ...s, outageActive: true }));
      return;
    }

    if (req.method === "POST" && url.pathname === "/api/sandbox/run-burst") {
      const s = registry.getOrCreate(bodyJson.sandbox_id);
      const count = bodyJson.single ? 1 : 8;
      s.lastObserveWouldBlockCount = 0;
      s.lastObserveWouldLoseUsd = 0.0;
      s.lastSavedUsd = 0.0;
      s.runCounter += 1;

      let streamRows;
      if (count === 1) {
        const singleReq = new Request("http://127.0.0.1/api/generate", {
          method: "POST",
          headers: {
            "content-type": "application/json",
            "x-sandbox-id": s.sandboxId,
          },
          body: JSON.stringify({ model: "kling-v1.6", credits: 100 }),
        });
        const t0 = performance.now();
        const r = await dispatchSandboxGeneration(singleReq);
        const elapsedMs = Number((performance.now() - t0).toFixed(2));
        streamRows = [
          {
            stream: 1,
            status: r.status,
            verdictHeader: r.headers.get("x-aegis-verdict") || (s.mode === "OFF" ? "UNPROTECTED_OFF" : ""),
            failOpen: r.headers.get("x-aegis-fail-open") === "1",
            elapsedMs,
            body: await r.text(),
          },
        ];
      } else {
        streamRows = await verifyCoalescedH2Concurrency({
          url: `http://127.0.0.1:${actualH2Port}/api/generate`,
          streams: 8,
          headers: { "x-sandbox-id": s.sandboxId },
          payload: JSON.stringify({ model: "kling-v1.6", credits: 100 }),
        });
      }

      res.writeHead(200, { "content-type": "application/json" });
      res.end(
        JSON.stringify({
          state: { ...s, outageActive: Date.now() < s.failOpenUntilMs },
          streams: streamRows,
        })
      );
      return;
    }

    res.writeHead(404, { "content-type": "application/json" });
    res.end(JSON.stringify({ error: "not_found" }));
  });

  await new Promise((resolve) => uiServer.listen(uiPort, uiBind, resolve));
  const actualUiPort = uiServer.address().port;

  return {
    uiPort: actualUiPort,
    h2Port: actualH2Port,
    registry,
    close: async () => {
      await new Promise((r) => uiServer.close(r));
      await new Promise((r) => h2Server.close(r));
    },
  };
}

if (import.meta.url === `file://${process.argv[1]}`) {
  const port = Number(process.env.PLAYGROUND_PORT || 4173);
  startPlaygroundServers({ uiPort: port }).then(({ uiPort, h2Port }) => {
    console.log(`AEGIS-L7 Playground live at http://127.0.0.1:${uiPort} (internal H2 target :${h2Port})`);
  });
}
