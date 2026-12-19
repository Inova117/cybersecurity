#!/usr/bin/env node
/**
 * AEGIS-L7 Localhost HTTP/2 Concurrency & Ledger Serialization Verifier (< 140 LOC, 0 NPM deps)
 *
 * Strictly scoped to local loopback (`localhost` / `127.0.0.1` / `::1`) for developer QA.
 * Uses `node:http2` with `socket.cork()` / `socket.uncork()` so 8 concurrent stream completions
 * arrive in a single coalesced TCP flush, deterministically verifying database ledger locking.
 */

import * as http2 from "node:http2";
import * as net from "node:net";
import * as tls from "node:tls";
import { performance } from "node:perf_hooks";

const LOOPBACK_HOSTS = new Set(["localhost", "127.0.0.1", "::1", "[::1]"]);

export async function verifyCoalescedH2Concurrency({
  url = "http://127.0.0.1:3000/api/generate",
  streams = 8,
  headers = {},
  payload = JSON.stringify({ model: "kling-v1.6", credits: 100 }),
  alignDelayMs = 25,
} = {}) {
  const target = new URL(url);
  if (!LOOPBACK_HOSTS.has(target.hostname)) {
    throw new Error(
      `E_LOOPBACK_ONLY: Local concurrency verifier only permits localhost/127.0.0.1 (got ${target.hostname})`
    );
  }
  const streamCount = Math.min(Math.max(Number(streams) || 8, 2), 16);
  const bodyBuf = Buffer.from(payload, "utf8");
  if (bodyBuf.byteLength < 2) {
    throw new Error("Payload must be at least 2 bytes");
  }

  const prefixBuf = bodyBuf.subarray(0, bodyBuf.byteLength - 1);
  const finalByteBuf = bodyBuf.subarray(bodyBuf.byteLength - 1);

  // Hold direct unwrapped `net.Socket`/`tls.TLSSocket` via `createConnection`
  // (bypasses Node's `Http2SocketProxy` ERR_HTTP2_NO_SOCKET_MANIPULATION on `.cork()` / `.uncork()`!)
  let rawTcpSocket;
  const session = http2.connect(target.origin, {
    createConnection: (authority) => {
      const isHttps = authority.protocol === "https:";
      const port = Number(authority.port || (isHttps ? 443 : 80));
      const host = authority.hostname;
      rawTcpSocket = isHttps
        ? tls.connect({ host, port, servername: host, ALPNProtocols: ["h2"] })
        : net.connect(port, host);
      rawTcpSocket.setNoDelay(true);
      return rawTcpSocket;
    },
  });
  await new Promise((resolve, reject) => {
    session.once("connect", resolve);
    session.once("error", reject);
  });

  try {
    const openStreams = [];
    const responsePromises = [];

    // Step 1: Open N multiplexed streams and flush headers + body[0..len-1] with endStream=false
    for (let i = 0; i < streamCount; i++) {
      const req = session.request(
        {
          ":method": "POST",
          ":path": target.pathname + target.search,
          "content-type": "application/json",
          "content-length": String(bodyBuf.byteLength),
          "x-stream-index": String(i + 1),
          ...headers,
        },
        { endStream: false }
      );

      responsePromises.push(
        new Promise((resolve) => {
          let status = 0;
          let verdictHeader = "";
          const chunks = [];
          req.on("response", (hdrs) => {
            status = Number(hdrs[":status"] ?? 0);
            verdictHeader = String(hdrs["x-aegis-verdict"] ?? "");
          });
          req.on("data", (c) => chunks.push(Buffer.isBuffer(c) ? c : Buffer.from(c)));
          req.on("end", () => {
            const elapsedMs = Number((performance.now() - releaseT0).toFixed(2));
            const rawText = Buffer.concat(chunks).toString("utf8");
            resolve({ stream: i + 1, status, verdictHeader, elapsedMs, body: rawText });
          });
          req.on("error", (err) => {
            resolve({ stream: i + 1, status: 599, verdictHeader: "STREAM_ERR", elapsedMs: 0, body: err.message });
          });
        })
      );

      req.write(prefixBuf);
      openStreams.push(req);
    }

    // Step 2: Allow all N stream prefixes to settle in the local HTTP/2 receiver buffer
    await new Promise((r) => setTimeout(r, alignDelayMs));

    // Step 3: Cork unwrapped TCP socket -> queue all N final bytes + END_STREAM -> uncork as 1 TCP write
    var releaseT0 = performance.now();
    rawTcpSocket.cork();
    for (const req of openStreams) {
      req.end(finalByteBuf);
    }
    setImmediate(() => {
      if (!rawTcpSocket.destroyed) {
        rawTcpSocket.uncork();
      }
    });

    const results = await Promise.all(responsePromises);
    return results;
  } finally {
    session.close();
  }
}

// Direct CLI execution for local developer testing (`node scripts/aegis-audit-h2.mjs http://127.0.0.1:3000/api/generate`)
if (import.meta.url === `file://${process.argv[1]}`) {
  const targetUrl = process.argv[2] || "http://127.0.0.1:3000/api/generate";
  console.log(`[AEGIS Local Concurrency QA] Testing 8 coalesced HTTP/2 streams against ${targetUrl} ...`);
  verifyCoalescedH2Concurrency({ url: targetUrl })
    .then((rows) => {
      const ok200 = rows.filter((r) => r.status === 200).length;
      const locked429 = rows.filter((r) => r.status === 429).length;
      console.table(rows.map(({ stream, status, verdictHeader, elapsedMs }) => ({ stream, status, verdictHeader, elapsedMs })));
      console.log(`Summary: ${ok200} succeeded (200), ${locked429} serialized/rejected (429).`);
      process.exit(0);
    })
    .catch((err) => {
      console.error("[AEGIS Local Concurrency QA Error]", err.message);
      process.exit(1);
    });
}
