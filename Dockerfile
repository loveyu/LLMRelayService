ARG BASE_IMAGE=oven/bun:1-slim

# ── Stage 1: Build frontend ───────────────────────────────────────────────────
FROM ${BASE_IMAGE} AS builder

WORKDIR /app

# Install dependencies (workspace-aware)
COPY package.json bun.lock bunfig.toml ./
COPY console/ai-proxy-dashboard/package.json ./console/ai-proxy-dashboard/
RUN bun install --frozen-lockfile

# Copy source and build frontend static assets
COPY . .
RUN bun run build

# Reinstall root production-only deps without peer type packages so dev tooling,
# @types/* and frontend workspace deps stay out of the runtime node_modules
RUN rm -rf node_modules && bun install --production --omit=peer --frozen-lockfile --filter llm-relay

# ── Stage 2: Runtime ───────────────────────────────────────────────────────────
FROM ${BASE_IMAGE} AS runner

WORKDIR /app

RUN mkdir -p /app/logs

# curl provides stable HTTP/HTTPS/SOCKS proxy support under the Bun runtime.
RUN dpkg -s ca-certificates curl >/dev/null 2>&1 \
  || (apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*)

# Copy TS runtime
COPY --from=builder /app/package.json /app/bun.lock /app/bunfig.toml ./
COPY --from=builder /app/node_modules ./node_modules
COPY --from=builder /app/src ./src
COPY --from=builder /app/drizzle ./drizzle
COPY --from=builder /app/dist ./dist
COPY --from=builder /app/drizzle.config.ts ./

# Copy pre-built Rust binary (built in CI)
COPY --chmod=755 rust-proxy/target/release/rust-proxy /usr/local/bin/rust-proxy

# Copy entrypoint script
COPY --chmod=755 docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh

ENV PORT=3000
ENV SERVER_HOST=0.0.0.0
ENV RUST_PROXY_PORT=3301
ENV RUST_PROXY_HOST=0.0.0.0
EXPOSE 3000 3301

HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
  CMD curl -fsS --noproxy '*' "http://127.0.0.1:${PORT:-3000}/health" && curl -fsS --noproxy '*' "http://127.0.0.1:${RUST_PROXY_PORT:-3301}/health"

ENTRYPOINT ["docker-entrypoint.sh"]
