#!/usr/bin/env node
/**
 * Fast static web server for Rustudio Web (`dist/`).
 * Serves pre-compressed `.br` (Brotli) / `.gz` (Gzip) assets with proper
 * `Content-Encoding`, `Vary: Accept-Encoding`, MIME types, and immutable
 * caching on content-hashed WASM/JS/asset files.
 */
import http from "node:http";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { attachUdpRelay } from "./tc-udp-relay.mjs";
import { createMcpRelay } from "./mcp-relay.mjs";
import { createRbxWsRelay } from "./rbx-ws-relay.mjs";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const DIST = path.resolve(process.env.DIST_DIR || path.join(ROOT, "dist"));
const ANDROID_DIR = path.resolve(process.env.ANDROID_DIR || path.join(ROOT, "android"));
const STUDIO_PACKS_DIRS = [
  process.env.STUDIO_PACKS_DIR ? path.resolve(process.env.STUDIO_PACKS_DIR) : null,
  path.join(ROOT, "studio-packs"),
  path.join(ROOT, "web"),
  DIST,
].filter(Boolean);
const PORT = Number(process.env.PORT || 8088);
const HOSTS = (process.env.HOSTS || "0.0.0.0").split(",").filter(Boolean);
const DIAG_LOG_PATH = process.env.DISABLE_DIAG_LOG === "1" ? null : path.join(os.tmpdir(), "rsw-diag.log");
const DIAG_MAX_LOG_BYTES = 4 * 1024 * 1024;
const DIAG_RATE_WINDOW_MS = 60_000;
const DIAG_RATE_LIMIT = 120;
const DEBUG_LOG_MAX_BYTES = 64 * 1024;
const DEBUG_LOG_MAX_LINES = 200;
const DIAG_MAX_BYTES = 16 * 1024;
const DIAG_MAX_LINES = 60;
const diagRate = new Map();

function diagAllow(ip) {
  const now = Date.now();
  let rec = diagRate.get(ip);
  if (!rec || now - rec.t > DIAG_RATE_WINDOW_MS) {
    rec = { t: now, n: 0 };
    diagRate.set(ip, rec);
    if (diagRate.size > 2048) {
      for (const [k, v] of diagRate) {
        if (now - v.t > DIAG_RATE_WINDOW_MS) diagRate.delete(k);
      }
    }
  }
  rec.n += 1;
  return rec.n <= DIAG_RATE_LIMIT;
}

function scrubSecrets(text) {
  return String(text || "")
    .replace(/\.ROBLOSECURITY=[^\s;"']+/gi, ".ROBLOSECURITY=[REDACTED]")
    .replace(/_\|WARNING:-DO-NOT-SHARE-THIS[^\s"'&;]+/g, "[REDACTED_ROBLOSECURITY]")
    .replace(/(authorization\s*:\s*bearer\s+)[^\s;"',]+/gi, "$1[REDACTED]")
    .replace(/(authorization\s*:\s*)[^\r\n]+/gi, "$1[REDACTED]")
    .replace(/((?:set-)?cookie\s*:\s*)[^\r\n]+/gi, "$1[REDACTED]")
    .replace(/(x-csrf-token\s*:\s*)[^\s;"',]+/gi, "$1[REDACTED]");
}

function appendDiagLog(line) {
  if (!DIAG_LOG_PATH) return;
  try {
    if (fs.existsSync(DIAG_LOG_PATH) && fs.statSync(DIAG_LOG_PATH).size > DIAG_MAX_LOG_BYTES) {
      fs.renameSync(DIAG_LOG_PATH, DIAG_LOG_PATH + ".1");
    }
    fs.appendFileSync(DIAG_LOG_PATH, line);
  } catch {}
}

function isInsideDir(baseDir, candidate) {
  return candidate === baseDir || candidate.startsWith(baseDir + path.sep);
}

function isStudioPackPath(rel) {
  return (
    /^studio-[a-z0-9_-]+\.pack\.gz$/i.test(rel) ||
    rel === "DataModelPatch.rbxm" ||
    rel.startsWith("rbx-assets/")
  );
}

function resolveStaticFile(rel) {
  if (rel.startsWith("android/")) {
    const sub = rel.slice("android/".length);
    const full = path.resolve(ANDROID_DIR, sub);
    if (!isInsideDir(ANDROID_DIR, full)) return null;
    try {
      if (fs.existsSync(full) && fs.statSync(full).isFile()) {
        return full;
      }
    } catch {}
    return null;
  }
  const dirs = isStudioPackPath(rel) ? STUDIO_PACKS_DIRS : [DIST];
  for (const baseDir of dirs) {
    const full = path.resolve(baseDir, rel);
    if (!isInsideDir(baseDir, full)) continue;
    try {
      if (fs.existsSync(full) && fs.statSync(full).isFile()) {
        return full;
      }
    } catch {}
  }
  return null;
}

const MIME = {
  ".html": "text/html; charset=utf-8",
  ".js": "application/javascript; charset=utf-8",
  ".mjs": "application/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".wasm": "application/wasm",
  ".png": "image/png",
  ".jpg": "image/jpeg",
  ".svg": "image/svg+xml",
  ".json": "application/json",
  ".webmanifest": "application/manifest+json; charset=utf-8",
  ".gz": "application/octet-stream",
  ".bin": "application/octet-stream",
  ".apk": "application/vnd.android.package-archive",
};

function cacheHeader(urlPath) {
  if (urlPath === "/" || urlPath === "/index.html" || urlPath === "/android/latest.json") {
    // Always fetch fresh index.html and Android update manifest.
    return "no-cache, no-store, must-revalidate";
  }
  if (urlPath.endsWith(".pack.gz") || urlPath === "/DataModelPatch.rbxm") {
    return process.env.PACKS_CACHE_CONTROL || "no-cache";
  }
  // Content-hashed trunk outputs + immutable asset files
  if (
    /-[0-9a-f]{12,}(_bg)?\.(wasm|js|png)$/.test(urlPath) ||
    urlPath.startsWith("/rbx-assets/")
  ) {
    return "public, max-age=31536000, immutable";
  }
  return "public, max-age=3600";
}

const RBX_HOST_RE = /^([a-z0-9-]+\.)+(roblox\.com|rbxcdn\.com)$/i;

async function handleRbxProxy(req, res, rawUrl) {
  // Format: /__rbx/<host>/<path>?<query>
  const rest = rawUrl.slice("/__rbx/".length);
  const slash = rest.indexOf("/");
  const host = (slash === -1 ? rest : rest.slice(0, slash)).toLowerCase();
  const pathAndQuery = slash === -1 ? "/" : rest.slice(slash);
  if (!RBX_HOST_RE.test(host)) {
    res.writeHead(403, { "Content-Type": "text/plain" });
    res.end("Disallowed proxy host");
    return;
  }

  const targetUrl = `https://${host}${pathAndQuery}`;
  const method = (req.method || "GET").toUpperCase();
  let bodyBuf = null;
  if (method !== "GET" && method !== "HEAD") {
    const chunks = [];
    let total = 0;
    for await (const chunk of req) {
      total += chunk.length;
      if (total > 64 * 1024 * 1024) {
        res.writeHead(413);
        res.end("Payload too large");
        return;
      }
      chunks.push(chunk);
    }
    bodyBuf = Buffer.concat(chunks);
  }

  const reqUa = String(req.headers["x-rbx-user-agent"] || "")
    .replace(/[\r\n]+/g, " ")
    .trim()
    .slice(0, 180);
  const allowedUa =
    reqUa.startsWith("RobloxStudio/WinInet") || reqUa.startsWith("Roblox/WinInet")
      ? reqUa
      : host === "gamejoin.roblox.com" || host === "gamepersistence.roblox.com"
        ? "RobloxStudio/WinInet"
        : "Roblox/WinInet";

  const headers = {
    "User-Agent": allowedUa,
    Accept: String(req.headers["accept"] || "*/*"),
  };
  if (req.headers["content-type"]) {
    headers["Content-Type"] = String(req.headers["content-type"]);
  }
  if (req.headers["x-csrf-token"]) {
    headers["x-csrf-token"] = String(req.headers["x-csrf-token"]);
  }
  if (req.headers["robloxctx-authenticated-userid"]) {
    headers["robloxctx-authenticated-userid"] = String(req.headers["robloxctx-authenticated-userid"]).trim();
  }
  // Forward Roblox Studio DataStore / MemoryStore / persistence headers.
  const EXTRA_REQ_HEADERS = [
    "roblox-place-id",
    "roblox-universe-id",
    "requester",
    "playercount",
    "rbx-use-universe-rate-limiting",
    "content-md5",
    "if-match",
    "if-none-match",
  ];
  for (const h of EXTRA_REQ_HEADERS) {
    if (req.headers[h] != null) {
      headers[h] = String(req.headers[h]);
    }
  }
  for (const [k, v] of Object.entries(req.headers)) {
    if (k.startsWith("roblox-object-") && v != null) {
      headers[k] = String(v);
    }
  }
  if (req.headers["x-rbx-cookie"]) {
    headers["Cookie"] = `.ROBLOSECURITY=${String(req.headers["x-rbx-cookie"]).trim()}`;
  }

  try {
    const upstream = await fetch(targetUrl, {
      method,
      headers,
      body: bodyBuf && bodyBuf.length > 0 ? bodyBuf : method === "POST" ? "" : undefined,
      redirect: "follow",
    });

    const outHeaders = {
      "Cache-Control": "no-store",
    };
    const ct = upstream.headers.get("content-type");
    if (ct) outHeaders["Content-Type"] = ct;
    const csrf = upstream.headers.get("x-csrf-token");
    if (csrf) outHeaders["x-csrf-token"] = csrf;
    const chal = upstream.headers.get("rblx-challenge-id");
    if (chal) outHeaders["rblx-challenge-id"] = chal;
    const verNum = upstream.headers.get("roblox-assetversionnumber");
    if (verNum) outHeaders["roblox-assetversionnumber"] = verNum;
    for (const [k, v] of upstream.headers.entries()) {
      const kl = k.toLowerCase();
      if (
        kl === "etag" ||
        kl === "content-md5" ||
        kl === "retry-after" ||
        kl.startsWith("roblox-object-")
      ) {
        outHeaders[kl] = v;
      }
    }

    const setCookies =
      typeof upstream.headers.getSetCookie === "function"
        ? upstream.headers.getSetCookie()
        : (upstream.headers.get("set-cookie") || "").split(/,(?=[^;]+=)/);
    for (const c of setCookies) {
      const m = /^\s*\.ROBLOSECURITY=([^;]+)/.exec(c);
      if (m && m[1] && m[1].trim()) {
        outHeaders["x-rbx-set-cookie"] = m[1].trim();
        break;
      }
    }

    const bytes = Buffer.from(await upstream.arrayBuffer());
    outHeaders["Content-Length"] = bytes.length;
    res.writeHead(upstream.status, outHeaders);
    res.end(bytes);
  } catch (err) {
    res.writeHead(502, { "Content-Type": "text/plain" });
    res.end(`Roblox proxy error: ${err?.message || err}`);
  }
}

const mcpRelay = createMcpRelay({
  publicOrigin: process.env.MCP_PUBLIC_ORIGIN || undefined,
});
const rbxWsRelay = createRbxWsRelay();

function handle(req, res) {
  const rawUrl = req.url || "/";
  const urlPath = decodeURIComponent(rawUrl.split("?")[0]);
  if (
    urlPath.startsWith("/__mcp/") ||
    urlPath === "/__mcp_health" ||
    urlPath.startsWith("/__mcp_oauth/") ||
    urlPath.startsWith("/.well-known/oauth-") ||
    urlPath === "/.well-known/openid-configuration"
  ) {
    mcpRelay.handleHttp(req, res).catch((err) => {
      if (!res.headersSent) {
        res.writeHead(500, { "Content-Type": "text/plain" });
        res.end(`MCP relay error: ${err?.message || err}`);
      }
    });
    return;
  }
  if (urlPath === "/__health" || urlPath === "/__rbx_health") {
    res.writeHead(200, { "Content-Type": "text/plain; charset=utf-8", "Cache-Control": "no-store" });
    res.end("ok\n");
    return;
  }
  if ((req.method === "GET" || req.method === "HEAD") && urlPath === "/rbx-assets/index.json") {
    const idSet = new Set();
    for (const root of STUDIO_PACKS_DIRS) {
      const dir = path.join(root, "rbx-assets");
      try {
        for (const name of fs.readdirSync(dir)) {
          const m = /^(\d+)\.bin$/.exec(name);
          if (m) idSet.add(Number(m[1]));
        }
      } catch {}
    }
    const payload = Buffer.from(JSON.stringify([...idSet]));
    res.writeHead(200, {
      "Content-Type": "application/json; charset=utf-8",
      "Cache-Control": "no-cache",
      "Content-Length": payload.length,
    });
    res.end(req.method === "HEAD" ? undefined : payload);
    return;
  }
  if (rawUrl.startsWith("/__rbx/")) {
    handleRbxProxy(req, res, rawUrl);
    return;
  }
  if (req.method === "POST" && (urlPath === "/__diag" || urlPath === "/__debug_log")) {
    const clientIp =
      String(req.headers["cf-connecting-ip"] || req.headers["x-forwarded-for"] || req.socket.remoteAddress || "")
        .split(",")[0]
        .trim() || "unknown";
    if (!diagAllow(clientIp)) {
      res.writeHead(429);
      res.end();
      return;
    }
    const isDebugLog = urlPath === "/__debug_log";
    const maxBytes = isDebugLog ? DEBUG_LOG_MAX_BYTES : DIAG_MAX_BYTES;
    const maxLines = isDebugLog ? DEBUG_LOG_MAX_LINES : DIAG_MAX_LINES;
    const chunks = [];
    let totalBytes = 0;
    req.on("data", (chunk) => {
      if (totalBytes < maxBytes) {
        const buf = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk);
        const take = buf.length <= maxBytes - totalBytes ? buf : buf.subarray(0, maxBytes - totalBytes);
        chunks.push(take);
        totalBytes += take.length;
      }
    });
    req.on("end", () => {
      const body = Buffer.concat(chunks).toString("utf8");
      const clean = scrubSecrets(body.trim());
      if (clean) {
        const tag = isDebugLog ? "debug" : "diag";
        const ts = new Date().toISOString();
        const out = clean
          .split(/\r?\n/)
          .filter(Boolean)
          .slice(0, maxLines)
          .map((l) => `[${tag} ${ts}] ${l.slice(0, 1500)}\n`)
          .join("");
        process.stdout.write(out);
        appendDiagLog(out);
      }
      res.writeHead(204);
      res.end();
    });
    return;
  }
  if (req.method !== "GET" && req.method !== "HEAD") {
    res.writeHead(405);
    res.end();
    return;
  }
  if (urlPath === "/android" || urlPath === "/android/" || urlPath === "/android/latest.apk") {
    try {
      const manifest = JSON.parse(fs.readFileSync(path.join(ANDROID_DIR, "latest.json"), "utf8"));
      const rawTarget = manifest?.apks?.["arm64-v8a"]?.url || manifest?.page || manifest?.url;
      const target = typeof rawTarget === "string" && rawTarget.trim() ? rawTarget.trim() : null;
      if (target) {
        res.writeHead(302, {
          Location: target,
          "Cache-Control": "no-cache, no-store, must-revalidate",
        });
        res.end();
        return;
      }
    } catch {}
    res.writeHead(404, { "Content-Type": "text/plain; charset=utf-8" });
    res.end("No Android APK published yet");
    return;
  }
  const rel = urlPath === "/" ? "index.html" : urlPath.replace(/^\/+/, "");
  const full = resolveStaticFile(rel);
  if (!full) {
    res.writeHead(404);
    res.end("Not found");
    return;
  }

  const ext = path.extname(full).toLowerCase();
  const contentType = MIME[ext] || "application/octet-stream";
  const ae = String(req.headers["accept-encoding"] || "");

  let servePath = full;
  let encoding = null;
  if (ext !== ".gz" && ext !== ".png" && ext !== ".jpg" && ext !== ".apk") {
    if (ae.includes("br") && fs.existsSync(full + ".br")) {
      servePath = full + ".br";
      encoding = "br";
    } else if (ae.includes("gzip") && fs.existsSync(full + ".gz")) {
      servePath = full + ".gz";
      encoding = "gzip";
    }
  }

  const stat = fs.statSync(servePath);
  const etag = `"${stat.size.toString(16)}-${Math.floor(stat.mtimeMs).toString(16)}"`;
  if (req.headers["if-none-match"] === etag) {
    res.writeHead(304, { ETag: etag, "Cache-Control": cacheHeader(urlPath) });
    res.end();
    return;
  }

  const headers = {
    "Content-Type": contentType,
    "Content-Length": stat.size,
    "Cache-Control": cacheHeader(urlPath),
    ETag: etag,
    Vary: "Accept-Encoding",
  };
  if (encoding) {
    headers["Content-Encoding"] = encoding;
    headers["X-Uncompressed-Length"] = fs.statSync(full).size;
  }

  res.writeHead(200, headers);
  if (req.method === "HEAD") {
    res.end();
    return;
  }
  fs.createReadStream(servePath).pipe(res);
}

for (const host of HOSTS) {
  const srv = http.createServer(handle);
  attachUdpRelay(srv, {
    onLog: (msg) => {
      const line = `[relay ${new Date().toISOString()}] ${msg}\n`;
      process.stdout.write(line);
      appendDiagLog(line);
    },
  });
  srv.on("upgrade", (req, socket, head) => {
    if (rbxWsRelay.handleUpgrade(req, socket, head)) return;
    mcpRelay.handleUpgrade(req, socket, head);
  });
  srv.listen(PORT, host, () => {
    console.log(`[rustudio-web] serving ${DIST} on http://${host}:${PORT} (br/gzip + immutable cache + /__tc_udp + /__mcp + /__rbx_ws relay)`);
  });
}
