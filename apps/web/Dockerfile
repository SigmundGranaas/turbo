# Image for the Turbo web app — served at kart.sandring.no as `turbo-web`
# (replaces the old Flutter web image; same nginx-on-:8080 contract, so the k8s
# Deployment/Service/Ingress in infra/k8s/base/web.yaml are unchanged).
#
# Build context is `apps/` — it needs both `web/` (the React app) and
# `turbomap/` (the wgpu renderer compiled to WASM, a `file:` dep of the web app,
# so the `web/ ↔ turbomap/` sibling layout must be preserved in the image).
#
#   docker build --ssh default -f apps/web/Dockerfile -t turbo-web apps

# ── Stage 1: turbomap-core/-engine → wasm-bindgen pkg ───────────────────────
FROM rust:1.92-bookworm AS wasm
# protobuf-compiler: turbomap-mvt's build script (prost) needs `protoc`.
RUN apt-get update \
 && apt-get install -y --no-install-recommends protobuf-compiler \
 && rm -rf /var/lib/apt/lists/* \
 && rustup target add wasm32-unknown-unknown \
 && cargo install wasm-pack --locked
WORKDIR /src
COPY turbomap turbomap
# Release build → wasm-opt'd, smaller .wasm. Outputs to crates/turbomap-web/pkg.
# munch, which the renderer draws on, is private: cloned with the ssh key the build is handed, which is in no layer.
RUN mkdir -p -m 700 ~/.ssh \
 && echo 'github.com ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl' >> ~/.ssh/known_hosts \
 && git config --global url."ssh://git@github.com/SigmundGranaas/munch.git".insteadOf "https://github.com/SigmundGranaas/munch.git"
RUN --mount=type=ssh cd turbomap && CARGO_NET_GIT_FETCH_WITH_CLI=true ./crates/turbomap-web/build.sh --release

# ── Stage 2: React app (Vite) ───────────────────────────────────────────────
FROM node:22-bookworm-slim AS web
ENV COREPACK_ENABLE_DOWNLOAD_PROMPT=0
RUN corepack enable
WORKDIR /src/web
# Resolve deps first for layer caching. The `file:` dep resolves to
# ../turbomap/crates/turbomap-web/pkg, so the built pkg must be in place first.
COPY web/package.json ./
COPY --from=wasm /src/turbomap/crates/turbomap-web/pkg /src/turbomap/crates/turbomap-web/pkg
RUN pnpm install --no-frozen-lockfile
COPY web/ ./
# Gate the build on the architecture boundaries (eslint-plugin-boundaries) +
# lint. `pnpm build` runs tsc, so types are already gated; this adds the
# feature-slice tier enforcement so a boundary violation fails the image build.
RUN pnpm lint
RUN pnpm test
RUN pnpm build

# ── Stage 3: static nginx runtime (unprivileged, :8080) ─────────────────────
FROM nginxinc/nginx-unprivileged:1.27-alpine AS runtime
COPY web/nginx.conf /etc/nginx/conf.d/default.conf
COPY --from=web /src/web/dist /usr/share/nginx/html
EXPOSE 8080
