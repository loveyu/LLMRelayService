ARG BUILDER_IMAGE=oven/bun:1-slim
ARG RUNNER_IMAGE=oven/bun:1-distroless

# ── Stage 1: Build frontend & bundle backend ──────────────────────────────────
FROM ${BUILDER_IMAGE} AS builder

WORKDIR /app

# Install dependencies (workspace-aware)
COPY package.json bun.lock bunfig.toml ./
COPY console/ai-proxy-dashboard/package.json ./console/ai-proxy-dashboard/
RUN bun install --frozen-lockfile

# Copy source, build frontend static assets, and bundle TS backend into a single file
COPY . .
RUN bun run build \
  && mkdir -p /app/bundle/src /app/bundle/logs /app/bundle/node_modules/@dqbd/tiktoken /app/syslib \
  && bun build src/server.ts --target=bun --outdir=/app/bundle/src --external @dqbd/tiktoken --minify \
  && cp src/degraded.html /app/bundle/src/ \
  && cp -r dist drizzle /app/bundle/ \
  && cp package.json bunfig.toml /app/bundle/ \
  && cp \
    node_modules/@dqbd/tiktoken/package.json \
    node_modules/@dqbd/tiktoken/tiktoken.js \
    node_modules/@dqbd/tiktoken/tiktoken.cjs \
    node_modules/@dqbd/tiktoken/tiktoken_bg.js \
    node_modules/@dqbd/tiktoken/tiktoken_bg.cjs \
    node_modules/@dqbd/tiktoken/tiktoken_bg.wasm \
    /app/bundle/node_modules/@dqbd/tiktoken/ \
  && LIBGCC_PATH=$(ls /usr/lib/*-linux-gnu/libgcc_s.so.1 /lib/*-linux-gnu/libgcc_s.so.1 2>/dev/null | head -n 1) \
  && LIBGCC_DIR=$(dirname "$LIBGCC_PATH" | sed 's|^/lib/|/usr/lib/|') \
  && mkdir -p "/app/syslib${LIBGCC_DIR}" \
  && cp -L "$LIBGCC_PATH" "/app/syslib${LIBGCC_DIR}/libgcc_s.so.1"

# ── Stage 2: Runtime (Debian distroless, glibc, no shell/curl) ────────────────
FROM ${RUNNER_IMAGE} AS runner

WORKDIR /app

COPY --from=builder /app/syslib/usr/lib /usr/lib
COPY --from=builder /app/bundle /app

# Copy pre-built Rust binary (built in CI)
COPY --chmod=755 rust-proxy/target/release/rust-proxy /usr/local/bin/rust-proxy

ENV PORT=3000
ENV SERVER_HOST=0.0.0.0
ENV RUST_PROXY_PORT=3301
ENV RUST_PROXY_HOST=0.0.0.0
EXPOSE 3000 3301

HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
  CMD ["/usr/local/bin/bun", "-e", "delete process.env.HTTP_PROXY; delete process.env.http_proxy; const p=process.env.PORT||'3000', r=process.env.RUST_PROXY_PORT||'3301'; const [a,b]=await Promise.all([fetch('http://127.0.0.1:'+p+'/health'), fetch('http://127.0.0.1:'+r+'/health')]); if(!a.ok||!b.ok) process.exit(1);"]

ENTRYPOINT ["/usr/local/bin/bun", "run", "/app/src/server.js"]
