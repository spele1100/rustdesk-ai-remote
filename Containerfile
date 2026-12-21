# syntax=docker/dockerfile:1.7
# Multi-stage, multi-arch (linux/amd64 & linux/arm64) OCI image for rd-mcp + headless-client.
# Works with both Docker (`docker build -f Containerfile .`) and Apple Containers (`container build .`).

FROM rust:1-bookworm AS builder-gateway
ARG RDMCP_UPDATE_REPO=spele1100/rustdesk-ai-remote
ARG RDMCP_UPDATE_BASE_URL=""
ENV RDMCP_UPDATE_REPO=${RDMCP_UPDATE_REPO}
ENV RDMCP_UPDATE_BASE_URL=${RDMCP_UPDATE_BASE_URL}
WORKDIR /src/gateway
COPY gateway/ ./
RUN cargo build --release --locked --bin rd-mcp --bin rd-mcp-devices

FROM debian:trixie-slim AS builder-client
ARG DEBIAN_FRONTEND=noninteractive
ENV VCPKG_FORCE_SYSTEM_BINARIES=1
ENV VCPKG_ROOT=/vcpkg
ENV PATH="/root/.cargo/bin:${PATH}"

RUN apt-get update && apt-get install -y --no-install-recommends \
        build-essential \
        ca-certificates \
        clang \
        cmake \
        curl \
        git \
        libasound2-dev \
        libgstreamer-plugins-base1.0-dev \
        libgstreamer1.0-dev \
        libgtk-3-dev \
        libpulse-dev \
        libssl-dev \
        libunwind-dev \
        libva-dev \
        libvdpau-dev \
        libxcb-randr0-dev \
        libxcb-shape0-dev \
        libxcb-xfixes0-dev \
        libxdo-dev \
        libxfixes-dev \
        nasm \
        ninja-build \
        pkg-config \
        unzip \
        yasm \
        zip \
    && rm -rf /var/lib/apt/lists/*

# Install Rust toolchain
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable

# Build vcpkg dependencies (libvpx, libyuv, opus, aom) for the target architecture (amd64 or arm64)
RUN git clone --branch 2024.08.23 --depth=1 https://github.com/microsoft/vcpkg /vcpkg \
    && cd /vcpkg \
    && ./bootstrap-vcpkg.sh -disableMetrics \
    && ./vcpkg --disable-metrics install libvpx libyuv opus aom

WORKDIR /src
COPY . .
RUN cargo build --release --bin headless-client --features headless

FROM debian:trixie-slim AS runtime
ARG DEBIAN_FRONTEND=noninteractive

RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates \
        curl \
        ffmpeg \
        tesseract-ocr \
        libasound2t64 \
        libgstreamer1.0-0 \
        libgstreamer-plugins-base1.0-0 \
        libgtk-3-0t64 \
        libpulse0 \
        libssl3t64 \
        libxcb-randr0 \
        libxcb-shape0 \
        libxcb-xfixes0 \
        libxdo3 \
        libxfixes3 \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -r -m -d /data -s /usr/sbin/nologin rdmcp \
    && mkdir -p /opt/rd-mcp /data/devices /data/recordings /etc/rd-mcp \
    && chown -R rdmcp:rdmcp /data

COPY --from=builder-gateway /src/gateway/target/release/rd-mcp /opt/rd-mcp/rd-mcp
COPY --from=builder-gateway /src/gateway/target/release/rd-mcp-devices /opt/rd-mcp/rd-mcp-devices
COPY --from=builder-client /src/target/release/headless-client /opt/rd-mcp/headless-client
COPY LICENSE /opt/rd-mcp/LICENSE

RUN chmod 755 /opt/rd-mcp/rd-mcp /opt/rd-mcp/rd-mcp-devices /opt/rd-mcp/headless-client

USER rdmcp
WORKDIR /data
ENV HOME=/data \
    RUST_LOG=info \
    PATH="/opt/rd-mcp:${PATH}"

EXPOSE 8090

HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 \
    CMD sh -c 'curl -fsS http://127.0.0.1:8090/healthz || curl -fsSk https://127.0.0.1:8090/healthz' || exit 1

ENTRYPOINT ["/opt/rd-mcp/rd-mcp"]
CMD [ \
    "--http", \
    "--listen", "0.0.0.0:8090", \
    "--devices-db", "/data/devices/devices.db", \
    "--devices-key", "/data/devices/devices.key" \
]
