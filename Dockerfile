# Chef stage for dependency analysis
# https://crates.io/crates/cargo-chef/0.1.73
FROM lukemathwalker/cargo-chef:0.1.73-rust-1.91.1-alpine3.22 AS chef
WORKDIR /app
RUN apk update && \
    apk add --no-cache clang lld llvm musl-dev make pkgconfig openssl-dev openssl-libs-static g++ libc-dev

# Planner stage - analyzes dependencies
FROM chef AS planner
COPY . .
# Compute a lock-like file for dependency installation
RUN cargo chef prepare --recipe-path recipe.json

# Builder stage - caches dependencies
FROM chef AS builder
COPY --from=planner /app/recipe.json recipe.json
# Build dependencies - this layer is cached as long as Cargo.toml/Cargo.lock don't change
RUN cargo chef cook --release --features duckdb-integration --recipe-path recipe.json

# Build the application.  `duckdb-integration` is non-default (it compiles the
# DuckDB C++ amalgamation); pass it explicitly so the shipped image keeps the
# `noetl iap` + `sink: duckdb:` capability it had before the feature was gated.
COPY . .
RUN cargo build --release --bin noetl --features duckdb-integration

# Shared runtime base: the binary on alpine.
FROM alpine:3.22.2 AS runtime-base
WORKDIR /app
RUN apk add --no-cache libgcc libxslt ca-certificates openssl
COPY --from=builder /app/target/release/noetl ./noetl

# Webhook service image (`--target serve`), the Cloud Run shape: playbooks
# baked in read-only, a non-root user, PORT=8080, webhook routes only. Build
# it locally (see docs/webhook-service-cloud-run.md); nothing here publishes
# or deploys anything.
#
#   podman build --target serve --build-arg PLAYBOOKS=path/to/playbooks -t noetl-serve .
#
# PLAYBOOKS is a directory in the build context holding only playbooks
# (everything in it is copied; the default is the demo routes, so pass yours).
# `serve --check --offline` runs at build time, so a playbook that cannot be
# served, or that the local runtime would refuse, fails the build.
FROM runtime-base AS serve
ARG PLAYBOOKS=examples/webhook
COPY ${PLAYBOOKS} /app/playbooks
RUN chmod -R a+rX,go-w /app/playbooks && \
    ./noetl serve --check --offline --webhooks --no-mcp --no-agents --playbooks /app/playbooks
USER 10001:10001
# HOME on /tmp: the rootfs can be read-only (Cloud Run gives /tmp in memory).
ENV PORT=8080 HOME=/tmp
EXPOSE 8080
ENTRYPOINT ["./noetl", "serve", "--webhooks", "--strict", "--no-rescan", "--no-mcp", "--no-agents", "--playbooks", "/app/playbooks"]

# Runtime stage (the default target: the CLI)
FROM runtime-base AS runtime
ENTRYPOINT ["./noetl"]
