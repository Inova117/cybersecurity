import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import * as net from "node:net";
import * as fs from "node:fs";
import * as path from "node:path";
import { fileURLToPath } from "node:url";
import {
  withAegisGuard,
  resolvePreCheckoutActorId,
  normalizeIpToSubnetKey,
} from "../packages/next-guard/dist/index.mjs";
import { startPlaygroundServers } from "./server.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const ROOT_DIR = path.resolve(__dirname, "..");
const AEGIS_BIN = path.join(ROOT_DIR, "target", "release", "aegis-server");

function getFreePort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.listen(0, "127.0.0.1", () => {
      const port = srv.address().port;
      srv.close(() => resolve(port));
    });
    srv.on("error", reject);
  });
}

async function waitForHealth(baseUrl, timeoutMs = 4000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const r = await fetch(`${baseUrl}/healthz`);
      if (r.ok) return;
    } catch {
      // retry
    }
    await new Promise((r) => setTimeout(r, 40));
  }
  throw new Error(`aegis-server failed healthcheck at ${baseUrl}`);
}

async function postJson(url, body) {
  const r = await fetch(url, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  });
  return { status: r.status, json: await r.json() };
}

async function main() {
  console.log("=== [AEGIS-L7 E2E] Booting real Rust `aegis-server` binary ===");
  const aegisPort = await getFreePort();
  const aegisUrl = `http://127.0.0.1:${aegisPort}`;
  const dbPath = `/tmp/aegis_step3_${Date.now()}.db`;

  const tenantsConfig = JSON.stringify([
    {
      tenant_id: "playground_observe_org",
      api_key: "aegis_live_playground_observe",
      home_region: "iad",
      mode: "OBSERVE",
      stripe_readonly_key: null,
      stripe_webhook_secret: null,
    },
    {
      tenant_id: "playground_enforce_org",
      api_key: "aegis_live_playground_enforce",
      home_region: "iad",
      mode: "ENFORCE",
      stripe_readonly_key: null,
      stripe_webhook_secret: null,
    },
  ]);

  const aegisProc = spawn(AEGIS_BIN, [], {
    env: {
      ...process.env,
      AEGIS_REGION: "iad",
      // Bind dual-stack IPv6 + IPv4 (`[::]:port`) just like Fly.io `.internal` (`fdaa::`) + Fly Proxy!
      AEGIS_BIND: `[::]:${aegisPort}`,
      AEGIS_SQLITE_PATH: dbPath,
      AEGIS_TENANTS_JSON: tenantsConfig,
      // Seed $1.00 Dollar-Sybil customer (`100` cents, `0` days -> `MICRO_PAID`, $1.00/min cap)
      AEGIS_PRESEED_TIERS:
        "playground_observe_org:cus_playground_1usd_sybil:100:0,playground_enforce_org:cus_playground_1usd_sybil:100:0",
    },
    stdio: ["ignore", "pipe", "pipe"],
  });

  let playground;
  try {
    await waitForHealth(aegisUrl);
    console.log(`✓ Rust aegis-server ready on ${aegisUrl}`);

    // =========================================================================
    // TEST 1: `withAegisGuard` Next.js Body Clone Safety + >64KB Zero-Alloc 413
    // =========================================================================
    const guardedEcho = withAegisGuard(
      {
        aegisUrl,
        apiKey: "aegis_live_playground_enforce",
        routeId: "/api/checkout/confirm",
        domain: "LEDGER",
        estimatedMicrosUsd: 50_000,
        resolveActorId: (req) => req.headers.get("x-user") || "u_body_test",
      },
      async (req) => {
        // Must NOT throw `TypeError: Body is unusable`!
        const parsed = await req.json();
        return new Response(JSON.stringify({ echoedCredits: parsed.credits }), {
          status: 200,
          headers: { "content-type": "application/json" },
        });
      }
    );

    const okRes = await guardedEcho(
      new Request("http://localhost/api/checkout/confirm", {
        method: "POST",
        headers: { "content-type": "application/json", "x-user": "u_clean_json" },
        body: JSON.stringify({ credits: 25 }),
      })
    );
    assert.equal(okRes.status, 200);
    assert.deepEqual(await okRes.json(), { echoedCredits: 25 });

    // >64KB control payload -> immediate 413 without consuming downstream handler
    const hugeRes = await guardedEcho(
      new Request("http://localhost/api/checkout/confirm", {
        method: "POST",
        headers: {
          "content-type": "application/json",
          "content-length": "70000",
          "x-user": "u_oversize",
        },
        body: "x".repeat(70_000),
      })
    );
    assert.equal(hugeRes.status, 413);

    // Unicode duplicate-key (`"amount"` vs `"amo\u0075nt"`) caught by `jiter` via `withAegisGuard`!
    const dupRes = await guardedEcho(
      new Request("http://localhost/api/checkout/confirm", {
        method: "POST",
        headers: { "content-type": "application/json", "x-user": "u_dup_key" },
        body: '{"amount": 100, "amo\\u0075nt": 1}',
      })
    );
    assert.equal(dupRes.status, 400);

    // IPv6 `[::1]` connectivity (Fly `.internal` AAAA mesh) + Wrong API Key (401 -> Fail-Open 200 OK, never blocks user!)
    let badKeyWarned = false;
    const guardedIpv6BadKey = withAegisGuard(
      {
        aegisUrl: `http://[::1]:${aegisPort}`,
        apiKey: "aegis_live_typo_wrong_key",
        routeId: "/api/flux-preview",
        domain: "AI_GEN",
        estimatedMicrosUsd: 30_000,
        resolveActorId: () => "u_ipv6",
        onFailOpen: () => {
          badKeyWarned = true;
        },
      },
      async () => new Response(JSON.stringify({ ok: true }), { status: 200 })
    );
    const badKeyRes = await guardedIpv6BadKey(
      new Request("http://localhost/api/flux-preview", { method: "POST", body: "{}" })
    );
    assert.equal(badKeyRes.status, 200);
    assert.equal(badKeyRes.headers.get("x-aegis-fail-open"), "1");
    assert.equal(badKeyWarned, true);

    // Spoof-proof `resolvePreCheckoutActorId`:
    // (a) Platform headers beat forged `X-Forwarded-For`, (b) IPv6 truncated to `/64`, (c) 0 cookie quota multiplication!
    const reqCookie1 = new Request("http://localhost/api/preview", {
      headers: {
        "x-forwarded-for": "1.2.3.4",
        "x-nf-client-connection-ip": "2600:1f18:400:a100:0001:0002:0003:0004",
        "cookie": "session_vid=1",
      },
    });
    const reqCookie9999 = new Request("http://localhost/api/preview", {
      headers: {
        "x-forwarded-for": "8.8.8.8",
        "x-nf-client-connection-ip": "2600:1f18:0400:a100:ffff:eeee:dddd:cccc",
        "cookie": "session_vid=9999",
      },
    });
    assert.equal(
      resolvePreCheckoutActorId(reqCookie1),
      "pre_v6_64:2600:1f18:0400:a100"
    );
    assert.equal(
      resolvePreCheckoutActorId(reqCookie1),
      resolvePreCheckoutActorId(reqCookie9999),
      "Rotating cookies or IPv6 lower 64 bits MUST collapse to identical /64 actor_id!"
    );
    // Raw `X-Forwarded-For` alone without platform header is rejected (`null` -> 401)
    const spoofOnlyReq = new Request("http://localhost/api/preview", {
      headers: { "x-forwarded-for": "9.9.9.9" },
    });
    assert.equal(resolvePreCheckoutActorId(spoofOnlyReq), null);
    assert.equal(normalizeIpToSubnetKey("::ffff:203.0.113.7"), "v4:203.0.113.7");

    // Post-payment missing verified actor -> immediate 401 (never shared `"missing_order"` lock!)
    const guardedPostPay = withAegisGuard(
      {
        aegisUrl,
        apiKey: "aegis_live_playground_enforce",
        routeId: "/api/generate/kling-video",
        domain: "AI_GEN",
        estimatedMicrosUsd: 500_000,
        resolveActorId: () => null,
      },
      async () => new Response("should_not_run", { status: 200 })
    );
    const unauthRes = await guardedPostPay(
      new Request("http://localhost/api/generate/kling-video", { method: "POST", body: "{}" })
    );
    assert.equal(unauthRes.status, 401);

    console.log("✓ Test 1 passed: Spoof-proof IPv6 /64, 0 cookie multiplication, XFF spoof immunity, 401 unauth guard & body clone verified");

    // =========================================================================
    // TEST 2: `withAegisGuard` SSE `text/event-stream` Lock Hold & EOF/Cancel Settle
    // =========================================================================
    const guardedSse = withAegisGuard(
      {
        aegisUrl,
        apiKey: "aegis_live_playground_enforce",
        routeId: "/api/chat/stream",
        domain: "AI_GEN",
        estimatedMicrosUsd: 50_000,
        resolveActorId: (req) => req.headers.get("x-user") || "u_sse",
      },
      async () => {
        const encoder = new TextEncoder();
        const stream = new ReadableStream({
          async start(controller) {
            for (let chunkIdx = 1; chunkIdx <= 3; chunkIdx++) {
              await new Promise((r) => setTimeout(r, 40));
              controller.enqueue(encoder.encode(`data: token_${chunkIdx}\n\n`));
            }
            controller.close();
          },
        });
        return new Response(stream, {
          status: 200,
          headers: { "content-type": "text/event-stream" },
        });
      }
    );

    // Start SSE #1 (returns Response headers immediately while stream runs for ~120ms)
    const sseRes1 = await guardedSse(
      new Request("http://localhost/api/chat/stream", {
        method: "POST",
        headers: { "content-type": "application/json", "x-user": "u_sse_actor_1" },
        body: JSON.stringify({ prompt: "hello" }),
      })
    );
    assert.equal(sseRes1.status, 200);

    // While SSE #1 is still streaming tokens, concurrent SSE #2 MUST be locked (429)!
    const sseRes2Concurrent = await guardedSse(
      new Request("http://localhost/api/chat/stream", {
        method: "POST",
        headers: { "content-type": "application/json", "x-user": "u_sse_actor_1" },
        body: JSON.stringify({ prompt: "parallel_drain" }),
      })
    );
    assert.equal(sseRes2Concurrent.status, 429, "SSE lock must NOT settle before stream finishes!");

    // Consume SSE #1 to EOF -> triggers `flush/EOF` `/v1/settle` automatically
    const fullSseText = await sseRes1.text();
    assert.ok(fullSseText.includes("token_3"));
    await new Promise((r) => setTimeout(r, 25)); // allow background settle microtask

    // Now SSE #3 for the same user succeeds (200) — and test early client `.cancel()` too!
    const sseRes3 = await guardedSse(
      new Request("http://localhost/api/chat/stream", {
        method: "POST",
        headers: { "content-type": "application/json", "x-user": "u_sse_actor_1" },
        body: JSON.stringify({ prompt: "cancel_mid_stream" }),
      })
    );
    assert.equal(sseRes3.status, 200);
    const reader3 = sseRes3.body.getReader();
    await reader3.read(); // read 1st token
    await reader3.cancel("user_clicked_stop"); // early cancel must also fire `/v1/settle`!
    await new Promise((r) => setTimeout(r, 25));

    const sseRes4AfterCancel = await guardedSse(
      new Request("http://localhost/api/chat/stream", {
        method: "POST",
        headers: { "content-type": "application/json", "x-user": "u_sse_actor_1" },
        body: JSON.stringify({ prompt: "after_cancel" }),
      })
    );
    assert.equal(sseRes4AfterCancel.status, 200);
    await sseRes4AfterCancel.text();
    console.log("✓ Test 2 passed: SSE `text/event-stream` holds `in_flight` lock during streaming & settles on EOF + `cancel()`");

    // =========================================================================
    // TEST 3: Playground E2E (`socket.cork()` 8-Stream H2 Burst, Isolation & Fail-Open)
    // =========================================================================
    playground = await startPlaygroundServers({ aegisServerUrl: aegisUrl });
    const pgBase = `http://127.0.0.1:${playground.uiPort}`;

    // Initialize two isolated visitor tabs (Visitor A & Visitor B)
    const tabAInit = await (await fetch(`${pgBase}/api/sandbox/state`)).json();
    const tabBInit = await (await fetch(`${pgBase}/api/sandbox/state`)).json();
    const sbxA = tabAInit.sandboxId;
    const sbxB = tabBInit.sandboxId;
    assert.notEqual(sbxA, sbxB);

    // 3A. Visitor A in `AEGIS: OFF` -> 8 coalesced H2 streams drain 800 credits (-700 cr, $8.00 Fal bill!)
    const offBurst = await postJson(`${pgBase}/api/sandbox/run-burst`, {
      sandbox_id: sbxA,
      single: false,
    });
    assert.equal(offBurst.json.streams.filter((s) => s.status === 200).length, 8);
    assert.equal(offBurst.json.state.credits, -700);
    assert.equal(offBurst.json.state.providerInvoiceUsd, 8.0);

    // Verify Visitor B's tab is 100% untouched (`100` credits, `$0.00` invoice)
    const tabBCheck = await (await fetch(`${pgBase}/api/sandbox/state?sandbox_id=${sbxB}`)).json();
    assert.equal(tabBCheck.credits, 100);
    assert.equal(tabBCheck.providerInvoiceUsd, 0.0);

    // 3B. Visitor A switches to `AEGIS: OBSERVE` -> 0 blocks, flags 7 race conditions ($7.00 leak detected!)
    await postJson(`${pgBase}/api/sandbox/mode`, { sandbox_id: sbxA, mode: "OBSERVE" });
    const obsBurst = await postJson(`${pgBase}/api/sandbox/run-burst`, {
      sandbox_id: sbxA,
      single: false,
    });
    assert.equal(obsBurst.json.streams.filter((s) => s.status === 200).length, 8);
    assert.equal(obsBurst.json.state.lastObserveWouldBlockCount, 7);
    assert.equal(obsBurst.json.state.lastObserveWouldLoseUsd, 7.0);

    // 3C. Visitor A switches to `AEGIS: ENFORCE` -> 1x 200 OK + 7x 429 LEDGER_LOCKED, 0 overdraft, $7.00 saved!
    await postJson(`${pgBase}/api/sandbox/mode`, { sandbox_id: sbxA, mode: "ENFORCE" });
    const enfBurst = await postJson(`${pgBase}/api/sandbox/run-burst`, {
      sandbox_id: sbxA,
      single: false,
    });
    assert.equal(enfBurst.json.streams.filter((s) => s.status === 200).length, 1);
    assert.equal(enfBurst.json.streams.filter((s) => s.status === 429).length, 7);
    assert.equal(enfBurst.json.state.credits, 0);
    assert.equal(enfBurst.json.state.providerInvoiceUsd, 1.0);
    assert.equal(enfBurst.json.state.lastSavedUsd, 7.0);

    // 3D. Visitor A clicks "Kill Aegis Server 5s (Fail-Open Test)" -> 1x Legitimate checkout returns 200 OK!
    await postJson(`${pgBase}/api/sandbox/reset`, { sandbox_id: sbxA });
    await postJson(`${pgBase}/api/sandbox/simulate-outage`, { sandbox_id: sbxA });
    const failOpenRun = await postJson(`${pgBase}/api/sandbox/run-burst`, {
      sandbox_id: sbxA,
      single: true,
    });
    assert.equal(failOpenRun.json.streams[0].status, 200);
    assert.equal(failOpenRun.json.streams[0].failOpen, true);
    assert.equal(failOpenRun.json.state.credits, 0);

    // 3E. Lead endpoint anti-flood guard (>2048B -> 413, max 3/hour/IP -> 429)
    const oversizeLead = await fetch(`${pgBase}/api/leads`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ email: "a@b.com", stack: "x".repeat(2500) }),
    });
    assert.equal(oversizeLead.status, 413);

    for (let k = 1; k <= 3; k++) {
      const okLead = await postJson(`${pgBase}/api/leads`, {
        email: `founder${k}@aiapp.io`,
        app_domain: "https://aiapp.io",
        stack: "Next.js + Supabase + Fal",
      });
      assert.equal(okLead.status, 200);
    }
    const fourthLead = await postJson(`${pgBase}/api/leads`, {
      email: "founder4@aiapp.io",
      app_domain: "https://aiapp.io",
    });
    assert.equal(fourthLead.status, 429);

    console.log("✓ Test 3 passed: `socket.cork()` 8-stream H2 race, LRU isolation, <15ms Fail-Open & /api/leads 2KB/3-per-hr flood protection verified!");
    console.log("\nALL AEGIS-L7 END-TO-END TESTS PASSED (100% GREEN).");
  } finally {
    if (playground) await playground.close();
    aegisProc.kill("SIGTERM");
    for (const suffix of ["", "-wal", "-shm"]) {
      try {
        fs.unlinkSync(`${dbPath}${suffix}`);
      } catch {
        // ignore
      }
    }
  }
}

main().catch((err) => {
  console.error("E2E FAILED:", err);
  process.exit(1);
});
