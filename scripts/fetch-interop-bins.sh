#!/bin/sh
# Fetch stock restic and rest-server releases for crates/hodd/tests/rest_server.rs into
# interop-bin/. Their pinned versions are shared with the test through interop-versions.env.
set -eu

verify_sha256() {
    sha_expected=$1
    sha_asset_path=$2

    sha_expected=$(printf '%s' "$sha_expected" | tr 'A-F' 'a-f')
    case "$sha_expected" in
        '' | *[!0-9a-f]*)
            printf 'invalid pinned SHA-256 for %s\n' "$sha_asset_path" >&2
            return 1
            ;;
    esac
    if [ "${#sha_expected}" -ne 64 ]; then
        printf 'invalid pinned SHA-256 length for %s\n' "$sha_asset_path" >&2
        return 1
    fi

    if command -v sha256sum >/dev/null 2>&1; then
        sha_actual=$(sha256sum "$sha_asset_path") || return 1
    elif command -v shasum >/dev/null 2>&1; then
        sha_actual=$(shasum -a 256 "$sha_asset_path") || return 1
    else
        printf 'need sha256sum or shasum to verify %s\n' "$sha_asset_path" >&2
        return 1
    fi
    sha_actual=${sha_actual%% *}
    if [ "$sha_actual" != "$sha_expected" ]; then
        printf 'pinned SHA-256 mismatch for %s\n' "$sha_asset_path" >&2
        return 1
    fi
}

fetch_asset() {
    fetch_repo=$1
    fetch_version=$2
    fetch_asset_name=$3
    fetch_expected=$4
    fetch_asset_path=$5
    fetch_staging_dir=$6

    if [ -f "$fetch_asset_path" ] && verify_sha256 "$fetch_expected" "$fetch_asset_path"; then
        return 0
    fi
    if [ -f "$fetch_asset_path" ]; then
        printf 'cached asset failed pinned SHA-256; replacing %s\n' "$fetch_asset_path" >&2
    fi

    gh release download "v$fetch_version" --repo "$fetch_repo" \
        --pattern "$fetch_asset_name" --dir "$fetch_staging_dir" --clobber
    verify_sha256 "$fetch_expected" "$fetch_staging_dir/$fetch_asset_name"
    mv -f "$fetch_staging_dir/$fetch_asset_name" "$fetch_asset_path"
}

root=$(CDPATH= cd "$(dirname "$0")/.." && pwd)
. "$root/scripts/interop-versions.env"

bin=$root/interop-bin
mkdir -p "$bin"

scratch=$(mktemp -d "$bin/.fetch-interop.XXXXXX")
trap 'rm -rf "$scratch"' 0
mkdir "$scratch/restic" "$scratch/rest-server"

restic_asset="restic_${RESTIC_VERSION}_linux_amd64.bz2"
restic_binary="restic_${RESTIC_VERSION}_linux_amd64"
rest_server_asset="rest-server_${REST_SERVER_VERSION}_linux_amd64.tar.gz"

fetch_asset restic/restic "$RESTIC_VERSION" "$restic_asset" \
    "$RESTIC_LINUX_AMD64_SHA256" "$bin/$restic_asset" "$scratch/restic"

if ! bunzip2 -c "$bin/$restic_asset" >"$scratch/$restic_binary"; then
    exit 1
fi
chmod +x "$scratch/$restic_binary"
mv -f "$scratch/$restic_binary" "$bin/$restic_binary"

fetch_asset restic/rest-server "$REST_SERVER_VERSION" "$rest_server_asset" \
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
