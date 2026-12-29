/**
 * Rust Bridge — IPC client for communicating with the Rust proxy process.
 *
 * Responsibilities:
 *  - Connect to Rust's Unix Domain Socket IPC server
 *  - Send full configuration snapshots on startup and after admin mutations
 *  - Receive request/response logs from Rust and persist to DB
 *  - Handle config reload requests from Rust
 */

import { createConnection } from 'node:net';

const IPC_SOCKET_PATH = process.env.LRS_IPC_SOCKET || '/tmp/lrs-ipc.sock';
const RECONNECT_DELAY_MS = 1000;
const MAX_FRAME_LENGTH = 16 * 1024 * 1024;

// ── Types matching Rust enums ──────────────────────────────────────────────

type TsToRustMessage =
  | { type: 'sync_config'; payload: SyncConfigPayload }
  | { type: 'reload_config' }
  | { type: 'ping'; timestamp: number };

type RustToTsMessage =
  | { type: 'request_log' } & RustRequestLog
  | { type: 'response_log' } & RustResponseLog
  | { type: 'initial_rate_limit_snapshot' } & RustInitialRateLimitSnapshot
  | { type: 'request_config_sync' }
  | { type: 'pong'; timestamp: number };

interface SyncConfigPayload {
  providers: Record<string, ConfigEntry>;
  concurrencyRules: Array<{ id: string; name: string; maxConcurrency: number }>;
  aliases: Record<string, AliasTarget>;
  failover: GatewayFailoverPolicy;
  timeouts: GatewayTimeoutSettings;
  api_keys: ApiKeyInfo[];
}

interface ConfigEntry {
  type?: 'openai' | 'anthropic';
  targetBaseUrl: string;
  systemPrompt?: string;
  auth?: { header: 'x-api-key' | 'authorization'; value: string };
  models?: { model: string; context?: number; [key: string]: unknown }[];
  priority?: number;
  enabled?: boolean;
  routingVisibility?: 'direct' | 'explicit_only';
  responsesMode?: 'native' | 'chat_compat' | 'disabled';
  extraFields?: Record<string, unknown>;
  providerUuid?: string;
  autoSyncModels?: boolean;
  claudeCodeCompat?: boolean;
  concurrencyRuleId?: string;
}

interface AliasTarget {
  provider: string;
  model: string;
  targets?: { provider: string; model: string }[];
  visible?: boolean;
  returnRealModel?: boolean;
}

interface GatewayFailoverPolicy {
  enabled: boolean;
  retryAttempts: number;
  modelFallbackMode: 'disabled' | 'same_model' | 'any_model';
  maxFallbackAttempts: number;
  customModelFallbacks: { model: string; fallbacks: string[] }[];
  retryOnTimeout: boolean;
  retryOnNetworkError: boolean;
  retryOnStatusCodes: number[];
  retryOnStatusRanges: ('5xx')[];
  circuitBreakerEnabled: boolean;
  circuitBreakerFailureThreshold: number;
  circuitBreakerCooldownMs: number;
}

interface GatewayTimeoutSettings {
  connectTimeoutMs: number;
  defaultFirstByteTimeoutMs: number;
  streamFirstByteTimeoutMs: number;
  imageFirstByteTimeoutMs: number;
  responseIdleTimeoutMs: number;
}

interface ApiKeyInfo {
  id: string;
  name: string;
  keyHash: string;
  allowedModels: string[];
  costQuota: number | null;
  costUsed: number;
  quotaExhausted: boolean;
}

interface RustRequestLog {
  requestId: string;
  createdAt: number;
  method: string;
  routePrefix: string;
  upstreamType: string;
  path: string;
  url: string;
  targetUrl: string;
  requestModel: string;
  upstreamRequestModel?: string | null;
  originalPayload: string | null;
  forwardedPayload: string | null;
  originalHeaders: Record<string, string>;
  forwardHeaders: Record<string, string>;
  apiKeyId: string | null;
  apiKeyName: string | null;
  /** 请求来源类型：真实转发 "chat_completion"，连通性测试 "connectivity_test"。 */
  sourceRequestType?: string;
  /** 故障转移信息（由 rust-proxy 填充，与 TS index.ts 转发路径语义一致）。 */
  failoverFrom?: string | null;
  failoverChain?: string[];
  failoverReason?: string | null;
  initialResponseStatus?: number | null;
  initialResponseStatusText?: string | null;
  initialCompletedAt?: number | null;
  originalRoutePrefix?: string | null;
  originalRequestModel?: string | null;
  retryAttempt?: number;
}

interface RustResponseLog {
  requestId: string;
  responseStatus: number;
  responseStatusText: string;
  responseHeaders: Record<string, string>;
  responseBodyBytes: number;
  firstChunkAt: number | null;
  firstTokenAt: number | null;
  completedAt: number | null;
  hasStreamingContent: boolean;
  responseModel: string | null;
  stopReason: string | null;
  inputTokens: number | null;
  outputTokens: number | null;
  totalTokens: number | null;
  cacheCreationInputTokens: number | null;
  cacheReadInputTokens: number | null;
  cachedInputTokens: number | null;
  responsePayload: string | null;
  disconnectSource?: 'client' | 'upstream' | null;
  disconnectedAt?: number | null;
}

interface RustInitialRateLimitSnapshot {
  requestId: string;
  routePrefix: string;
  targetUrl: string;
  requestModel: string;
  forwardedPayload: string | null;
  forwardHeaders: Record<string, string>;
  responseHeaders: Record<string, string>;
  responsePayload: string | null;
  responsePayloadTruncated: boolean;
}

// ── Frame codec (mirrors Rust FrameCodec) ──────────────────────────────────

function encodeFrame(payload: Uint8Array): Uint8Array {
  const len = payload.byteLength;
  const buf = new Uint8Array(4 + len);
  const view = new DataView(buf.buffer);
  view.setUint32(0, len, false); // big-endian
  buf.set(payload, 4);
  return buf;
}

class FrameDecoder {
  private buf = Buffer.alloc(0);

  push(chunk: Buffer): Buffer[] {
    this.buf = Buffer.concat([this.buf, chunk]);
    const frames: Buffer[] = [];
    while (this.buf.length >= 4) {
      const len = this.buf.readUInt32BE(0);
      if (len > MAX_FRAME_LENGTH) {
        this.buf = Buffer.alloc(0);
        throw new Error(`Frame too large: ${len} bytes`);
      }
      if (this.buf.length < 4 + len) break;
      frames.push(this.buf.subarray(4, 4 + len));
      this.buf = this.buf.subarray(4 + len);
    }
    return frames;
  }
}

// ── Connection state ───────────────────────────────────────────────────────

let socket: ReturnType<typeof createConnection> | null = null;
let reconnectTimer: ReturnType<typeof setTimeout> | null = null;
let heartbeatTimer: ReturnType<typeof setInterval> | null = null;
let lastPongAt = 0;
let schedulingReconnect = false;
let decoder = new FrameDecoder();
/** Resolves when the connection is established and config has been synced */
let connected = false;
let onMessage: ((msg: RustToTsMessage) => void) | null = null;
let lastConnectedAt: number = 0;
let lastDisconnectedAt: number = 0;
let restartingRust = false;
const DISCONNECT_RESTART_THRESHOLD_MS = 30_000;
const HEARTBEAT_INTERVAL_MS = 30_000;
const HEARTBEAT_TIMEOUT_MS = 75_000;

function stopHeartbeat(): void {
  if (heartbeatTimer) {
    clearInterval(heartbeatTimer);
    heartbeatTimer = null;
  }
}

function startHeartbeat(): void {
  stopHeartbeat();
  lastPongAt = Date.now();
  heartbeatTimer = setInterval(() => {
    if (!socket || !connected) return;
    if (Date.now() - lastPongAt > HEARTBEAT_TIMEOUT_MS) {
      console.warn('[rust-bridge] IPC heartbeat timed out, reconnecting...');
      socket.destroy();
      return;
    }
    sendMessage({ type: 'ping', timestamp: Date.now() });
  }, HEARTBEAT_INTERVAL_MS);
  if (typeof heartbeatTimer === 'object' && 'unref' in heartbeatTimer) {
    heartbeatTimer.unref();
  }
}

// ── Public API ─────────────────────────────────────────────────────────────

export function setMessageHandler(handler: (msg: RustToTsMessage) => void): void {
  onMessage = handler;
}

export function startRustBridge(): void {
  if (socket) return;
  connect();
}

export function stopRustBridge(): void {
  stopHeartbeat();
  if (reconnectTimer) {
    clearTimeout(reconnectTimer);
    reconnectTimer = null;
  }
  if (socket) {
    socket.destroy();
    socket = null;
  }
  connected = false;
  schedulingReconnect = false;
}

export function isBridgeConnected(): boolean {
  return connected;
}

/** Send a full config snapshot to Rust */
export async function syncConfigToRust(): Promise<void> {
  if (!socket || !connected) {
    console.warn('[rust-bridge] Not connected, cannot sync config');
    return;
  }
  const payload = await buildSyncConfigPayload();
  sendMessage({ type: 'sync_config', payload });
}

/** Send any message to Rust */
export function sendMessage(msg: TsToRustMessage): void {
  if (!socket || !connected) {
    console.warn('[rust-bridge] Not connected, dropping message:', msg.type);
    return;
  }
  const encoded = new TextEncoder().encode(JSON.stringify(msg));
  if (encoded.byteLength > MAX_FRAME_LENGTH) {
    console.warn('[rust-bridge] Outbound frame exceeds limit, dropping:', msg.type, encoded.byteLength);
    return;
  }
  const frame = encodeFrame(encoded);
  socket.write(frame);
}

// ── Internal ───────────────────────────────────────────────────────────────

function connect(): void {
  if (socket) return;

  console.log('[rust-bridge] Connecting to IPC socket:', IPC_SOCKET_PATH);
  socket = createConnection(IPC_SOCKET_PATH);

  socket.on('connect', () => {
    console.log('[rust-bridge] Connected to Rust proxy');
    connected = true;
    lastConnectedAt = Date.now();
    restartingRust = false;
    decoder = new FrameDecoder();
    startHeartbeat();
    // Send initial config sync
    syncConfigToRust().catch((err) =>
      console.error('[rust-bridge] Initial config sync failed:', err),
    );
  });

  socket.on('data', (chunk: Buffer) => {
    let frames: Buffer[];
    try {
      frames = decoder.push(chunk);
    } catch (err) {
      console.warn('[rust-bridge] Framing error, reconnecting IPC socket:', err);
      socket?.destroy();
      return;
    }
    for (const frame of frames) {
      try {
        const msg = JSON.parse(frame.toString()) as RustToTsMessage;
        if (msg.type === 'pong') {
          lastPongAt = Date.now();
          continue;
        }
        if (msg.type === 'request_config_sync') {
          syncConfigToRust().catch(() => {});
          continue;
        }
        if (onMessage) onMessage(msg);
      } catch (err) {
        console.warn('[rust-bridge] Failed to parse message:', err);
      }
    }
  });

  socket.on('close', () => {
    console.log('[rust-bridge] Connection closed');
    stopHeartbeat();
    if (connected) lastDisconnectedAt = Date.now();
    connected = false;
    socket = null;
    void scheduleReconnect();
  });

  socket.on('error', (err: Error & { code?: string }) => {
    if (err.code === 'ENOENT' || err.code === 'ECONNREFUSED') {
      console.log('[rust-bridge] Rust proxy not ready, retrying...');
    } else {
      console.error('[rust-bridge] Socket error:', err.message);
    }
    stopHeartbeat();
    if (connected) lastDisconnectedAt = Date.now();
    connected = false;
    if (socket) {
      socket.destroy();
      socket = null;
    }
    void scheduleReconnect();
  });
}

async function scheduleReconnect(): Promise<void> {
  if (reconnectTimer || schedulingReconnect) return;
  schedulingReconnect = true;
  try {
    // 真正的断开时长：只有持续断开超过阈值（rust-proxy 可能挂了）才 auto-restart。
    const disconnectedDuration = lastDisconnectedAt ? Date.now() - lastDisconnectedAt : 0;

    // Auto-restart Rust if disconnected for too long
    if (disconnectedDuration > DISCONNECT_RESTART_THRESHOLD_MS && !restartingRust) {
      restartingRust = true;
      console.log(
        `[rust-bridge] Disconnected for ${Math.round(disconnectedDuration / 1000)}s, restarting Rust proxy...`,
      );
      try {
        const { restartRustProxy } = await import('./rust-process');
        const result = await restartRustProxy();
        if (!result.ok) {
          console.error('[rust-bridge] Rust restart failed:', result.error);
          restartingRust = false;
        } else {
          console.log('[rust-bridge] Rust proxy restarted, will reconnect');
        }
      } catch (err) {
        console.error('[rust-bridge] Failed to restart Rust:', err);
        restartingRust = false;
      }
      reconnectTimer = setTimeout(() => {
        reconnectTimer = null;
        connect();
      }, RECONNECT_DELAY_MS * 3);
      return;
    }

    reconnectTimer = setTimeout(() => {
      reconnectTimer = null;
      connect();
    }, RECONNECT_DELAY_MS);
  } finally {
    schedulingReconnect = false;
  }
}

async function buildSyncConfigPayload(): Promise<SyncConfigPayload> {
  // Dynamic imports to avoid circular deps at module load time
  const [
    { listConsoleProviderEntries },
    { listModelAliases },
    { getGatewayFailoverPolicy },
    { getGatewayTimeoutSettings },
    { listConcurrencyRules },
    { createHash },
  ] = await Promise.all([
    import('./console-provider-store'),
    import('./console-model-alias-store'),
    import('./gateway-failover'),
    import('./gateway-timeouts'),
    import('./concurrency-rule-store'),
    import('node:crypto'),
  ]);

  const [providers, aliasesRaw, failoverView, timeoutsView, concurrencyRules] = await Promise.all([
    listConsoleProviderEntries(),
    listModelAliases(),
    getGatewayFailoverPolicy(),
    getGatewayTimeoutSettings(),
    listConcurrencyRules(),
  ]);

  // Build aliases map (only enabled)
  const aliases: Record<string, AliasTarget> = {};
  for (const entry of aliasesRaw) {
    if (entry.enabled) {
      aliases[entry.alias] = {
        provider: entry.provider,
        model: entry.model,
        targets: entry.targets,
        visible: entry.visible,
        returnRealModel: entry.returnRealModel,
      };
    }
  }

  // Build API key list (all non-revoked keys with hashes)
  const { createDbClient } = await import('./db/client');
  const { consoleApiKeys } = await import('./db/schema');
  const { eq } = await import('drizzle-orm');

  const db = createDbClient();
  let apiKeysRaw: any[] = [];
  try {
    apiKeysRaw = await db.select().from(consoleApiKeys)
      .where(eq(consoleApiKeys.revoked, 0))
      .orderBy(consoleApiKeys.createdAt);
  } catch {
    console.warn('[rust-bridge] Failed to load API keys, skipping');
  }

  const api_keys: ApiKeyInfo[] = apiKeysRaw.map((row) => ({
    id: row.id,
    name: row.name,
    keyHash: row.keyHash,
    allowedModels: (() => {
      try { return JSON.parse(row.allowedModelsJson || '[]'); }
      catch { return []; }
    })(),
    costQuota: row.costQuotaMicrousd ?? null,
    costUsed: row.costUsedMicrousd ?? 0,
    quotaExhausted: row.costQuotaMicrousd != null && (row.costUsedMicrousd ?? 0) >= row.costQuotaMicrousd,
  }));

  return {
    providers,
    concurrencyRules: concurrencyRules.map(({ id, name, maxConcurrency }) => ({ id, name, maxConcurrency })),
    aliases,
    failover: {
      enabled: failoverView.enabled,
      retryAttempts: failoverView.retryAttempts,
      modelFallbackMode: failoverView.modelFallbackMode,
      maxFallbackAttempts: failoverView.maxFallbackAttempts,
      customModelFallbacks: failoverView.customModelFallbacks,
      retryOnTimeout: failoverView.retryOnTimeout,
      retryOnNetworkError: failoverView.retryOnNetworkError,
      retryOnStatusCodes: failoverView.retryOnStatusCodes,
      retryOnStatusRanges: failoverView.retryOnStatusRanges,
      circuitBreakerEnabled: failoverView.circuitBreakerEnabled,
      circuitBreakerFailureThreshold: failoverView.circuitBreakerFailureThreshold,
      circuitBreakerCooldownMs: failoverView.circuitBreakerCooldownMs,
    },
    timeouts: {
      connectTimeoutMs: timeoutsView.connectTimeoutMs,
      defaultFirstByteTimeoutMs: timeoutsView.defaultFirstByteTimeoutMs,
      streamFirstByteTimeoutMs: timeoutsView.streamFirstByteTimeoutMs,
      imageFirstByteTimeoutMs: timeoutsView.imageFirstByteTimeoutMs,
      responseIdleTimeoutMs: timeoutsView.responseIdleTimeoutMs,
    },
    api_keys,
  };
}
