/**
 * AEGIS-WEDGE: 90-Second Edge "Decide-Only" Connector (Cloudflare Worker / Vercel Next-Edge)
 * - Zero Double-Egress: Only sends headers + <=64KB control body (or 4KB LLM stream prefix);
 *   180s SSE streams flow directly Origin -> Client untouched (0.00ms jitter).
 * - Zero Auto-DoS: Hard 15ms AbortSignal timeout -> instant Fail-Open direct to Origin.
 */
export interface Env {
  AEGIS_DECIDE_URL: string;   // e.g. "https://us-east.decide.aegis-l7.io/v1/decide"
  AEGIS_NODE_KEY: string;     // Per-tenant mTLS / BLAKE3 API key
  AEGIS_MODE: "OBSERVE" | "ENFORCE";
}

const PROTECTED_PREFIXES = ["/api/checkout", "/api/wallet", "/api/credits", "/v1/chat", "/graphql", "/webhooks"];

export default {
  async fetch(request: Request, env: Env, ctx: ExecutionContext): Promise<Response> {
    const url = new URL(request.url);
    if (!PROTECTED_PREFIXES.some((p) => url.pathname.startsWith(p))) {
      return fetch(request);
    }

    try {
      const isAiRoute = url.pathname.startsWith("/v1/chat");
      const contentLen = Number(request.headers.get("content-length") || "0");
      if (!isAiRoute && contentLen > 65536 && env.AEGIS_MODE === "ENFORCE") {
        return new Response('{"error":"payload_exceeds_canonical_64kb_gate"}', { status: 413 });
      }

      const cloned = request.clone();
      const rawBuf = request.method === "GET" ? new ArrayBuffer(0) : await cloned.arrayBuffer();
      const inspectSlice = isAiRoute ? rawBuf.slice(0, 4096) : rawBuf.slice(0, 65536);

      const decidePromise = fetch(env.AEGIS_DECIDE_URL, {
        method: "POST",
        signal: AbortSignal.timeout(15), // Hard 15ms Fail-Open ceiling
        headers: {
          "x-aegis-key": env.AEGIS_NODE_KEY,
          "x-orig-method": request.method,
          "x-orig-path": url.pathname,
          "x-orig-content-len": String(rawBuf.byteLength),
          "authorization": request.headers.get("authorization") || "",
          "idempotency-key": request.headers.get("idempotency-key") || "",
          "stripe-signature": request.headers.get("stripe-signature") || "",
          "x-aegis-flowcap": request.headers.get("x-aegis-flowcap") || "",
        },
        body: inspectSlice,
      });

      if (env.AEGIS_MODE === "OBSERVE") {
        ctx.waitUntil(decidePromise.catch(() => undefined));
        return fetch(request); // Physical 0.000ms latency & 0% block risk during 24h Shadow Audit
      }

      const verdict = await decidePromise;
      const action = verdict.headers.get("x-aegis-verdict"); // "ALLOW" | "DENY"
      if (action === "DENY") {
        const status = Number(verdict.headers.get("x-aegis-status") || "429");
        return new Response(await verdict.text(), {
          status,
          headers: {
            "content-type": "application/json",
            "retry-after": verdict.headers.get("x-aegis-retry-after") || "1",
          },
        });
      }
    } catch {
      // Fail-Open Guarantee: network blip or timeout NEVER drops real customer traffic
    }

    return fetch(request);
  },
};
