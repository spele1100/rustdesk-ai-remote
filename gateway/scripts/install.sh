#!/bin/sh
# Installer of rd-mcp (shipped inside the release tarball). POSIX sh, non-interactive: no prompts,
# no sudo. Copies rd-mcp, rd-mcp-devices, headless-client, README.md and LICENSE into
#   $RDMCP_PREFIX (if set)  else  $HOME/.local/opt/rd-mcp
# and verifies them against SHA256SUMS.
#
#   ./install.sh [--bin-dir <dir>] [--upgrade]
#     --bin-dir <dir>  also create <dir>/rd-mcp and <dir>/rd-mcp-devices symlinks; if <dir> is
#                      not writable a notice is printed and the install continues (exit 0)
#     --upgrade        allow replacing an existing installation
set -eu

prefix=${RDMCP_PREFIX:-}
[ -n "$prefix" ] || prefix="$HOME/.local/opt/rd-mcp"
bin_dir=
upgrade=0
while [ $# -gt 0 ]; do
    case "$1" in
        --bin-dir) [ $# -ge 2 ] || { echo "install.sh: --bin-dir needs a directory" >&2; exit 2; }; bin_dir=$2; shift 2 ;;
        --upgrade) upgrade=1; shift ;;
        -h|--help) sed -n '2,11p' "$0"; exit 0 ;;
        *) echo "install.sh: unknown argument: $1 (try --help)" >&2; exit 2 ;;
    esac
done

src=$(cd "$(dirname "$0")" && pwd)
for f in rd-mcp rd-mcp-devices README.md LICENSE SHA256SUMS; do
    [ -f "$src/$f" ] || { echo "install.sh: $f is missing next to install.sh ($src)" >&2; exit 1; }
done
has_headless=0
if [ -f "$src/headless-client" ]; then
    has_headless=1
fi
case "$prefix" in
    *[![:print:]]*|*" "*) echo "install.sh: unsupported characters in the install path: $prefix" >&2; exit 2 ;;
esac

if [ -e "$prefix/rd-mcp" ] && [ "$upgrade" = 0 ]; then
    echo "install.sh: $prefix already holds an installation of rd-mcp." >&2
    echo "install.sh: pass --upgrade to replace it." >&2
    exit 1
fi

# Verify the payload before anything is written.
if command -v sha256sum >/dev/null 2>&1; then
    (cd "$src" && sha256sum -c --quiet SHA256SUMS) || { echo "install.sh: checksum mismatch, nothing installed" >&2; exit 1; }
elif command -v shasum >/dev/null 2>&1; then
    (cd "$src" && shasum -a 256 -c --quiet SHA256SUMS) || { echo "install.sh: checksum mismatch, nothing installed" >&2; exit 1; }
else
    echo "install.sh: notice: sha256sum/shasum not found, checksums not verified"
fi

parent=$(dirname "$prefix")
mkdir -p "$parent" 2>/dev/null || { echo "install.sh: cannot create $parent (permission denied?)" >&2; exit 1; }

# Stage next to the destination, then move the files in one by one (replaces a running binary).
stage=$(mktemp -d "$parent/.rd-mcp-install.XXXXXX") || exit 1
trap 'rm -rf "$stage"' EXIT INT HUP TERM
cp "$src/rd-mcp" "$src/rd-mcp-devices" "$src/README.md" "$src/LICENSE" "$stage/"
chmod 755 "$stage/rd-mcp" "$stage/rd-mcp-devices"
if [ "$has_headless" = 1 ]; then
    cp "$src/headless-client" "$stage/"
    chmod 755 "$stage/headless-client"
fi

mkdir -p "$prefix"
for f in rd-mcp rd-mcp-devices README.md LICENSE; do mv -f "$stage/$f" "$prefix/$f"; done
if [ "$has_headless" = 1 ]; then
    mv -f "$stage/headless-client" "$prefix/headless-client"
fi

if [ -n "$bin_dir" ]; then
    if { [ -d "$bin_dir" ] || mkdir -p "$bin_dir" 2>/dev/null; } && [ -w "$bin_dir" ] && ln -sfn "$prefix/rd-mcp" "$bin_dir/rd-mcp" && ln -sfn "$prefix/rd-mcp-devices" "$bin_dir/rd-mcp-devices"; then
        echo "symlink: $bin_dir/rd-mcp -> $prefix/rd-mcp"
        echo "symlink: $bin_dir/rd-mcp-devices -> $prefix/rd-mcp-devices"
    else
        echo "notice: could not create $bin_dir/rd-mcp and $bin_dir/rd-mcp-devices (not writable); rd-mcp was installed anyway"
        echo "notice: add it to PATH yourself or retry with --bin-dir <writable directory>"
    fi
fi

echo "installed rd-mcp in $prefix"
echo "MCP host config: $prefix/rd-mcp --mcp-config"
echo "device store:    $prefix/rd-mcp-devices   (terminal UI: list, add, edit, remove devices)"
echo "health check:    $prefix/rd-mcp --doctor"
