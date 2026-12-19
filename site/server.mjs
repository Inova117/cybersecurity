import http from "node:http";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const PUBLIC_DIR = path.join(__dirname, "public");
const BRAND_DIR = path.join(__dirname, "..", "brand");
const PORT = Number(process.env.PORT || 8080);
const PLAYGROUND_ORIGIN =
  process.env.PLAYGROUND_ORIGIN || "https://aegis-l7-playground.fly.dev";

const MIME = {
  ".html": "text/html; charset=utf-8",
  ".svg": "image/svg+xml",
  ".png": "image/png",
  ".ico": "image/x-icon",
  ".json": "application/json; charset=utf-8",
  ".txt": "text/plain; charset=utf-8",
};

const STATIC_MAP = new Map([
  ["/", { file: path.join(PUBLIC_DIR, "index.html"), type: MIME[".html"] }],
  ["/index.html", { file: path.join(PUBLIC_DIR, "index.html"), type: MIME[".html"] }],
  ["/brand/corklock-icon.svg", { file: path.join(BRAND_DIR, "corklock-icon.svg"), type: MIME[".svg"] }],
  ["/brand/corklock-logo.svg", { file: path.join(BRAND_DIR, "corklock-logo.svg"), type: MIME[".svg"] }],
  ["/brand/corklock-avatar.png", { file: path.join(BRAND_DIR, "corklock-avatar.png"), type: MIME[".png"] }],
  ["/brand/corklock-logo.png", { file: path.join(BRAND_DIR, "corklock-logo.png"), type: MIME[".png"] }],
]);

const server = http.createServer(async (req, res) => {
  const url = new URL(req.url || "/", `http://${req.headers.host || "localhost"}`);
  const pathname = url.pathname;

  // Healthcheck
  if (pathname === "/healthz") {
    res.writeHead(200, { "content-type": MIME[".json"], "cache-control": "no-store" });
    res.end(JSON.stringify({ ok: true, service: "corklock-web" }));
    return;
  }

  // Forward lead capture cleanly to aegis-l7-playground's hardened /api/leads (NVMe WAL + 2KB/IP guard)
  if (pathname === "/api/leads" && req.method === "POST") {
    try {
      const chunks = [];
      let total = 0;
      for await (const chunk of req) {
        total += chunk.length;
        if (total > 2048) {
          res.writeHead(413, { "content-type": MIME[".json"] });
          res.end(JSON.stringify({ error: "Payload too large" }));
          return;
        }
        chunks.push(chunk);
      }
      const raw = Buffer.concat(chunks).toString("utf8");
      const fwdIp =
        req.headers["fly-client-ip"] ||
        req.headers["x-forwarded-for"] ||
        req.socket.remoteAddress ||
        "";
      const upstream = await fetch(`${PLAYGROUND_ORIGIN}/api/leads`, {
        method: "POST",
        headers: {
          "content-type": "application/json",
          "x-forwarded-for": String(fwdIp),
        },
        body: raw,
        signal: AbortSignal.timeout(5000),
      });
      const out = await upstream.text();
      res.writeHead(upstream.status, { "content-type": MIME[".json"] });
      res.end(out);
    } catch {
      res.writeHead(502, { "content-type": MIME[".json"] });
      res.end(JSON.stringify({ error: "Lead intake temporarily unavailable" }));
    }
    return;
  }

  // Static files (GET & HEAD)
  if (req.method === "GET" || req.method === "HEAD") {
    const entry = STATIC_MAP.get(pathname);
    if (entry && fs.existsSync(entry.file)) {
      const buf = fs.readFileSync(entry.file);
      const cache =
        pathname === "/" || pathname === "/index.html"
          ? "public, max-age=60"
          : "public, max-age=86400, immutable";
      res.writeHead(200, {
        "content-type": entry.type,
        "content-length": String(buf.length),
        "cache-control": cache,
        "x-content-type-options": "nosniff",
        "x-frame-options": "DENY",
        "referrer-policy": "strict-origin-when-cross-origin",
      });
      if (req.method === "HEAD") {
        res.end();
      } else {
        res.end(buf);
      }
      return;
    }
  }

  res.writeHead(404, { "content-type": MIME[".txt"] });
  res.end("Not Found");
});

server.listen(PORT, "::", () => {
  console.log(`corklock-web listening on [::]:${PORT}`);
});
