#!/usr/bin/env bash
# Manage rd-mcp in an Apple Container (https://github.com/apple/container, macOS 26+).
#
# Usage:
#   docker/apple-container.sh build [--prebuilt <bin-dir>] [--arch arm64|amd64]
#   docker/apple-container.sh start [--config <path/to/rd-mcp.toml>] [--rosetta]
#   docker/apple-container.sh stop | restart | status | logs | doctor | shell
#   docker/apple-container.sh devices [rd-mcp-devices args...]
#
# Environment variables:
#   RDAI_TOKEN         Required for `start` (unless agent tokens are configured in --config)
#   RD_MCP_IMAGE       Image tag (default: rd-mcp:latest; or e.g.
#                      ghcr.io/spele1100/rustdesk-ai-remote:latest)
#   RD_MCP_NAME        Container name (default: rd-mcp)
#   RD_MCP_PORT        Host loopback port (default: 8090)
#   RD_MCP_BIND        Host bind IP (default: 127.0.0.1)
#   RD_MCP_DATA_DIR    Host data dir for devices & recordings (default: ~/.local/share/rd-mcp/container)
#   RD_MCP_CPUS        vCPU count (default: 2)
#   RD_MCP_MEMORY      Memory limit (default: 2G)
set -euo pipefail

SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
REPO_ROOT=$(cd "$SCRIPT_DIR/.." && pwd)

NAME="${RD_MCP_NAME:-rd-mcp}"
PORT="${RD_MCP_PORT:-8090}"
BIND="${RD_MCP_BIND:-127.0.0.1}"
DATA_DIR="${RD_MCP_DATA_DIR:-$HOME/.local/share/rd-mcp/container}"
CPUS="${RD_MCP_CPUS:-2}"
MEMORY="${RD_MCP_MEMORY:-2G}"
IMAGE="${RD_MCP_IMAGE:-rd-mcp:latest}"

require_container_cli() {
    if ! command -v container >/dev/null 2>&1; then
        echo "apple-container.sh: Apple 'container' CLI not found in PATH." >&2
        echo "Install it via: brew install container (requires macOS 26+ on Apple Silicon)." >&2
        exit 1
    fi
}

ensure_system_running() {
    if ! container system status >/dev/null 2>&1; then
        echo "Starting Apple container system service..."
        container system start
    fi
}

cmd="${1:-help}"
shift || true

case "$cmd" in
    build)
        require_container_cli
        ensure_system_running
        prebuilt=""
        arch="arm64"
        build_cpus="${RD_MCP_BUILD_CPUS:-4}"
        build_mem="${RD_MCP_BUILD_MEMORY:-8G}"
        while [ $# -gt 0 ]; do
            case "$1" in
                --prebuilt) prebuilt="${2:?--prebuilt requires a directory}"; shift 2 ;;
                --arch) arch="${2:?--arch requires arm64 or amd64}"; shift 2 ;;
                --tag|-t) IMAGE="${2:?--tag requires a tag}"; shift 2 ;;
                *) echo "Unknown build option: $1" >&2; exit 2 ;;
            esac
        done
        if [ -n "$prebuilt" ]; then
            echo "Building prebuilt OCI image '$IMAGE' (linux/$arch) from $prebuilt..."
            container build \
                -f "$REPO_ROOT/docker/Dockerfile.prebuilt" \
                --build-arg "BIN_DIR=$prebuilt" \
                --platform "linux/$arch" \
                -c "$build_cpus" -m "$build_mem" \
                -t "$IMAGE" "$REPO_ROOT"
        else
            echo "Building multi-stage OCI image '$IMAGE' (linux/$arch) from Containerfile..."
            container build \
                -f "$REPO_ROOT/Containerfile" \
                --platform "linux/$arch" \
                -c "$build_cpus" -m "$build_mem" \
                -t "$IMAGE" "$REPO_ROOT"
        fi
        ;;

    start)
        require_container_cli
        ensure_system_running
        config_file=""
        rosetta=0
        while [ $# -gt 0 ]; do
            case "$1" in
                --config) config_file="${2:?--config requires a TOML file path}"; shift 2 ;;
                --rosetta) rosetta=1; shift ;;
                --image) IMAGE="${2:?--image requires an image name}"; shift 2 ;;
                *) echo "Unknown start option: $1" >&2; exit 2 ;;
            esac
        done

        mkdir -p "$DATA_DIR/devices" "$DATA_DIR/recordings"

        args=(
            run -d --init
            --name "$NAME"
            -c "$CPUS"
            -m "$MEMORY"
            -p "${BIND}:${PORT}:8090"
            -v "$DATA_DIR/devices:/data/devices"
            -v "$DATA_DIR/recordings:/data/recordings"
            -e "RUST_LOG=${RUST_LOG:-info}"
        )
        if [ -n "${RDAI_TOKEN:-}" ]; then
            args+=(-e "RDAI_TOKEN=$RDAI_TOKEN")
        fi
        # Forward any RDAI_AGENT_* or *_BOT_TOKEN environment variables if present
        while IFS='=' read -r k _; do
            case "$k" in
                RDAI_AGENT_*|*_BOT_TOKEN) args+=(-e "$k=${!k}") ;;
            esac
        done < <(env)

        if [ "$rosetta" = 1 ]; then
            args+=(--rosetta --platform linux/amd64)
        fi

        cmd_args=(
            --http
            --listen 0.0.0.0:8090
            --devices-db /data/devices/devices.db
            --devices-key /data/devices/devices.key
        )
        if [ -n "$config_file" ]; then
            abs_cfg=$(cd "$(dirname "$config_file")" && pwd)/$(basename "$config_file")
            args+=(--mount "type=bind,source=$abs_cfg,target=/etc/rd-mcp/rd-mcp.toml,readonly")
            cmd_args+=(--config /etc/rd-mcp/rd-mcp.toml)
        fi

        container "${args[@]}" "$IMAGE" "${cmd_args[@]}"
        echo "rd-mcp started in Apple Container '$NAME'"
        echo "  Health:           http://${BIND}:${PORT}/healthz"
        echo "  REST API:         http://${BIND}:${PORT}/sessions"
        echo "  Streamable MCP:   http://${BIND}:${PORT}/mcp"
        echo "  Devices & QA dir: $DATA_DIR"
        ;;

    stop)
        require_container_cli
        container stop "$NAME" 2>/dev/null || true
        container delete "$NAME" 2>/dev/null || true
        echo "Stopped and removed Apple Container '$NAME'."
        ;;

    restart)
        "$0" stop
        "$0" start "$@"
        ;;

    status)
        require_container_cli
        container ls --all | grep -E "ID|$NAME" || true
        curl -fsS "http://${BIND}:${PORT}/healthz" 2>/dev/null && echo "" || echo "Healthcheck: unreachable"
        ;;

    logs)
        require_container_cli
        container logs -f "$NAME" "$@"
        ;;

    doctor)
        require_container_cli
        container exec "$NAME" /opt/rd-mcp/rd-mcp --doctor \
            --devices-db /data/devices/devices.db \
            --devices-key /data/devices/devices.key
        ;;

    devices)
        require_container_cli
        if [ $# -eq 0 ]; then
            container exec -it "$NAME" /opt/rd-mcp/rd-mcp-devices \
                --devices-db /data/devices/devices.db \
                --devices-key /data/devices/devices.key
        else
            container exec -i "$NAME" /opt/rd-mcp/rd-mcp-devices \
                --devices-db /data/devices/devices.db \
                --devices-key /data/devices/devices.key "$@"
        fi
        ;;

    shell)
        require_container_cli
        container exec -it "$NAME" /bin/sh
        ;;

    *)
        sed -n '2,20p' "$0"
        ;;
esac
