import { DurableObject } from "cloudflare:workers";

import LANDING_HTML from "../../web/index.html";
import INSTALL_SH from "../../web/install.sh";

export interface Env {
  RELEASES: R2Bucket;
  MATCHMAKER: DurableObjectNamespace<MatchmakerDO>;
  ROOM: DurableObjectNamespace<RoomDO>;
  X_CLIENT_ID?: string;
  X_CLIENT_SECRET?: string;
  AUTH_SECRET?: string;
  CLIENT_KEY?: string;
  /** Optional secret bearer token protecting `/admin/metrics`, `/admin/reports`, and `/admin/ban`. */
  ADMIN_KEY?: string;
  /** Optional server-side kill switch: when set, pauses/sunsets all endpoints cleanly without a redeploy. */
  SHUTDOWN_MESSAGE?: string;
}

interface MetricsBucket {
  page_views: number;
  install_sh: number;
  downloads: number;
  downloads_by_platform: Record<string, number>;
  logins: number;
  new_users: number;
  matches: number;
  matches_mutual: number;
  matches_fof: number;
  matches_stranger: number;
  skips: number;
  blocks: number;
  reports: number;
  peak_online: number;
}

function emptyMetrics(): MetricsBucket {
  return {
    page_views: 0,
    install_sh: 0,
    downloads: 0,
    downloads_by_platform: {},
    logins: 0,
    new_users: 0,
    matches: 0,
    matches_mutual: 0,
    matches_fof: 0,
    matches_stranger: 0,
    skips: 0,
    blocks: 0,
    reports: 0,
    peak_online: 0,
  };
}

function utcDayKey(offsetDays = 0): string {
  const d = new Date(Date.now() - offsetDays * 86_400_000);
  return d.toISOString().slice(0, 10);
}

async function isAdminAuthorized(request: Request, env: Env): Promise<boolean> {
  const key = env.ADMIN_KEY?.trim();
  if (!key) return false;
  const auth = request.headers.get("authorization") ?? "";
  if (!auth.startsWith("Bearer ")) return false;
  const provided = auth.slice(7).trim();
  if (!provided) return false;
  const enc = new TextEncoder();
  const [a, b] = await Promise.all([
    crypto.subtle.digest("SHA-256", enc.encode(key)),
    crypto.subtle.digest("SHA-256", enc.encode(provided)),
  ]);
  const va = new Uint8Array(a);
  const vb = new Uint8Array(b);
  let diff = 0;
  for (let i = 0; i < va.length; i++) diff |= va[i] ^ vb[i];
  return diff === 0;
}

function trackMetric(env: Env, event: string, platform?: string): Promise<void> {
  const id = env.MATCHMAKER.idFromName("global-v1");
  const stub = env.MATCHMAKER.get(id);
  return stub
    .fetch("https://internal/_metric", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ event, platform }),
    })
    .then(() => undefined)
    .catch(() => undefined);
}

type QueueKind = "global" | "mutuals" | "fof";
type RoomRole = "caller" | "callee";

const MIN_PROTOCOL_VERSION = 3;
const MAX_CONNS_PER_IP = 5;
const MAX_AUTH_PER_IP_PER_MIN = 10;
const MAX_BINARY_PER_SEC = 75;
const MAX_JSON_PER_SEC = 12;
const MAX_ENCRYPTED_FRAME_BYTES = 64 * 1024;
const MAX_JSON_MSG_BYTES = 24 * 1024;
const OAUTH_TTL_MS = 10 * 60 * 1000;
const EXCHANGE_CODE_TTL_MS = 60 * 1000;
const ROOM_TOKEN_TTL_MS = 2 * 60 * 1000;
const SKIP_COOLDOWN_MS = 15_000; // Prevents instant re-match loops when only 2 peers are in a room
const SKIP_MIN_INTERVAL_MS = 1_500; // Prevents 12/s skip-churn bots
const MAX_RECENT_SKIPS = 5;
const HANDSHAKE_TIMEOUT_MS = 10_000; // Closes unauthenticated sockets that never send `join`
const MAX_REPORTS_PER_USER = 50;
const MAX_GRAPH_HANDLES = 3000; // <= ~54 KB per DO storage key (well below 128 KB limit)
const MAX_CACHED_GRAPHS = 1500; // Keeps MatchmakerDO well inside its 128 MB isolate RAM limit
const STATS_BROADCAST_INTERVAL_MS = 2000;

const SECURITY_HEADERS: Record<string, string> = {
  "strict-transport-security": "max-age=31536000; includeSubDomains",
  "x-content-type-options": "nosniff",
  "x-frame-options": "DENY",
  "referrer-policy": "no-referrer",
  "permissions-policy": "camera=(), microphone=(), geolocation=()",
};

/** Small scalar-only WebSocket attachment (always < 400 bytes, well under DO's 2,048-byte limit). */
interface PeerMeta {
  id: string;
  ip: string;
  nonce: string;
  connectedAt: number;
  authed: boolean;
  userId: string | null;
  queue: QueueKind;
  waiting: boolean;
  handle: string | null;
  roomId: string | null;
  partnerId: string | null;
  lastPeer: string | null;
  lastPeerUntil: number;
  lastRoomId: string | null;
  lastPartnerUserId: string | null;
}

/** In-memory O(1) social graph for active users (persisted in DO storage, never in WS attachments). */
interface PeerGraph {
  following: Set<string>;
  mutuals: Set<string>;
}

/** Legacy combined storage shape (kept for seamless migration of existing signed-in users). */
interface LegacyStoredGraph {
  id: string;
  following: string[];
  mutuals: string[];
  updatedAt: number;
}

interface OAuthPending {
  verifier: string;
  port: number;
  nonce: string;
  createdAt: number;
}

interface ExchangePending {
  token: string;
  handle: string;
  mutuals: number;
  createdAt: number;
}

interface RateWindow {
  second: number;
  binaryCount: number;
  jsonCount: number;
}

type ClientMsg =
  | {
      type: "join";
      protocol?: number;
      queue?: QueueKind;
      token?: string | null;
      proof?: string | null;
    }
  | { type: "key_exchange"; room_id: string; pub_key: string }
  | { type: "skip" }
  | { type: "block"; room_id?: string | null }
  | { type: "report"; reason?: string | null; room_id?: string | null }
  | { type: "leave" };

function normalizeHandle(h?: string | null): string | null {
  if (!h) return null;
  const norm = h.trim().replace(/^@+/, "").toLowerCase();
  if (!/^[a-z0-9_]{1,15}$/.test(norm)) return null;
  return norm;
}

function isValidPqKexPayload(s: unknown): s is string {
  if (typeof s !== "string" || s.length < 64 || s.length > 20_000) return false;
  return /^[A-Za-z0-9+/=_-]+$/.test(s);
}

function b64url(bytes: Uint8Array): string {
  let bin = "";
  for (const b of bytes) bin += String.fromCharCode(b);
  return btoa(bin).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

function b64urlDecode(s: string): Uint8Array {
  const clean = s.replace(/-/g, "+").replace(/_/g, "/").replace(/=+$/, "");
  const pad = clean.length % 4 === 0 ? "" : "=".repeat(4 - (clean.length % 4));
  const bin = atob(clean + pad);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

async function sha256B64Url(input: string): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(input));
  return b64url(new Uint8Array(digest));
}

async function verifyHmac(secret: string, message: string, sigB64Url: string): Promise<boolean> {
  try {
    const key = await crypto.subtle.importKey(
      "raw",
      new TextEncoder().encode(secret),
      { name: "HMAC", hash: "SHA-256" },
      false,
      ["verify"],
    );
    return await crypto.subtle.verify(
      "HMAC",
      key,
      b64urlDecode(sigB64Url),
      new TextEncoder().encode(message),
    );
  } catch {
    return false;
  }
}

async function signToken(
  secret: string,
  payload: { handle: string; user_id: string; exp: number },
): Promise<string> {
  const body = b64url(new TextEncoder().encode(JSON.stringify(payload)));
  const key = await crypto.subtle.importKey(
    "raw",
    new TextEncoder().encode(secret),
    { name: "HMAC", hash: "SHA-256" },
    false,
    ["sign"],
  );
  const sig = await crypto.subtle.sign("HMAC", key, new TextEncoder().encode(body));
  return `v1.${body}.${b64url(new Uint8Array(sig))}`;
}

async function verifyToken(
  secret: string | undefined,
  token: string | null | undefined,
): Promise<{ handle: string; user_id: string } | null> {
  if (!secret || !token) return null;
  const parts = token.split(".");
  if (parts.length !== 3 || parts[0] !== "v1") return null;
  const [, body, sig] = parts;
  const ok = await verifyHmac(secret, body, sig);
  if (!ok) return null;
  try {
    const parsed = JSON.parse(new TextDecoder().decode(b64urlDecode(body))) as {
      handle?: string;
      user_id?: string;
      exp?: number;
    };
    const handle = normalizeHandle(parsed.handle);
    if (!handle || !parsed.user_id || !parsed.exp) return null;
    if (Date.now() > parsed.exp) return null;
    return { handle, user_id: parsed.user_id };
  } catch {
    return null;
  }
}

async function fetchXHandleList(
  accessToken: string,
  endpoint: string,
  maxPages = 3,
): Promise<{ handles: string[]; ok: boolean }> {
  const handles: string[] = [];
  let nextToken: string | undefined;
  for (let page = 0; page < maxPages; page++) {
    const url = new URL(endpoint);
    url.searchParams.set("max_results", "1000");
    if (nextToken) url.searchParams.set("pagination_token", nextToken);
    const res = await fetch(url.toString(), {
      headers: { Authorization: `Bearer ${accessToken}` },
    });
    if (!res.ok) return { handles, ok: false };
    const data = (await res.json()) as {
      data?: Array<{ username?: string }>;
      meta?: { next_token?: string };
    };
    for (const u of data.data ?? []) {
      const h = normalizeHandle(u.username);
      if (h) handles.push(h);
    }
    nextToken = data.meta?.next_token;
    if (!nextToken) break;
  }
  return { handles, ok: true };
}

async function signRoomToken(
  secret: string | undefined,
  roomId: string,
  role: RoomRole,
): Promise<string | null> {
  if (!secret) return null;
  const payload = { room_id: roomId, role, exp: Date.now() + ROOM_TOKEN_TTL_MS };
  const body = b64url(new TextEncoder().encode(JSON.stringify(payload)));
  const key = await crypto.subtle.importKey(
    "raw",
    new TextEncoder().encode(secret),
    { name: "HMAC", hash: "SHA-256" },
    false,
    ["sign"],
  );
  const sig = await crypto.subtle.sign("HMAC", key, new TextEncoder().encode(body));
  return `r1.${body}.${b64url(new Uint8Array(sig))}`;
}

async function verifyRoomToken(
  secret: string | undefined,
  token: string | null | undefined,
  expectedRoomId: string,
): Promise<RoomRole | null> {
  if (!secret || !token) return null;
  const parts = token.split(".");
  if (parts.length !== 3 || parts[0] !== "r1") return null;
  const [, body, sig] = parts;
  const ok = await verifyHmac(secret, body, sig);
  if (!ok) return null;
  try {
    const parsed = JSON.parse(new TextDecoder().decode(b64urlDecode(body))) as {
      room_id?: string;
      role?: string;
      exp?: number;
    };
    if (
      parsed.room_id !== expectedRoomId ||
      (parsed.role !== "caller" && parsed.role !== "callee") ||
      !parsed.exp ||
      Date.now() > parsed.exp
    ) {
      return null;
    }
    return parsed.role;
  } catch {
    return null;
  }
}

function escapeHtml(s: string): string {
  return s
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}

function handleShutdownResponse(request: Request, url: URL, message: string): Response {
  if (url.pathname === "/health") {
    return new Response("ok\n", {
      headers: { ...SECURITY_HEADERS, "content-type": "text/plain" },
    });
  }
  if (url.pathname === "/stats") {
    return Response.json(
      { online: 0, waiting: 0, shutdown: true },
      { headers: { ...SECURITY_HEADERS, "cache-control": "no-store" } },
    );
  }
  if (url.pathname === "/ws" || url.pathname.startsWith("/room/")) {
    if (request.headers.get("Upgrade")?.toLowerCase() === "websocket") {
      const pair = new WebSocketPair();
      const [client, server] = Object.values(pair);
      server.accept();
      try {
        server.send(JSON.stringify({ type: "error", message }));
        server.close(4010, "Service unavailable");
      } catch {}
      return new Response(null, { status: 101, webSocket: client });
    }
    return new Response(`${message}\n`, {
      status: 503,
      headers: { ...SECURITY_HEADERS, "content-type": "text/plain; charset=utf-8" },
    });
  }
  if (url.pathname === "/install.sh" || url.pathname.startsWith("/dl/")) {
    return new Response(`${message}\n`, {
      status: 410,
      headers: {
        ...SECURITY_HEADERS,
        "content-type": "text/plain; charset=utf-8",
        "cache-control": "no-store",
      },
    });
  }
  const safeMsg = escapeHtml(message);
  const html = `<!doctype html><html lang="en"><head><meta charset="utf-8" />\
<meta name="viewport" content="width=device-width, initial-scale=1" />\
<title>termegle</title><style>\
body{margin:0;min-height:100vh;display:flex;align-items:center;background:#fff;color:#111;\
font-family:ui-monospace,"SF Mono",Menlo,Monaco,Consolas,monospace;font-size:14px;line-height:1.7}\
main{width:100%;max-width:600px;margin:0 auto;padding:3.5rem 1.5rem}\
h1{margin:0 0 1.25rem;padding-bottom:.6rem;border-bottom:1px solid #e5e5e5;font-size:1.2rem;font-weight:600;letter-spacing:.04em}\
p{margin:0 0 1rem;color:#111}.muted{color:#595959;font-size:13px}\
code{background:#fafafa;border:1px solid #e5e5e5;padding:.15rem .4rem}\
</style></head><body><main>\
<h1>termegle</h1>\
<p>${safeMsg}</p>\
<p class="muted">Offline camera preview still works anytime with <code>termegle --local</code>.</p>\
</main></body></html>`;
  return new Response(html, {
    status: 503,
    headers: {
      ...SECURITY_HEADERS,
      "content-type": "text/html; charset=utf-8",
      "cache-control": "no-store",
    },
  });
}

export default {
  async fetch(request: Request, env: Env, ctx: ExecutionContext): Promise<Response> {
    const url = new URL(request.url);

    // Admin endpoints remain accessible even when SHUTDOWN_MESSAGE is active.
    if (
      url.pathname === "/admin/metrics" ||
      url.pathname === "/admin/reports" ||
      url.pathname === "/admin/ban"
    ) {
      if (!(await isAdminAuthorized(request, env))) {
        return new Response("Unauthorized\n", {
          status: 401,
          headers: { ...SECURITY_HEADERS, "cache-control": "no-store" },
        });
      }
      const id = env.MATCHMAKER.idFromName("global-v1");
      const stub = env.MATCHMAKER.get(id);
      return stub.fetch(request);
    }

    const shutdownMsg = env.SHUTDOWN_MESSAGE?.trim();
    if (shutdownMsg) {
      return handleShutdownResponse(request, url, shutdownMsg);
    }

    if (url.pathname === "/" || url.pathname === "/index.html") {
      if (request.method === "GET") {
        ctx.waitUntil(trackMetric(env, "page_view"));
      }
      return new Response(LANDING_HTML, {
        headers: {
          ...SECURITY_HEADERS,
          "content-type": "text/html; charset=utf-8",
          "content-security-policy":
            "default-src 'self'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; frame-ancestors 'none'",
        },
      });
    }
    if (url.pathname === "/install.sh") {
      if (request.method === "GET") {
        ctx.waitUntil(trackMetric(env, "install_sh"));
      }
      return new Response(INSTALL_SH, {
        headers: {
          ...SECURITY_HEADERS,
          "content-type": "text/plain; charset=utf-8",
          "cache-control": "no-store",
        },
      });
    }
    const asset = /^\/dl\/(termegle-(?:linux|macos)-(?:arm64|x86_64)(?:\.sha256)?)$/.exec(
      url.pathname,
    );
    if (asset && (request.method === "GET" || request.method === "HEAD")) {
      const latest = await env.RELEASES.get("latest");
      const version = (await latest?.text())?.trim();
      if (version && !/^v[0-9]+\.[0-9]+\.[0-9]+$/.test(version)) {
        return new Response("Invalid release pointer", { status: 503, headers: SECURITY_HEADERS });
      }
      const key = version ? `releases/${version}/${asset[1]}` : asset[1];
      const object = await env.RELEASES.get(key);
      if (!object) return new Response("Release not found", { status: 404, headers: SECURITY_HEADERS });
      if (request.method === "GET" && !asset[1].endsWith(".sha256")) {
        const platform = asset[1].replace(/^termegle-/, "");
        ctx.waitUntil(trackMetric(env, "download", platform));
      }
      return new Response(request.method === "HEAD" ? null : object.body, {
        headers: {
          ...SECURITY_HEADERS,
          "content-type": key.endsWith(".sha256") ? "text/plain" : "application/octet-stream",
          "content-disposition": `attachment; filename="${asset[1]}"`,
          "content-length": String(object.size),
          "cache-control": "no-store",
        },
      });
    }
    if (url.pathname === "/health") {
      return new Response("ok\n", {
        headers: { ...SECURITY_HEADERS, "content-type": "text/plain" },
      });
    }
    const roomMatch = /^\/room\/([0-9a-f-]{36})$/.exec(url.pathname);
    if (roomMatch) {
      if (request.headers.get("Upgrade")?.toLowerCase() !== "websocket") {
        return new Response("Expected WebSocket upgrade", { status: 426, headers: SECURITY_HEADERS });
      }
      const roomId = roomMatch[1];
      const token = url.searchParams.get("token");
      const role = await verifyRoomToken(env.AUTH_SECRET, token, roomId);
      if (!role) {
        return new Response("Invalid or expired room token", { status: 403, headers: SECURITY_HEADERS });
      }
      const stub = env.ROOM.get(env.ROOM.idFromName(roomId));
      const fwdHeaders = new Headers(request.headers);
      fwdHeaders.set("x-termegle-role", role);
      const fwd = new Request(request, { headers: fwdHeaders });
      return stub.fetch(fwd);
    }
    if (
      url.pathname === "/ws" ||
      url.pathname === "/stats" ||
      url.pathname === "/auth/x" ||
      url.pathname === "/auth/x/callback" ||
      url.pathname === "/auth/x/exchange"
    ) {
      const id = env.MATCHMAKER.idFromName("global-v1");
      const stub = env.MATCHMAKER.get(id);
      return stub.fetch(request);
    }

    return new Response("not found\n", { status: 404, headers: SECURITY_HEADERS });
  },
};

/**
 * Per-call E2EE binary media relay Durable Object (`env.ROOM.idFromName(roomId)`).
 *
 * Keeps heavy video/audio frame traffic (~140 binary messages/sec per call) completely off
 * the global MatchmakerDO so Termegle scales horizontally to thousands of concurrent calls.
 */
export class RoomDO extends DurableObject<Env> {
  private sockets = new Map<RoomRole, WebSocket>();
  private rates = new Map<RoomRole, { second: number; count: number }>();

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    this.ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair("ping", "pong"));
    for (const ws of this.ctx.getWebSockets()) {
      const att = ws.deserializeAttachment() as { role?: RoomRole } | null;
      if (att?.role === "caller" || att?.role === "callee") {
        this.sockets.set(att.role, ws);
      }
    }
  }

  async fetch(request: Request): Promise<Response> {
    const url = new URL(request.url);
    if (url.pathname === "/_close" && request.method === "POST") {
      for (const ws of this.sockets.values()) {
        try {
          ws.close(4000, "Room closed");
        } catch {}
      }
      this.sockets.clear();
      this.rates.clear();
      return new Response("ok\n", { headers: SECURITY_HEADERS });
    }
    if (request.headers.get("Upgrade")?.toLowerCase() !== "websocket") {
      return new Response("Expected WebSocket upgrade", { status: 426, headers: SECURITY_HEADERS });
    }
    const roleHeader = request.headers.get("x-termegle-role");
    if (roleHeader !== "caller" && roleHeader !== "callee") {
      return new Response("Forbidden", { status: 403, headers: SECURITY_HEADERS });
    }
    const role: RoomRole = roleHeader;

    const prev = this.sockets.get(role);
    if (prev) {
      try {
        prev.close(4005, "Replaced");
      } catch {}
    }

    const pair = new WebSocketPair();
    const [client, server] = Object.values(pair);
    this.ctx.acceptWebSocket(server);
    server.serializeAttachment({ role });
    this.sockets.set(role, server);
    return new Response(null, { status: 101, webSocket: client });
  }

  private allowBinary(role: RoomRole): boolean {
    const sec = Math.floor(Date.now() / 1000);
    let w = this.rates.get(role);
    if (!w || w.second !== sec) {
      w = { second: sec, count: 0 };
      this.rates.set(role, w);
    }
    if (w.count >= MAX_BINARY_PER_SEC) return false;
    w.count++;
    return true;
  }

  async webSocketMessage(ws: WebSocket, message: string | ArrayBuffer): Promise<void> {
    if (typeof message === "string") return;
    const att = ws.deserializeAttachment() as { role?: RoomRole } | null;
    const role = att?.role;
    if (role !== "caller" && role !== "callee") return;
    if (!this.allowBinary(role)) return;
    if (message.byteLength < 26 || message.byteLength > MAX_ENCRYPTED_FRAME_BYTES) return;
    const kind = new Uint8Array(message, 0, 1)[0];
    if (kind !== 3) return; // E2EE ciphertext frames (0x03) only.

    const other: RoomRole = role === "caller" ? "callee" : "caller";
    const partner = this.sockets.get(other);
    if (!partner) return;
    try {
      partner.send(message);
    } catch {
      this.sockets.delete(other);
      this.rates.delete(other);
    }
  }

  async webSocketClose(ws: WebSocket): Promise<void> {
    const att = ws.deserializeAttachment() as { role?: RoomRole } | null;
    if (att?.role && this.sockets.get(att.role) === ws) {
      this.sockets.delete(att.role);
      this.rates.delete(att.role);
      // Close the partner socket too so a departed room can never linger as an orphaned relay.
      const other: RoomRole = att.role === "caller" ? "callee" : "caller";
      const partner = this.sockets.get(other);
      if (partner) {
        this.sockets.delete(other);
        this.rates.delete(other);
        try {
          partner.close(4000, "Peer left");
        } catch {}
      }
    }
  }

  async webSocketError(ws: WebSocket): Promise<void> {
    await this.webSocketClose(ws);
  }
}

/**
 * Hibernation-safe Matchmaker, E2EE Relay & Moderation Durable Object.
 *
 * Security invariants:
 * - Client attestation challenge-response (`HMAC-SHA256(CLIENT_KEY, "termegle-v2:" + nonce + ":" + token)`)
 * - Mandatory X OAuth token for ALL rooms (`global`, `mutuals`, `fof`)
 * - Per-IP connection & OAuth rate limits + per-socket packet rate limits
 * - E2EE-only binary relay (`0x03` ciphertext frames) + validated PQ hybrid (HQC-192 + ML-KEM-768) key exchange
 * - Persistent user_id blocklists (`b`) and report logging (`r`, no auto-ban)
 */
export class MatchmakerDO extends DurableObject<Env> {
  private sockets = new Map<string, WebSocket>();
  private peers = new Map<string, PeerMeta>();
  private graphs = new Map<string, PeerGraph>();
  /** Kept separate from `graphs` so active users' blocklists are NEVER evicted under load. */
  private blocks = new Map<string, Set<string>>();
  private lastSkipAt = new Map<string, number>();
  private recentSkips = new Map<string, Map<string, number>>();
  private rates = new Map<string, RateWindow>();
  private authHits = new Map<string, { minute: number; count: number }>();
  private waitingQueue: string[] = [];
  private rooms = new Map<string, [string, string]>();
  private lastStatsBroadcastMs = 0;
  private metricsAll: MetricsBucket = emptyMetrics();
  private metricsDayKey = utcDayKey();
  private metricsToday: MetricsBucket = emptyMetrics();
  private metricsDirty = false;
  private lastMetricsFlushMs = 0;

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    // Allow lightweight keepalive pings without waking a hibernated Durable Object.
    this.ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair("ping", "pong"));

    const userIdsToLoad = new Set<string>();
    for (const ws of this.ctx.getWebSockets()) {
      const meta = ws.deserializeAttachment() as PeerMeta | null;
      if (meta?.id) {
        this.sockets.set(meta.id, ws);
        this.peers.set(meta.id, meta);
        if (meta.userId) userIdsToLoad.add(meta.userId);
        if (meta.roomId && meta.partnerId && !this.rooms.has(meta.roomId)) {
          this.rooms.set(meta.roomId, [meta.id, meta.partnerId]);
        } else if (meta.waiting && meta.authed) {
          this.pushQueue(meta.id);
        }
      }
    }

    this.ctx.blockConcurrencyWhile(async () => {
      const [storedAll, storedToday] = await Promise.all([
        this.ctx.storage.get<MetricsBucket>("metrics:all"),
        this.ctx.storage.get<MetricsBucket>(`metrics:day:${this.metricsDayKey}`),
        ...[...userIdsToLoad].map((uid) => this.loadGraph(uid)),
      ]);
      if (storedAll) this.metricsAll = { ...emptyMetrics(), ...storedAll };
      if (storedToday) this.metricsToday = { ...emptyMetrics(), ...storedToday };
    });
  }

  private async ensureCurrentDayMetrics() {
    const today = utcDayKey();
    if (today === this.metricsDayKey) return;
    if (this.metricsDirty) {
      await this.flushMetrics(true);
    }
    this.metricsDayKey = today;
    const stored = await this.ctx.storage.get<MetricsBucket>(`metrics:day:${today}`);
    this.metricsToday = stored ? { ...emptyMetrics(), ...stored } : emptyMetrics();
  }

  private async flushMetrics(force = false) {
    if (!this.metricsDirty) return;
    const now = Date.now();
    if (!force && now - this.lastMetricsFlushMs < 5000) return;
    this.metricsDirty = false;
    this.lastMetricsFlushMs = now;
    await Promise.all([
      this.ctx.storage.put("metrics:all", this.metricsAll),
      this.ctx.storage.put(`metrics:day:${this.metricsDayKey}`, this.metricsToday),
    ]);
  }

  private async recordMetric(
    mutate: (b: MetricsBucket) => void,
    flushImmediately = false,
  ) {
    await this.ensureCurrentDayMetrics();
    mutate(this.metricsAll);
    mutate(this.metricsToday);
    this.metricsDirty = true;
    await this.flushMetrics(flushImmediately);
  }

  private recordOnlinePeak() {
    const online = [...this.peers.values()].filter((p) => p.authed).length;
    if (online > this.metricsAll.peak_online || online > this.metricsToday.peak_online) {
      void this.recordMetric((b) => {
        if (online > b.peak_online) b.peak_online = online;
      });
    }
  }

  private async loadGraph(userId: string): Promise<PeerGraph> {
    const [followingList, mutualsList, blockedList] = await Promise.all([
      this.ctx.storage.get<string[]>(`graph:f:${userId}`),
      this.ctx.storage.get<string[]>(`graph:m:${userId}`),
      this.ctx.storage.get<string[]>(`blocks:${userId}`),
    ]);
    let following = followingList;
    let mutuals = mutualsList;
    if (!following && !mutuals) {
      const legacy = await this.ctx.storage.get<LegacyStoredGraph>(`graph:${userId}`);
      if (legacy) {
        following = legacy.following;
        mutuals = legacy.mutuals;
      }
    }
    const g: PeerGraph = {
      following: new Set(following ?? []),
      mutuals: new Set(mutuals ?? []),
    };
    this.blocks.set(userId, new Set(blockedList ?? []));
    this.graphs.delete(userId);
    this.graphs.set(userId, g);
    this.evictIdleGraphs();
    return g;
  }

  /** Keeps in-memory graph cache bounded when thousands of users are concurrently in calls. */
  private evictIdleGraphs() {
    if (this.graphs.size <= MAX_CACHED_GRAPHS) return;
    const waitingUsers = new Set<string>();
    for (const cid of this.waitingQueue) {
      const uid = this.peers.get(cid)?.userId;
      if (uid) waitingUsers.add(uid);
    }
    for (const uid of this.graphs.keys()) {
      if (this.graphs.size <= MAX_CACHED_GRAPHS) break;
      if (!waitingUsers.has(uid)) {
        this.graphs.delete(uid);
      }
    }
  }

  async fetch(request: Request): Promise<Response> {
    const url = new URL(request.url);
    const ip = request.headers.get("cf-connecting-ip") ?? "unknown";

    if (url.pathname === "/_metric" && request.method === "POST") {
      try {
        const body = (await request.json()) as { event?: string; platform?: string };
        if (body.event === "page_view") {
          await this.recordMetric((b) => {
            b.page_views++;
          });
        } else if (body.event === "install_sh") {
          await this.recordMetric((b) => {
            b.install_sh++;
          });
        } else if (body.event === "download" && body.platform) {
          const plat = body.platform.slice(0, 32);
          await this.recordMetric((b) => {
            b.downloads++;
            b.downloads_by_platform[plat] = (b.downloads_by_platform[plat] ?? 0) + 1;
          });
        }
      } catch {}
      return new Response("ok\n", { headers: SECURITY_HEADERS });
    }

    if (url.pathname === "/admin/metrics") {
      return this.handleAdminMetrics(url);
    }
    if (url.pathname === "/admin/reports") {
      return this.handleAdminReports(url);
    }
    if (url.pathname === "/admin/ban") {
      return this.handleAdminBan(request);
    }

    if (url.pathname === "/stats") {
      const authed = [...this.peers.values()].filter((p) => p.authed);
      const inCall = authed.filter((p) => p.roomId !== null).length;
      return Response.json(
        {
          online: authed.length,
          waiting: this.waitingQueue.length,
          in_call: inCall,
        },
        { headers: SECURITY_HEADERS },
      );
    }

    if (url.pathname === "/auth/x") {
      return this.handleXAuthStart(url, ip);
    }
    if (url.pathname === "/auth/x/callback") {
      return this.handleXAuthCallback(url);
    }
    if (url.pathname === "/auth/x/exchange") {
      return this.handleXAuthExchange(request, ip);
    }

    if (request.headers.get("Upgrade")?.toLowerCase() !== "websocket") {
      return new Response("Expected WebSocket upgrade", { status: 426, headers: SECURITY_HEADERS });
    }

    this.pruneUnauthedSockets();

    // Per-IP concurrent connection cap.
    let ipConns = 0;
    for (const p of this.peers.values()) {
      if (p.ip === ip) ipConns++;
    }
    if (ipConns >= MAX_CONNS_PER_IP) {
      return new Response("Too many concurrent connections", {
        status: 429,
        headers: SECURITY_HEADERS,
      });
    }

    const pair = new WebSocketPair();
    const [client, server] = Object.values(pair);

    const id = crypto.randomUUID();
    const nonceBytes = new Uint8Array(32);
    crypto.getRandomValues(nonceBytes);
    const nonce = b64url(nonceBytes);

    const meta: PeerMeta = {
      id,
      ip,
      nonce,
      connectedAt: Date.now(),
      authed: false,
      userId: null,
      queue: "global",
      waiting: false,
      handle: null,
      roomId: null,
      partnerId: null,
      lastPeer: null,
      lastPeerUntil: 0,
      lastRoomId: null,
      lastPartnerUserId: null,
    };

    this.ctx.acceptWebSocket(server);
    server.serializeAttachment(meta);
    this.sockets.set(id, server);
    this.peers.set(id, meta);

    // Issue client attestation challenge immediately.
    this.send(id, {
      type: "challenge",
      nonce,
      min_protocol: MIN_PROTOCOL_VERSION,
    });

    return new Response(null, { status: 101, webSocket: client });
  }

  private checkAuthRate(ip: string): boolean {
    const minute = Math.floor(Date.now() / 60_000);
    if (this.authHits.size > 256) {
      for (const [k, v] of this.authHits) {
        if (v.minute !== minute) this.authHits.delete(k);
      }
    }
    const cur = this.authHits.get(ip);
    if (!cur || cur.minute !== minute) {
      this.authHits.set(ip, { minute, count: 1 });
      return true;
    }
    if (cur.count >= MAX_AUTH_PER_IP_PER_MIN) return false;
    cur.count++;
    return true;
  }

  private async cleanupExpiredAuthKeys() {
    const now = Date.now();
    const oauthEntries = await this.ctx.storage.list<OAuthPending>({ prefix: "oauth:", limit: 50 });
    const expired: string[] = [];
    for (const [k, v] of oauthEntries) {
      if (now - v.createdAt > OAUTH_TTL_MS) expired.push(k);
    }
    const codeEntries = await this.ctx.storage.list<ExchangePending>({ prefix: "code:", limit: 50 });
    for (const [k, v] of codeEntries) {
      if (now - v.createdAt > EXCHANGE_CODE_TTL_MS) expired.push(k);
    }
    if (expired.length > 0) {
      await this.ctx.storage.delete(expired);
    }
  }

  private async handleXAuthStart(url: URL, ip: string): Promise<Response> {
    if (!this.env.X_CLIENT_ID || !this.env.AUTH_SECRET) {
      return new Response("X OAuth is not configured on this server yet.\n", {
        status: 503,
        headers: SECURITY_HEADERS,
      });
    }
    if (!this.checkAuthRate(ip)) {
      return new Response("Too many sign-in attempts. Please wait a minute.\n", {
        status: 429,
        headers: SECURITY_HEADERS,
      });
    }

    const port = Number(url.searchParams.get("port") ?? "0");
    const nonce = url.searchParams.get("state") ?? "";
    const validPort = Number.isInteger(port) && (port === 0 || (port >= 1024 && port <= 65535));
    if (!validPort || nonce.length < 8 || nonce.length > 128) {
      return new Response("Invalid OAuth parameters\n", { status: 400, headers: SECURITY_HEADERS });
    }

    await this.cleanupExpiredAuthKeys();

    const verifierBytes = new Uint8Array(32);
    crypto.getRandomValues(verifierBytes);
    const verifier = b64url(verifierBytes);
    const challenge = await sha256B64Url(verifier);

    const oauthStateBytes = new Uint8Array(16);
    crypto.getRandomValues(oauthStateBytes);
    const oauthState = b64url(oauthStateBytes);

    await this.ctx.storage.put<OAuthPending>(`oauth:${oauthState}`, {
      verifier,
      port,
      nonce,
      createdAt: Date.now(),
    });

    const redirectUri = `${url.origin}/auth/x/callback`;
    const authUrl = new URL("https://x.com/i/oauth2/authorize");
    authUrl.searchParams.set("response_type", "code");
    authUrl.searchParams.set("client_id", this.env.X_CLIENT_ID);
    authUrl.searchParams.set("redirect_uri", redirectUri);
    authUrl.searchParams.set("scope", "tweet.read users.read follows.read");
    authUrl.searchParams.set("state", oauthState);
    authUrl.searchParams.set("code_challenge", challenge);
    authUrl.searchParams.set("code_challenge_method", "S256");

    return new Response(null, {
      status: 302,
      headers: { ...SECURITY_HEADERS, location: authUrl.toString(), "cache-control": "no-store" },
    });
  }

  private async handleXAuthCallback(url: URL): Promise<Response> {
    const code = url.searchParams.get("code");
    const oauthState = url.searchParams.get("state");
    if (!code || !oauthState || !this.env.X_CLIENT_ID || !this.env.AUTH_SECRET) {
      return new Response("Missing OAuth callback parameters\n", {
        status: 400,
        headers: SECURITY_HEADERS,
      });
    }

    const pending = await this.ctx.storage.get<OAuthPending>(`oauth:${oauthState}`);
    await this.ctx.storage.delete(`oauth:${oauthState}`);
    if (!pending || Date.now() - pending.createdAt > OAUTH_TTL_MS) {
      return new Response("OAuth session expired. Try signing in again from Termegle.\n", {
        status: 400,
        headers: SECURITY_HEADERS,
      });
    }

    const clientId = this.env.X_CLIENT_ID.trim();
    const clientSecret = this.env.X_CLIENT_SECRET?.trim();
    const redirectUri = `${url.origin}/auth/x/callback`;
    const form = new URLSearchParams({
      code,
      grant_type: "authorization_code",
      redirect_uri: redirectUri,
      code_verifier: pending.verifier,
      client_id: clientId,
    });
    const headers: Record<string, string> = {
      "content-type": "application/x-www-form-urlencoded",
    };
    if (clientSecret) {
      headers.Authorization = `Basic ${btoa(`${clientId}:${clientSecret}`)}`;
    }

    let tokenRes = await fetch("https://api.x.com/2/oauth2/token", {
      method: "POST",
      headers,
      body: form.toString(),
    });
    let firstErr: string | null = null;
    if (!tokenRes.ok && headers.Authorization && (tokenRes.status === 400 || tokenRes.status === 401)) {
      firstErr = `HTTP ${tokenRes.status}`;
      try {
        const j = (await tokenRes.json()) as { error?: string; error_description?: string };
        const p = [j.error, j.error_description].filter(Boolean);
        if (p.length > 0) firstErr += ` (${p.join(": ")})`;
      } catch {}
      // Retry once as a pure PKCE public client in case the X app is a Native App.
      const retryRes = await fetch("https://api.x.com/2/oauth2/token", {
        method: "POST",
        headers: { "content-type": "application/x-www-form-urlencoded" },
        body: form.toString(),
      });
      if (retryRes.ok) {
        tokenRes = retryRes;
        firstErr = null;
      }
    }
    if (!tokenRes.ok) {
      let detail = firstErr ?? `HTTP ${tokenRes.status}`;
      if (!firstErr) {
        try {
          const errJson = (await tokenRes.json()) as { error?: string; error_description?: string };
          const parts = [errJson.error, errJson.error_description].filter(Boolean);
          if (parts.length > 0) detail += ` (${parts.join(": ")})`;
        } catch {}
      }
      return new Response(`X sign-in failed: ${detail}. Please close this tab and try again.\n`, {
        status: 502,
        headers: SECURITY_HEADERS,
      });
    }
    const tokenJson = (await tokenRes.json()) as { access_token?: string };
    const accessToken = tokenJson.access_token;
    if (!accessToken) {
      return new Response("X sign-in failed. Please try again.\n", {
        status: 502,
        headers: SECURITY_HEADERS,
      });
    }

    const meRes = await fetch("https://api.x.com/2/users/me", {
      headers: { Authorization: `Bearer ${accessToken}` },
    });
    if (!meRes.ok) {
      let detail = `HTTP ${meRes.status}`;
      try {
        const txt = (await meRes.text()).slice(0, 200);
        if (txt) detail += ` (${txt})`;
      } catch {}
      return new Response(`Failed to fetch X profile: ${detail}\n`, {
        status: 502,
        headers: SECURITY_HEADERS,
      });
    }
    const meJson = (await meRes.json()) as { data?: { id?: string; username?: string } };
    const userId = meJson.data?.id;
    const handle = normalizeHandle(meJson.data?.username);
    if (!userId || !handle) {
      return new Response("Invalid X profile response.\n", {
        status: 502,
        headers: SECURITY_HEADERS,
      });
    }

    const banned = await this.ctx.storage.get<boolean>(`ban:${userId}`);
    if (banned) {
      return new Response("This account has been suspended from Termegle.\n", {
        status: 403,
        headers: SECURITY_HEADERS,
      });
    }

    // Fetch both following & followers so we know exact true mutuals even for friends not on Termegle yet.
    // Guard against X API rate-limiting: never overwrite a previously cached graph with a truncated/empty fetch.
    const [followingRes, followersRes] = await Promise.all([
      fetchXHandleList(accessToken, `https://api.x.com/2/users/${userId}/following`),
      fetchXHandleList(accessToken, `https://api.x.com/2/users/${userId}/followers`),
    ]);
    let mutualCount: number;
    if (followingRes.ok && followersRes.ok) {
      const followerSet = new Set(followersRes.handles);
      const mutuals = followingRes.handles.filter((h) => followerSet.has(h));
      mutualCount = mutuals.length;
      // Store following & mutuals in separate keys so each value stays well below DO's 128 KB limit.
      await Promise.all([
        this.ctx.storage.put<string[]>(
          `graph:f:${userId}`,
          followingRes.handles.slice(0, MAX_GRAPH_HANDLES),
        ),
        this.ctx.storage.put<string[]>(
          `graph:m:${userId}`,
          mutuals.slice(0, MAX_GRAPH_HANDLES),
        ),
        this.ctx.storage.delete(`graph:${userId}`),
      ]);
    } else {
      if (followingRes.ok) {
        await this.ctx.storage.put<string[]>(
          `graph:f:${userId}`,
          followingRes.handles.slice(0, MAX_GRAPH_HANDLES),
        );
      }
      const cachedMutuals = await this.ctx.storage.get<string[]>(`graph:m:${userId}`);
      mutualCount = cachedMutuals?.length ?? 0;
    }

    const seenKey = `seen:${userId}`;
    const alreadySeen = await this.ctx.storage.get<boolean>(seenKey);
    if (!alreadySeen) {
      await this.ctx.storage.put(seenKey, true);
    }
    await this.recordMetric((b) => {
      b.logins++;
      if (!alreadySeen) b.new_users++;
    }, true);

    const sessionToken = await signToken(this.env.AUTH_SECRET, {
      handle,
      user_id: userId,
      exp: Date.now() + 30 * 24 * 60 * 60 * 1000,
    });

    // Issue a 60-second single-use exchange code so the 30-day session token never enters browser history.
    const codeBytes = new Uint8Array(24);
    crypto.getRandomValues(codeBytes);
    const exchangeCode = b64url(codeBytes);

    await this.ctx.storage.put<ExchangePending>(`code:${exchangeCode}`, {
      token: sessionToken,
      handle,
      mutuals: mutualCount,
      createdAt: Date.now(),
    });

    if (pending.port === 0) {
      // Headless / SSH flow: display the single-use 60s code so the user can paste it into `termegle --login`.
      const html = `<!doctype html><meta charset=utf-8><title>Termegle</title>\
<body style="font-family:ui-monospace,Menlo,monospace;max-width:560px;margin:4rem auto;padding:0 1.5rem">\
<h1 style="font-size:1.1rem;text-transform:uppercase;border-bottom:1px solid #000;padding-bottom:.5rem">TERMEGLE</h1>\
<p>Signed in as <strong>@${handle}</strong> (${mutualCount} mutuals). Paste this one-time code into your terminal:</p>\
<pre style="padding:0.9rem;border:1px solid #111;background:#fafafa;overflow-x:auto;user-select:all">${exchangeCode}</pre>\
<p style="color:#595959;font-size:12px">Expires in 60 seconds.</p></body>`;
      return new Response(html, {
        headers: {
          ...SECURITY_HEADERS,
          "content-type": "text/html; charset=utf-8",
          "cache-control": "no-store",
        },
      });
    }

    const cb = new URL(`http://127.0.0.1:${pending.port}/callback`);
    cb.searchParams.set("code", exchangeCode);
    cb.searchParams.set("state", pending.nonce);
    return new Response(null, {
      status: 302,
      headers: { ...SECURITY_HEADERS, location: cb.toString(), "cache-control": "no-store" },
    });
  }

  private async handleXAuthExchange(request: Request, ip: string): Promise<Response> {
    if (request.method !== "POST") {
      return new Response("Method not allowed\n", { status: 405, headers: SECURITY_HEADERS });
    }
    if (!this.checkAuthRate(ip)) {
      return new Response("Too many attempts. Please wait a minute.\n", {
        status: 429,
        headers: SECURITY_HEADERS,
      });
    }
    let body: { code?: string };
    try {
      body = (await request.json()) as { code?: string };
    } catch {
      return new Response("Invalid JSON\n", { status: 400, headers: SECURITY_HEADERS });
    }
    const code = body.code;
    if (!code || code.length < 16 || code.length > 128) {
      return new Response("Invalid code\n", { status: 400, headers: SECURITY_HEADERS });
    }
    const entry = await this.ctx.storage.get<ExchangePending>(`code:${code}`);
    await this.ctx.storage.delete(`code:${code}`);
    if (!entry || Date.now() - entry.createdAt > EXCHANGE_CODE_TTL_MS) {
      return new Response("Code expired\n", { status: 400, headers: SECURITY_HEADERS });
    }
    return Response.json(
      { token: entry.token, handle: entry.handle, mutuals: entry.mutuals },
      { headers: { ...SECURITY_HEADERS, "cache-control": "no-store" } },
    );
  }

  private allowRate(id: string, kind: "binary" | "json"): boolean {
    const sec = Math.floor(Date.now() / 1000);
    let w = this.rates.get(id);
    if (!w || w.second !== sec) {
      w = { second: sec, binaryCount: 0, jsonCount: 0 };
      this.rates.set(id, w);
    }
    if (kind === "binary") {
      if (w.binaryCount >= MAX_BINARY_PER_SEC) return false;
      w.binaryCount++;
      return true;
    }
    if (w.jsonCount >= MAX_JSON_PER_SEC) return false;
    w.jsonCount++;
    return true;
  }

  async webSocketMessage(ws: WebSocket, message: string | ArrayBuffer): Promise<void> {
    const meta = ws.deserializeAttachment() as PeerMeta | null;
    if (!meta) return;

    if (typeof message !== "string") {
      if (!meta.authed || !meta.roomId || !meta.partnerId) return;
      if (!this.allowRate(meta.id, "binary")) return;
      if (message.byteLength < 26 || message.byteLength > MAX_ENCRYPTED_FRAME_BYTES) return;
      const kind = new Uint8Array(message, 0, 1)[0];
      // Relay E2EE ciphertext frames (0x03) only.
      if (kind !== 3) return;
      const partner = this.peers.get(meta.partnerId);
      if (partner?.roomId !== meta.roomId || partner.partnerId !== meta.id) return;
      try {
        this.sockets.get(meta.partnerId)?.send(message);
      } catch {
        this.handleDisconnect(meta.partnerId);
      }
      return;
    }

    if (!this.allowRate(meta.id, "json")) return;
    if (message.length > MAX_JSON_MSG_BYTES) return;

    let msg: ClientMsg;
    try {
      msg = JSON.parse(message) as ClientMsg;
    } catch {
      return;
    }

    switch (msg.type) {
      case "join": {
        const queue: QueueKind =
          msg.queue === "mutuals" || msg.queue === "fof" ? msg.queue : "global";
        await this.handleJoin(meta.id, ws, queue, msg.protocol ?? 0, msg.token, msg.proof);
        break;
      }
      case "key_exchange":
        if (meta.authed) this.handleKeyExchange(meta.id, msg.room_id, msg.pub_key);
        break;
      case "skip":
        if (meta.authed) await this.handleSkip(meta.id);
        break;
      case "block":
        if (meta.authed) await this.handleBlockOrReport(meta.id, false, null, msg.room_id ?? null);
        break;
      case "report":
        if (meta.authed) {
          await this.handleBlockOrReport(meta.id, true, msg.reason ?? null, msg.room_id ?? null);
        }
        break;
      case "leave":
        this.handleDisconnect(meta.id);
        try {
          ws.close(1000, "bye");
        } catch {}
        break;
    }
  }

  async webSocketClose(ws: WebSocket): Promise<void> {
    const meta = ws.deserializeAttachment() as PeerMeta | null;
    if (meta) this.handleDisconnect(meta.id);
  }

  async webSocketError(ws: WebSocket): Promise<void> {
    const meta = ws.deserializeAttachment() as PeerMeta | null;
    if (meta) this.handleDisconnect(meta.id);
  }

  private saveMeta(meta: PeerMeta) {
    this.peers.set(meta.id, meta);
    const ws = this.sockets.get(meta.id);
    if (ws) ws.serializeAttachment(meta);
  }

  private send(id: string, payload: unknown) {
    const ws = this.sockets.get(id);
    if (!ws) return;
    try {
      ws.send(JSON.stringify(payload));
    } catch {
      this.handleDisconnect(id);
    }
  }

  private rejectSocket(id: string, ws: WebSocket, code: number, message: string) {
    this.send(id, { type: "error", message });
    this.handleDisconnect(id);
    try {
      ws.close(code, message.slice(0, 100));
    } catch {}
  }

  private async handleJoin(
    id: string,
    ws: WebSocket,
    queue: QueueKind,
    protocol: number,
    token?: string | null,
    proof?: string | null,
  ) {
    this.leaveRoom(id, true);
    this.removeFromQueues(id);

    const peer = this.peers.get(id);
    if (!peer) return;

    if (protocol < MIN_PROTOCOL_VERSION) {
      this.rejectSocket(id, ws, 4002, "Update required — run: termegle --update");
      return;
    }

    const verified = await verifyToken(this.env.AUTH_SECRET, token);
    if (!verified || !token) {
      this.rejectSocket(id, ws, 4001, "Sign in with X required");
      return;
    }

    if (this.env.CLIENT_KEY) {
      const expectedMsg = `termegle-v${MIN_PROTOCOL_VERSION}:${peer.nonce}:${token}`;
      const proofOk = typeof proof === "string" && (await verifyHmac(this.env.CLIENT_KEY, expectedMsg, proof));
      if (!proofOk) {
        this.rejectSocket(id, ws, 4003, "Official Termegle client required");
        return;
      }
    }

    const banned = await this.ctx.storage.get<boolean>(`ban:${verified.user_id}`);
    if (banned) {
      this.rejectSocket(id, ws, 4004, "This account has been suspended");
      return;
    }

    // Enforce one active session per X user_id.
    for (const [otherId, otherPeer] of this.peers.entries()) {
      if (otherId !== id && otherPeer.userId === verified.user_id) {
        const oldWs = this.sockets.get(otherId);
        this.handleDisconnect(otherId);
        try {
          oldWs?.close(4005, "Replaced by newer session");
        } catch {}
      }
    }

    await this.loadGraph(verified.user_id);

    peer.authed = true;
    peer.userId = verified.user_id;
    peer.queue = queue;
    peer.handle = verified.handle;
    this.saveMeta(peer);

    this.enqueueAndMatch(id);
    this.recordOnlinePeak();
    this.broadcastStats();
  }

  private handleKeyExchange(id: string, roomId: string, pubKey: string) {
    if (!isValidPqKexPayload(pubKey)) return;
    const peer = this.peers.get(id);
    if (!peer || peer.roomId !== roomId || !peer.partnerId) return;
    const partner = this.peers.get(peer.partnerId);
    if (!partner || partner.roomId !== roomId || partner.partnerId !== id) return;
    this.send(peer.partnerId, { type: "key_exchange", room_id: roomId, pub_key: pubKey });
  }

  private recordRecentSkip(peerId: string, otherId: string, until: number) {
    let map = this.recentSkips.get(peerId);
    if (!map) {
      map = new Map();
      this.recentSkips.set(peerId, map);
    }
    map.delete(otherId);
    map.set(otherId, until);
    while (map.size > MAX_RECENT_SKIPS) {
      const oldest = map.keys().next().value;
      if (oldest === undefined) break;
      map.delete(oldest);
    }
  }

  private hasActiveSkipCooldown(peerId: string, otherId: string, now: number): boolean {
    const p = this.peers.get(peerId);
    if (p?.lastPeer === otherId && now < (p.lastPeerUntil ?? 0)) return true;
    const until = this.recentSkips.get(peerId)?.get(otherId);
    return until !== undefined && now < until;
  }

  private async handleSkip(id: string) {
    const now = Date.now();
    const prevSkip = this.lastSkipAt.get(id) ?? 0;
    if (now - prevSkip < SKIP_MIN_INTERVAL_MS) return;
    this.lastSkipAt.set(id, now);

    const me = this.peers.get(id);
    const partnerId = me?.partnerId ?? null;
    if (me && partnerId) {
      const until = now + SKIP_COOLDOWN_MS;
      me.lastPeer = partnerId;
      me.lastPeerUntil = until;
      this.saveMeta(me);
      this.recordRecentSkip(id, partnerId, until);
      const op = this.peers.get(partnerId);
      if (op) {
        op.lastPeer = id;
        op.lastPeerUntil = until;
        this.saveMeta(op);
        this.recordRecentSkip(partnerId, id, until);
      }
    }
    this.leaveRoom(id, true);
    if (me && partnerId) {
      void this.recordMetric((b) => {
        b.skips++;
      });
    }
    if (me?.userId && !this.graphs.has(me.userId)) {
      await this.loadGraph(me.userId);
    }
    this.removeFromQueues(id);
    this.enqueueAndMatch(id);
    this.recordOnlinePeak();
    this.broadcastStats();
  }

  private async handleBlockOrReport(
    id: string,
    isReport: boolean,
    rawReason?: string | null,
    targetRoomId?: string | null,
  ) {
    const me = this.peers.get(id);
    if (!me || !me.userId) return;

    // Resolve the exact target user from the room where the user opened Block/Report,
    // so an escaping peer can't dodge a report and a newly matched stranger is never hit.
    let targetUserId: string | null = null;
    let inTargetRoom = false;
    if (targetRoomId) {
      if (me.roomId === targetRoomId && me.partnerId) {
        targetUserId = this.peers.get(me.partnerId)?.userId ?? null;
        inTargetRoom = true;
      } else if (me.lastRoomId === targetRoomId && me.lastPartnerUserId) {
        targetUserId = me.lastPartnerUserId;
        inTargetRoom = false;
      } else {
        return;
      }
    } else if (me.partnerId) {
      targetUserId = this.peers.get(me.partnerId)?.userId ?? null;
      inTargetRoom = Boolean(me.roomId);
    } else if (me.lastPartnerUserId) {
      targetUserId = me.lastPartnerUserId;
      inTargetRoom = false;
    }

    if (targetUserId && targetUserId !== me.userId) {
      let blocked = this.blocks.get(me.userId);
      if (!blocked) {
        await this.loadGraph(me.userId);
        blocked = this.blocks.get(me.userId) ?? new Set<string>();
        this.blocks.set(me.userId, blocked);
      }
      if (!blocked.has(targetUserId)) {
        blocked.add(targetUserId);
        const list = [...blocked].slice(-1000);
        if (blocked.size > 1000) this.blocks.set(me.userId, new Set(list));
        await this.ctx.storage.put<string[]>(`blocks:${me.userId}`, list);
        await this.recordMetric((b) => {
          b.blocks++;
        }, true);
      }

      if (isReport) {
        const reason = typeof rawReason === "string" ? rawReason.trim().slice(0, 240) : "";
        const reports =
          (await this.ctx.storage.get<Array<string | { reporter: string; reason: string; at: number }>>(
            `reports:${targetUserId}`,
          )) ?? [];
        const already = reports.some((r) => (typeof r === "string" ? r === me.userId : r.reporter === me.userId));
        if (!already) {
          reports.push({ reporter: me.userId, reason, at: Date.now() });
          const capped = reports.slice(-MAX_REPORTS_PER_USER);
          await this.ctx.storage.put(`reports:${targetUserId}`, capped);
          await this.recordMetric((b) => {
            b.reports++;
          }, true);
        }
      }
    }

    if (inTargetRoom) {
      // Leave room & requeue the caller only if they are still in the reported room.
      this.leaveRoom(id, true);
      if (me.userId && !this.graphs.has(me.userId)) {
        await this.loadGraph(me.userId);
      }
      this.removeFromQueues(id);
      this.enqueueAndMatch(id);
      this.broadcastStats();
    }
  }

  private handleDisconnect(id: string) {
    const userId = this.peers.get(id)?.userId ?? null;
    this.leaveRoom(id, true);
    this.removeFromQueues(id);
    this.peers.delete(id);
    this.sockets.delete(id);
    this.rates.delete(id);
    this.lastSkipAt.delete(id);
    this.recentSkips.delete(id);
    if (userId) {
      let stillOnline = false;
      for (const p of this.peers.values()) {
        if (p.userId === userId) {
          stillOnline = true;
          break;
        }
      }
      if (!stillOnline) {
        this.graphs.delete(userId);
        this.blocks.delete(userId);
      }
    }
    this.broadcastStats();
  }

  private closeRoomDO(roomId: string) {
    const stub = this.env.ROOM.get(this.env.ROOM.idFromName(roomId));
    void stub
      .fetch("https://internal/_close", { method: "POST" })
      .catch(() => undefined);
  }

  private async requeuePartner(partnerId: string) {
    const partner = this.peers.get(partnerId);
    if (!partner || !partner.authed || partner.roomId) return;
    if (partner.userId && !this.graphs.has(partner.userId)) {
      await this.loadGraph(partner.userId);
    }
    if (!this.peers.has(partnerId) || this.peers.get(partnerId)?.roomId) return;
    this.enqueueAndMatch(partnerId);
    this.broadcastStats();
  }

  private leaveRoom(id: string, requeuePartner: boolean): string | null {
    const peer = this.peers.get(id);
    if (!peer || !peer.roomId) return null;
    const roomId = peer.roomId;
    const partnerId = peer.partnerId;

    const partner = partnerId ? this.peers.get(partnerId) : undefined;
    peer.lastRoomId = roomId;
    peer.lastPartnerUserId = partner?.userId ?? null;
    peer.roomId = null;
    peer.partnerId = null;
    this.saveMeta(peer);
    this.rooms.delete(roomId);
    this.closeRoomDO(roomId);

    if (partnerId && partner) {
      partner.lastRoomId = roomId;
      partner.lastPartnerUserId = peer.userId ?? null;
      partner.roomId = null;
      partner.partnerId = null;
      this.saveMeta(partner);
      const online = [...this.peers.values()].filter((p) => p.authed).length;
      this.send(partnerId, { type: "peer_left", online });
      if (requeuePartner && partner.authed) {
        if (partner.userId && !this.graphs.has(partner.userId)) {
          void this.requeuePartner(partnerId);
        } else {
          this.enqueueAndMatch(partnerId);
        }
      }
    }
    return partnerId;
  }

  private pushQueue(id: string) {
    if (!this.waitingQueue.includes(id)) this.waitingQueue.push(id);
  }

  private removeFromQueues(id: string) {
    this.waitingQueue = this.waitingQueue.filter((x) => x !== id);
    const peer = this.peers.get(id);
    if (peer && peer.waiting) {
      peer.waiting = false;
      this.saveMeta(peer);
    }
  }

  private isBlocked(a: PeerMeta, b: PeerMeta): boolean {
    if (!a.userId || !b.userId) return false;
    return (
      (this.blocks.get(a.userId)?.has(b.userId) ?? false) ||
      (this.blocks.get(b.userId)?.has(a.userId) ?? false)
    );
  }

  private isDirectMutual(a: PeerMeta, b: PeerMeta): boolean {
    if (!a.handle || !b.handle || !a.userId || !b.userId) return false;
    const ga = this.graphs.get(a.userId);
    const gb = this.graphs.get(b.userId);
    if (ga?.mutuals.has(b.handle) || gb?.mutuals.has(a.handle)) return true;
    return (ga?.following.has(b.handle) ?? false) && (gb?.following.has(a.handle) ?? false);
  }

  /** Returns a shared mutual `@handle` if `a` and `b` are 2nd-degree mutuals-of-mutuals (O(min(|A|, |B|))). */
  private findSharedMutual(a: PeerMeta, b: PeerMeta): string | null {
    if (!a.handle || !b.handle || !a.userId || !b.userId) return null;
    const ma = this.graphs.get(a.userId)?.mutuals;
    const mb = this.graphs.get(b.userId)?.mutuals;
    if (!ma || !mb || ma.size === 0 || mb.size === 0) return null;
    const [smaller, larger] = ma.size <= mb.size ? [ma, mb] : [mb, ma];
    for (const m of smaller) {
      if (m !== a.handle && m !== b.handle && larger.has(m)) return m;
    }
    return null;
  }

  /** Whether a peer with `queue` preference accepts a match with the given social relation. */
  private acceptsRelation(queue: QueueKind, isMutual: boolean, viaHandle: string | null): boolean {
    if (queue === "mutuals") return isMutual;
    if (queue === "fof") return isMutual || viaHandle !== null;
    return true;
  }

  /** Lower rank = more constrained waiting peer (matched first so narrow filters don't starve). */
  private queuePriority(queue: QueueKind): number {
    if (queue === "mutuals") return 0;
    if (queue === "fof") return 1;
    return 2;
  }

  private pruneUnauthedSockets() {
    const now = Date.now();
    for (const [cid, p] of this.peers.entries()) {
      if (!p.authed && now - (p.connectedAt ?? 0) > HANDSHAKE_TIMEOUT_MS) {
        const ws = this.sockets.get(cid);
        this.handleDisconnect(cid);
        try {
          ws?.close(4008, "Handshake timeout");
        } catch {}
      }
    }
  }

  private pruneStaleWaiting() {
    this.pruneUnauthedSockets();
    if (this.waitingQueue.length === 0) return;
    this.waitingQueue = this.waitingQueue.filter((cid) => {
      const ws = this.sockets.get(cid);
      const p = this.peers.get(cid);
      return Boolean(ws && ws.readyState === WebSocket.OPEN && p && p.authed && !p.roomId);
    });
  }

  private enqueueAndMatch(id: string) {
    const me = this.peers.get(id);
    if (!me || !me.authed) return;

    this.pruneStaleWaiting();

    let bestIdx = -1;
    let bestScore = Infinity;
    let bestIsMutual = false;
    let bestViaHandle: string | null = null;

    const now = Date.now();
    for (let i = 0; i < this.waitingQueue.length; i++) {
      const candId = this.waitingQueue[i];
      if (candId === id) continue;
      const cand = this.peers.get(candId);
      if (!cand || !cand.authed || cand.roomId) continue;
      if (this.isBlocked(me, cand)) continue;
      // Respect short skip cooldown so 2 users in a room never get trapped in an instant re-match loop.
      if (
        this.hasActiveSkipCooldown(id, candId, now) ||
        this.hasActiveSkipCooldown(candId, id, now)
      ) {
        continue;
      }

      const isMutual = this.isDirectMutual(me, cand);
      // Only compute 2nd-degree overlap when not already direct mutuals and at least one side cares or can display it.
      const viaHandle = isMutual ? null : this.findSharedMutual(me, cand);

      // Both sides' room filters must be satisfied (e.g. mutuals <-> fof or mutuals <-> global
      // match whenever they are direct mutuals; fof <-> global match on mutuals or mutuals²).
      if (
        !this.acceptsRelation(me.queue, isMutual, viaHandle) ||
        !this.acceptsRelation(cand.queue, isMutual, viaHandle)
      ) {
        continue;
      }

      // Priority (lowest score wins; FIFO order breaks ties automatically):
      // 1. Avoid immediately re-matching the peer we just skipped if anyone else is compatible.
      // 2. Match the most constrained waiting peer first (mutuals > fof > global).
      // 3. Prefer closer social ties (direct mutual > mutual² > stranger).
      const lastPenalty = me.lastPeer === candId ? 100 : 0;
      const tierScore = this.queuePriority(cand.queue) * 10;
      const closenessScore = isMutual ? 0 : viaHandle ? 1 : 2;
      const score = lastPenalty + tierScore + closenessScore;

      if (score < bestScore) {
        bestScore = score;
        bestIdx = i;
        bestIsMutual = isMutual;
        bestViaHandle = viaHandle;
        if (score === 0) break;
      }
    }

    if (bestIdx >= 0) {
      const partnerId = this.waitingQueue.splice(bestIdx, 1)[0];
      const partner = this.peers.get(partnerId)!;
      const roomId = crypto.randomUUID();

      me.waiting = false;
      me.roomId = roomId;
      me.partnerId = partnerId;
      me.lastPeer = null;
      me.lastPeerUntil = 0;
      this.saveMeta(me);

      partner.waiting = false;
      partner.roomId = roomId;
      partner.partnerId = id;
      partner.lastPeer = null;
      partner.lastPeerUntil = 0;
      this.saveMeta(partner);

      this.rooms.set(roomId, [id, partnerId]);
      void this.recordMetric((b) => {
        b.matches++;
        if (bestIsMutual) b.matches_mutual++;
        else if (bestViaHandle) b.matches_fof++;
        else b.matches_stranger++;
      });

      void this.sendMatchedWithRoomTokens(
        id,
        partnerId,
        roomId,
        me.handle,
        partner.handle,
        bestIsMutual,
        bestViaHandle,
      );
    } else {
      this.pushQueue(id);
      me.waiting = true;
      this.saveMeta(me);
      const online = [...this.peers.values()].filter((p) => p.authed).length;
      this.send(id, {
        type: "waiting",
        online,
        waiting: this.waitingQueue.length,
      });
    }
  }

  private async sendMatchedWithRoomTokens(
    callerId: string,
    calleeId: string,
    roomId: string,
    callerHandle: string | null,
    calleeHandle: string | null,
    isMutual: boolean,
    viaHandle: string | null,
  ) {
    const [callerToken, calleeToken] = await Promise.all([
      signRoomToken(this.env.AUTH_SECRET, roomId, "caller"),
      signRoomToken(this.env.AUTH_SECRET, roomId, "callee"),
    ]);
    // Verify neither peer skipped or disconnected while signing tokens.
    if (
      this.peers.get(callerId)?.roomId !== roomId ||
      this.peers.get(calleeId)?.roomId !== roomId
    ) {
      return;
    }
    this.send(callerId, {
      type: "matched",
      room_id: roomId,
      role: "caller",
      peer_handle: calleeHandle,
      is_mutual: isMutual,
      via_handle: viaHandle,
      media_token: callerToken,
    });
    this.send(calleeId, {
      type: "matched",
      room_id: roomId,
      role: "callee",
      peer_handle: callerHandle,
      is_mutual: isMutual,
      via_handle: viaHandle,
      media_token: calleeToken,
    });
  }

  private async handleAdminMetrics(url: URL): Promise<Response> {
    await this.ensureCurrentDayMetrics();
    await this.flushMetrics(true);

    const daysParam = Number(url.searchParams.get("days") ?? "7");
    const numDays = Number.isFinite(daysParam) ? Math.min(30, Math.max(1, Math.floor(daysParam))) : 7;
    const dayKeys: string[] = [];
    for (let i = 0; i < numDays; i++) {
      dayKeys.push(utcDayKey(i));
    }

    const days: Record<string, MetricsBucket> = {};
    const fetched = await Promise.all(
      dayKeys.map(async (k) => {
        if (k === this.metricsDayKey) return [k, this.metricsToday] as const;
        const val = await this.ctx.storage.get<MetricsBucket>(`metrics:day:${k}`);
        return [k, val ? { ...emptyMetrics(), ...val } : emptyMetrics()] as const;
      }),
    );
    for (const [k, v] of fetched) {
      days[k] = v;
    }

    const authed = [...this.peers.values()].filter((p) => p.authed);
    const queues = { global: 0, mutuals: 0, fof: 0 };
    for (const cid of this.waitingQueue) {
      const p = this.peers.get(cid);
      if (p) queues[p.queue]++;
    }

    return Response.json(
      {
        live: {
          online: authed.length,
          waiting: this.waitingQueue.length,
          in_call: authed.filter((p) => p.roomId !== null).length,
          active_rooms: this.rooms.size,
          queues,
        },
        all_time: this.metricsAll,
        days,
      },
      { headers: { ...SECURITY_HEADERS, "cache-control": "no-store" } },
    );
  }

  private async handleAdminReports(url: URL): Promise<Response> {
    const cursor = url.searchParams.get("cursor") ?? undefined;
    const entries = await this.ctx.storage.list<
      Array<string | { reporter: string; reason: string; at: number }>
    >({ prefix: "reports:", limit: 100, startAfter: cursor });

    const keys = [...entries.keys()];
    const nextCursor = keys.length === 100 ? keys[keys.length - 1] : null;

    const items = await Promise.all(
      [...entries.entries()].map(async ([key, raw]) => {
        const targetUserId = key.slice("reports:".length);
        const banned = Boolean(await this.ctx.storage.get<boolean>(`ban:${targetUserId}`));
        const reports = raw.map((r) =>
          typeof r === "string" ? { reporter: r, reason: "", at: 0 } : r,
        );
        const latestAt = reports.reduce((m, r) => Math.max(m, r.at || 0), 0);
        return {
          target_user_id: targetUserId,
          count: reports.length,
          banned,
          latest_at: latestAt,
          reports,
        };
      }),
    );
    items.sort((a, b) => b.latest_at - a.latest_at);

    return Response.json(
      { total_reported_users: items.length, next_cursor: nextCursor, items },
      { headers: { ...SECURITY_HEADERS, "cache-control": "no-store" } },
    );
  }

  private async handleAdminBan(request: Request): Promise<Response> {
    if (request.method !== "POST") {
      return new Response("Method not allowed\n", { status: 405, headers: SECURITY_HEADERS });
    }
    let body: { user_id?: string; ban?: boolean };
    try {
      body = (await request.json()) as { user_id?: string; ban?: boolean };
    } catch {
      return new Response("Invalid JSON\n", { status: 400, headers: SECURITY_HEADERS });
    }
    const userId = body.user_id?.trim();
    if (!userId || userId.length > 64) {
      return new Response("Invalid user_id\n", { status: 400, headers: SECURITY_HEADERS });
    }
    const shouldBan = body.ban !== false;
    if (shouldBan) {
      await this.ctx.storage.put(`ban:${userId}`, true);
      for (const [peerId, peer] of this.peers.entries()) {
        if (peer.userId === userId) {
          const ws = this.sockets.get(peerId);
          if (ws) this.rejectSocket(peerId, ws, 4004, "This account has been suspended");
        }
      }
    } else {
      await this.ctx.storage.delete(`ban:${userId}`);
    }
    return Response.json(
      { user_id: userId, banned: shouldBan },
      { headers: { ...SECURITY_HEADERS, "cache-control": "no-store" } },
    );
  }

  private broadcastStats() {
    const now = Date.now();
    if (now - this.lastStatsBroadcastMs < STATS_BROADCAST_INTERVAL_MS) return;
    this.lastStatsBroadcastMs = now;
    const online = [...this.peers.values()].filter((p) => p.authed).length;
    const waiting = this.waitingQueue.length;
    for (const id of this.waitingQueue) {
      this.send(id, { type: "waiting", online, waiting });
    }
  }
}
