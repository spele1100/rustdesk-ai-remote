#!/usr/bin/env bash
# Build rd-mcp and rd-mcp-devices (release) and pack a release tarball:
#   rd-mcp-<version>-x86_64-unknown-linux-gnu.tar.gz
#     rd-mcp  rd-mcp-devices  headless-client  install.sh  README.md  LICENSE  SHA256SUMS
# The headless client is NOT built here: pass the path of an already built binary.
#
#   scripts/build-release.sh --client <path-to-headless-client> [--out <dir>] [--skip-build]
#   HEADLESS_CLIENT=<path> scripts/build-release.sh          (same as --client)
#   --out     output directory            (default: <crate>/dist)
#   --skip-build  do not run cargo (the binary in target/release must be current)
set -eu

here=$(cd "$(dirname "$0")" && pwd)
crate=$(cd "$here/.." && pwd)
name=rd-mcp
arch=$(uname -m)
case "$arch" in
    x86_64|amd64) target=x86_64-unknown-linux-gnu ;;
    aarch64|arm64) target=aarch64-unknown-linux-gnu ;;
    *) target="${arch}-unknown-linux-gnu" ;;
esac

client=${HEADLESS_CLIENT:-}
out="$crate/dist"
build=1
while [ $# -gt 0 ]; do
    case "$1" in
        --client) client=${2:?--client needs a path}; shift 2 ;;
        --out) out=${2:?--out needs a directory}; shift 2 ;;
        --skip-build) build=0; shift ;;
        -h|--help) sed -n '2,10p' "$0"; exit 0 ;;
        *) echo "$name: unknown argument: $1 (try --help)" >&2; exit 2 ;;
    esac
done
[ -n "$client" ] || { echo "$name: --client <path-to-headless-client> is required (this script does not build the client)" >&2; exit 2; }
[ -f "$client" ] && [ -x "$client" ] || { echo "$name: client '$client' is missing or not executable" >&2; exit 2; }
client=$(cd "$(dirname "$client")" && pwd)/$(basename "$client")

if [ "$build" = 1 ]; then
    (cd "$crate" && cargo build --release --locked)
fi
bin="$crate/target/release/$name"
devices="$crate/target/release/$name-devices"
[ -x "$bin" ] || { echo "$name: $bin not found" >&2; exit 1; }
[ -x "$devices" ] || { echo "$name: $devices not found (built from the same package)" >&2; exit 1; }

version=$("$bin" --version | awk 'NR==1 {print $2}')
[ -n "$version" ] || { echo "$name: cannot read the version from $bin --version" >&2; exit 1; }

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/root" "$out"
cp "$bin" "$stage/root/$name"
cp "$devices" "$stage/root/$name-devices"
cp "$client" "$stage/root/headless-client"
cp "$here/install.sh" "$stage/root/install.sh"
cp "$crate/README.md" "$stage/root/README.md"
[ -f "$crate/LICENSE" ] && cp "$crate/LICENSE" "$stage/root/LICENSE" || cp "$crate/../LICENSE" "$stage/root/LICENSE"
chmod 755 "$stage/root/$name" "$stage/root/$name-devices" "$stage/root/headless-client" "$stage/root/install.sh"
(cd "$stage/root" && sha256sum "$name" "$name-devices" headless-client install.sh README.md LICENSE > SHA256SUMS)

archive="$out/$name-$version-$target.tar.gz"
rm -f "$archive"
tar -C "$stage/root" -czf "$archive" "$name" "$name-devices" headless-client install.sh README.md LICENSE SHA256SUMS
chmod 644 "$archive"

echo "release: $archive"
echo "sha256:  $(sha256sum "$archive" | awk '{print $1}')"
