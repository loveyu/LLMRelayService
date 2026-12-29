import { existsSync } from 'node:fs';

const SUPPORTED_PROXY_PROTOCOLS = new Set(['http:', 'https:', 'socks5:', 'socks5h:']);
const HTTP_PROXY_PROTOCOLS = new Set(['http:', 'https:']);
const MAX_RESPONSE_BYTES = 20 * 1024 * 1024;

export function getExternalResourceProxyUrl(): string | null {
  const value = process.env.EXTERNAL_RESOURCE_PROXY?.trim();
  if (!value) return null;

  let url: URL;
  try {
    url = new URL(value);
  } catch {
    throw new Error('EXTERNAL_RESOURCE_PROXY must be a valid proxy URL');
  }
  if (!SUPPORTED_PROXY_PROTOCOLS.has(url.protocol)) {
    throw new Error(`EXTERNAL_RESOURCE_PROXY protocol must be http, https, socks5, or socks5h; received ${url.protocol}`);
  }
  if (!url.hostname || !url.port) {
    throw new Error('EXTERNAL_RESOURCE_PROXY must include a hostname and port');
  }
  return url.toString();
}

export function redactProxyUrl(value: string): string {
  const url = new URL(value);
  if (url.username || url.password) {
    url.username = '***';
    url.password = '***';
  }
  return url.toString();
}

function escapeCurlConfig(value: string): string {
  return value.replaceAll('\\', '\\\\').replaceAll('"', '\\"');
}

function sanitizeProxyStderr(stderr: string, proxyUrl: string): string {
  const safeProxy = redactProxyUrl(proxyUrl);
  return stderr.replaceAll(proxyUrl, safeProxy).trim();
}

async function readBoundedStreamBytes(
  stream: ReadableStream<Uint8Array> | null,
  maxBytes: number,
): Promise<Uint8Array> {
  if (!stream) return new Uint8Array();
  const reader = stream.getReader();
  const chunks: Uint8Array[] = [];
  let total = 0;
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      if (!value || value.byteLength === 0) continue;
      if (total + value.byteLength > maxBytes) {
        await reader.cancel().catch(() => undefined);
        throw new Error(`External resource exceeded ${maxBytes} bytes`);
      }
      chunks.push(value);
      total += value.byteLength;
    }
  } finally {
    reader.releaseLock();
  }
  const merged = new Uint8Array(total);
  let offset = 0;
  for (const chunk of chunks) {
    merged.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return merged;
}

function resolveRustProxyBin(): string | null {
  const candidates = [
    process.env.RUST_PROXY_BIN,
    `${import.meta.dir}/../rust-proxy/target/debug/rust-proxy`,
    `${import.meta.dir}/../rust-proxy/target/release/rust-proxy`,
    '/usr/local/bin/rust-proxy',
  ];
  for (const candidate of candidates) {
    if (candidate && existsSync(candidate)) return candidate;
  }
  return null;
}

async function requestJsonThroughRustHelper(
  bin: string,
  url: string,
  proxyUrl: string,
  timeoutMs: number,
): Promise<unknown> {
  const child = Bun.spawn([bin, '--fetch-json'], {
    stdin: 'pipe',
    stdout: 'pipe',
    stderr: 'pipe',
  });

  try {
    child.stdin.write(JSON.stringify({
      url,
      proxy: proxyUrl,
      timeout_ms: timeoutMs,
      max_bytes: MAX_RESPONSE_BYTES,
    }));
    child.stdin.end();
  } catch {
    // 子进程可能提前退出，交由下方 exited/stderr 统一报错
  }

  const [exitCode, body, stderr] = await Promise.all([
    child.exited,
    readBoundedStreamBytes(child.stdout, MAX_RESPONSE_BYTES),
    new Response(child.stderr).text(),
  ]);
  if (exitCode !== 0) {
    throw new Error(sanitizeProxyStderr(stderr, proxyUrl) || `rust-proxy --fetch-json exited with code ${exitCode}`);
  }
  return JSON.parse(Buffer.from(body).toString('utf8')) as unknown;
}

async function requestJsonThroughCurl(url: string, proxyUrl: string, timeoutMs: number): Promise<unknown> {
  const child = Bun.spawn([
    'curl',
    '--silent',
    '--show-error',
    '--fail-with-body',
    '--location',
    '--max-redirs', '3',
    '--max-time', String(Math.ceil(timeoutMs / 1000)),
    '--compressed',
    '--max-filesize', String(MAX_RESPONSE_BYTES),
    '--config', '-',
    url,
  ], {
    stdin: 'pipe',
    stdout: 'pipe',
    stderr: 'pipe',
  });

  try {
    child.stdin.write(`proxy = "${escapeCurlConfig(proxyUrl)}"\n`);
    child.stdin.end();
  } catch {
    // 子进程可能提前退出触发 EPIPE，交由下方 exited/stderr 统一报错
  }

  const [exitCode, body, stderr] = await Promise.all([
    child.exited,
    readBoundedStreamBytes(child.stdout, MAX_RESPONSE_BYTES),
    new Response(child.stderr).text(),
  ]);
  if (exitCode !== 0) {
    throw new Error(sanitizeProxyStderr(stderr, proxyUrl) || `curl exited with code ${exitCode}`);
  }
  return JSON.parse(Buffer.from(body).toString('utf8')) as unknown;
}

async function requestJsonThroughProxy(url: string, proxyUrl: string, timeoutMs: number): Promise<unknown> {
  const parsed = new URL(proxyUrl);
  // HTTP/HTTPS 代理直接使用 Bun 原生 fetch，无需外部进程，适配 distroless 镜像
  if (HTTP_PROXY_PROTOCOLS.has(parsed.protocol)) {
    const response = await fetch(url, {
      proxy: proxyUrl,
      signal: AbortSignal.timeout(timeoutMs),
    } as Parameters<typeof fetch>[1]);
    if (!response.ok) throw new Error(`External resource responded with ${response.status}`);
    const body = await readBoundedStreamBytes(response.body, MAX_RESPONSE_BYTES);
    return JSON.parse(Buffer.from(body).toString('utf8')) as unknown;
  }

  // SOCKS5/SOCKS5H 代理优先走同容器内的 rust-proxy --fetch-json（无 curl 依赖），本地缺失二进制时回退 curl
  const rustBin = resolveRustProxyBin();
  if (rustBin) {
    return requestJsonThroughRustHelper(rustBin, url, proxyUrl, timeoutMs);
  }
  return requestJsonThroughCurl(url, proxyUrl, timeoutMs);
}

export async function fetchExternalJson(url: string, timeoutMs: number): Promise<unknown> {
  const proxyUrl = getExternalResourceProxyUrl();
  if (proxyUrl) return requestJsonThroughProxy(url, proxyUrl, timeoutMs);

  const response = await fetch(url, { signal: AbortSignal.timeout(timeoutMs) });
  if (!response.ok) throw new Error(`External resource responded with ${response.status}`);
  const body = await readBoundedStreamBytes(response.body, MAX_RESPONSE_BYTES);
  return JSON.parse(Buffer.from(body).toString('utf8')) as unknown;
}
