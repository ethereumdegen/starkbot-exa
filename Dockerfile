# syntax=docker/dockerfile:1
# Stateless image for linux/amd64 and linux/arm64; everything durable lives in the /data
# volume (database, generated keys, backups). Migrations run at boot; there is no
# separate migrate binary. Build artifacts only: no compiler, git or local agent
# toolchain is installed in the runtime image (coding commands execute through Buildr).
#
# The web and Rust stages always run on the build machine's platform ($BUILDPLATFORM)
# and cross-compile for the requested $TARGETPLATFORM, so no compiler runs under QEMU:
#   docker buildx build --platform linux/amd64,linux/arm64 -t starkbot-exa .
# Only the final stage's single RUN executes as the target architecture (QEMU when it
# differs from the build machine). See docs/hosting.md, "Building the image".
ARG RUST_VERSION=1.91.0
ARG LITESTREAM_VERSION=0.5.19

FROM --platform=$BUILDPLATFORM node:22-bookworm-slim AS frontend
WORKDIR /web
COPY web/package.json web/package-lock.json ./
RUN npm ci --no-audit --no-fund
COPY web/ ./
RUN npm run build

FROM --platform=$BUILDPLATFORM rust:${RUST_VERSION}-slim-bookworm AS builder
ARG TARGETARCH
# The cross C toolchain (bundled SQLite and ring compile C) when the target
# architecture differs from the build machine's; the rust image's gcc otherwise.
RUN set -eu; \
    case "$TARGETARCH" in \
      amd64) triple=x86_64-unknown-linux-gnu gnu=x86_64-linux-gnu cross_gcc=gcc-x86-64-linux-gnu ;; \
      arm64) triple=aarch64-unknown-linux-gnu gnu=aarch64-linux-gnu cross_gcc=gcc-aarch64-linux-gnu ;; \
      *) echo "unsupported TARGETARCH '$TARGETARCH' (linux/amd64 and linux/arm64 only)" >&2; exit 1 ;; \
    esac; \
    packages="ca-certificates"; \
    if [ "$(dpkg --print-architecture)" != "$TARGETARCH" ]; then \
      packages="$packages $cross_gcc libc6-dev-$TARGETARCH-cross"; \
    fi; \
    apt-get update; \
    apt-get install -y --no-install-recommends $packages; \
    rm -rf /var/lib/apt/lists/*; \
    rustup target add "$triple"; \
    upper=$(echo "$triple" | tr 'a-z-' 'A-Z_'); \
    { \
      echo "export CARGO_BUILD_TARGET=$triple"; \
      echo "export CARGO_TARGET_${upper}_LINKER=$gnu-gcc"; \
      echo "export TARGET_CC=$gnu-gcc TARGET_AR=$gnu-ar"; \
    } > /cargo-target.env
WORKDIR /src
COPY . .
# Unset builds with every core; set a number on small builders to bound memory. (Not
# named CARGO_BUILD_JOBS: a build arg is also an environment variable, and cargo would
# reject an empty one.)
ARG BUILD_JOBS
ENV CARGO_PROFILE_RELEASE_LTO=thin \
    CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 \
    CARGO_PROFILE_RELEASE_STRIP=symbols
RUN set -eu; \
    . /cargo-target.env; \
    cargo build --locked --release ${BUILD_JOBS:+--jobs "$BUILD_JOBS"} -p starkbot-backend --bin web; \
    install -D -m 0755 "target/$CARGO_BUILD_TARGET/release/web" /out/web

# Litestream (optional continuous replication), pinned and checksum-verified.
FROM --platform=$BUILDPLATFORM debian:bookworm-slim AS litestream
ARG TARGETARCH
ARG LITESTREAM_VERSION
ARG LITESTREAM_SHA256_AMD64=35d6df14ea5462e442a56f819318a6fd305ae7d9f8a5d9b71b27662124c2ec87
ARG LITESTREAM_SHA256_ARM64=031b0929c903a52b3a90177f16c168b837bd01978027237806fdca88bbd970f9
RUN set -eu; \
    case "$TARGETARCH" in \
      amd64) asset=x86_64 sha256=$LITESTREAM_SHA256_AMD64 ;; \
      arm64) asset=arm64 sha256=$LITESTREAM_SHA256_ARM64 ;; \
      *) echo "unsupported TARGETARCH '$TARGETARCH'" >&2; exit 1 ;; \
    esac; \
    apt-get update; \
    apt-get install -y --no-install-recommends ca-certificates curl; \
    rm -rf /var/lib/apt/lists/*; \
    curl -fsSL -o /tmp/litestream.tar.gz \
      "https://github.com/benbjohnson/litestream/releases/download/v${LITESTREAM_VERSION}/litestream-${LITESTREAM_VERSION}-linux-${asset}.tar.gz"; \
    echo "$sha256  /tmp/litestream.tar.gz" | sha256sum -c -; \
    mkdir -p /out; \
    tar -xzf /tmp/litestream.tar.gz -C /out litestream; \
    chmod 0755 /out/litestream

FROM debian:bookworm-slim AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 starkbot && useradd --uid 10001 --gid 10001 --create-home --home-dir /home/starkbot --shell /bin/sh starkbot \
    && install -d -o 10001 -g 10001 -m 0700 /home/starkbot/.ssh \
    && install -d -o 10001 -g 10001 -m 0700 /data
COPY --from=builder /out/web /usr/local/bin/web
COPY --from=litestream /out/litestream /usr/local/bin/litestream
COPY --chmod=0755 deploy/docker/entrypoint.sh /usr/local/bin/starkbot-entrypoint
COPY --from=frontend /web/dist /opt/starkbot/web
ENV HOME=/home/starkbot \
    DATA_DIR=/data \
    WEB_ASSETS_DIR=/opt/starkbot/web \
    HOST=0.0.0.0 \
    PORT=8080 \
    RUST_LOG=info
# Declared after the directory is created and owned by 10001, so a fresh named volume
# inherits that ownership.
VOLUME ["/data"]
USER 10001:10001
WORKDIR /data
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/starkbot-entrypoint"]
CMD ["/usr/local/bin/web"]
