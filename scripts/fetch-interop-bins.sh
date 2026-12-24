#!/bin/sh
# Fetch stock restic and rest-server releases for crates/hodd/tests/rest_server.rs into
# interop-bin/. Their pinned versions are shared with the test through interop-versions.env.
set -eu

root=$(CDPATH='' cd "$(dirname "$0")/.." && pwd)
. "$root/scripts/release-assets.sh"
. "$root/scripts/interop-versions.env"

bin=$root/interop-bin
mkdir -p "$bin"

scratch=$(mktemp -d "$bin/.fetch-interop.XXXXXX")
trap 'rm -rf "$scratch"' 0
mkdir "$scratch/restic" "$scratch/rest-server"

restic_asset="restic_${RESTIC_VERSION}_linux_amd64.bz2"
restic_binary="restic_${RESTIC_VERSION}_linux_amd64"
rest_server_asset="rest-server_${REST_SERVER_VERSION}_linux_amd64.tar.gz"

fetch_asset restic/restic "v$RESTIC_VERSION" "$restic_asset" \
    "$RESTIC_LINUX_AMD64_SHA256" "$bin/$restic_asset" "$scratch/restic"

if ! bunzip2 -c "$bin/$restic_asset" >"$scratch/$restic_binary"; then
    exit 1
fi
chmod +x "$scratch/$restic_binary"
mv -f "$scratch/$restic_binary" "$bin/$restic_binary"

fetch_asset restic/rest-server "v$REST_SERVER_VERSION" "$rest_server_asset" \
    "$REST_SERVER_LINUX_AMD64_SHA256" "$bin/$rest_server_asset" "$scratch/rest-server"
tar -xzf "$bin/$rest_server_asset" -C "$bin"

# Prune old Linux assets only after both pinned releases are ready.
for old in "$bin"/restic_*_linux_amd64 "$bin"/restic_*_linux_amd64.bz2 \
    "$bin"/rest-server_*_linux_amd64 "$bin"/rest-server_*_linux_amd64.tar.gz; do
    name=${old##*/}
    case "$name" in
        "$restic_asset" | "$restic_binary" | "$rest_server_asset" | "${rest_server_asset%.tar.gz}")
            continue
            ;;
    esac
    if printf '%s\n' "$name" | grep -Eq '^(restic_[0-9]+\.[0-9]+\.[0-9]+_linux_amd64(\.bz2)?|rest-server_[0-9]+\.[0-9]+\.[0-9]+_linux_amd64(\.tar\.gz)?)$'; then
        rm -rf -- "$old"
    fi
done
