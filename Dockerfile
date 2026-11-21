# Build artifacts only: no compiler, git or local agent toolchain is installed
# in the runtime image. All coding commands execute remotely through Buildr.
# Render runs x86 Linux. Override only the build-stage platform on ARM workstations
# to cross-compile natively instead of running the Rust compiler under emulation.
ARG BUILDER_PLATFORM=linux/amd64
FROM --platform=${BUILDER_PLATFORM} node:22-bookworm-slim AS frontend
WORKDIR /web
COPY web/package.json web/package-lock.json ./
RUN npm ci --no-audit --no-fund
COPY web/ ./
RUN npm run build

FROM --platform=${BUILDER_PLATFORM} rust:1.91.0-slim-bookworm AS builder
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates git gcc-x86-64-linux-gnu libc6-dev-amd64-cross && rm -rf /var/lib/apt/lists/*
RUN rustup target add x86_64-unknown-linux-gnu
WORKDIR /src
COPY . .
ENV CARGO_BUILD_JOBS=1 \
    CARGO_PROFILE_RELEASE_LTO=thin \
    CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 \
    CARGO_PROFILE_RELEASE_STRIP=symbols \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc \
    CC_x86_64_unknown_linux_gnu=x86_64-linux-gnu-gcc \
    AR_x86_64_unknown_linux_gnu=x86_64-linux-gnu-ar
RUN cargo build --locked --release --target x86_64-unknown-linux-gnu -p starkbot-backend --bin web --bin migrate --bin admin-key

FROM --platform=linux/amd64 debian:bookworm-slim AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 starkbot && useradd --uid 10001 --gid 10001 --create-home --home-dir /home/starkbot --shell /bin/sh starkbot \
    && install -d -o 10001 -g 10001 -m 0700 /home/starkbot/.ssh
COPY --from=builder --chown=10001:10001 /src/target/x86_64-unknown-linux-gnu/release/web /src/target/x86_64-unknown-linux-gnu/release/migrate /src/target/x86_64-unknown-linux-gnu/release/admin-key /usr/local/bin/
COPY --from=frontend --chown=10001:10001 /web/dist /opt/starkbot/web
USER 10001:10001
WORKDIR /tmp
ENV HOME=/home/starkbot WEB_ASSETS_DIR=/opt/starkbot/web HOST=0.0.0.0 PORT=8080 RUST_LOG=info
EXPOSE 8080
CMD ["/usr/local/bin/web"]
