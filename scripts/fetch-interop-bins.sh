#!/bin/sh
# Fetch stock restic and rest-server releases for crates/hodd/tests/rest_server.rs into
# interop-bin/. Their pinned versions are shared with the test through interop-versions.env.
set -eu

verify_sha256() {
    checksum_file=$1
    asset_name=$2
    asset_path=$3

    if ! expected=$(awk -v asset="$asset_name" '
        {
            name = $2
            sub(/^\*/, "", name)
            sub(/^\.\//, "", name)
            if (name == asset) {
                checksum = tolower($1)
                count++
            }
        }
        END {
            if (count != 1) exit 1
            print checksum
        }
    ' "$checksum_file"); then
        printf 'no unique SHA-256 entry for %s in %s\n' "$asset_name" "$checksum_file" >&2
        return 1
    fi
    case "$expected" in
        '' | *[!0-9a-f]*)
            printf 'invalid SHA-256 entry for %s in %s\n' "$asset_name" "$checksum_file" >&2
            return 1
            ;;
    esac
    if [ "${#expected}" -ne 64 ]; then
        printf 'invalid SHA-256 length for %s in %s\n' "$asset_name" "$checksum_file" >&2
        return 1
    fi

    if command -v sha256sum >/dev/null 2>&1; then
        actual=$(sha256sum "$asset_path") || return 1
    elif command -v shasum >/dev/null 2>&1; then
        actual=$(shasum -a 256 "$asset_path") || return 1
    else
        printf 'need sha256sum or shasum to verify %s\n' "$asset_path" >&2
        return 1
    fi
    actual=${actual%% *}
    if [ "$actual" != "$expected" ]; then
        printf 'SHA-256 mismatch for %s\n' "$asset_path" >&2
        return 1
    fi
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

gh release download "v$RESTIC_VERSION" --repo restic/restic \
    --pattern SHA256SUMS --dir "$scratch/restic" --clobber
if [ ! -f "$bin/$restic_asset" ]; then
    gh release download "v$RESTIC_VERSION" --repo restic/restic \
        --pattern "$restic_asset" --dir "$bin" --clobber
fi
verify_sha256 "$scratch/restic/SHA256SUMS" "$restic_asset" "$bin/$restic_asset"

restic_tmp=$bin/.$restic_binary.tmp
if ! bunzip2 -c "$bin/$restic_asset" >"$restic_tmp"; then
    rm -f "$restic_tmp"
    exit 1
fi
chmod +x "$restic_tmp"
mv -f "$restic_tmp" "$bin/$restic_binary"

gh release download "v$REST_SERVER_VERSION" --repo restic/rest-server \
    --pattern SHA256SUMS --dir "$scratch/rest-server" --clobber
if [ ! -f "$bin/$rest_server_asset" ]; then
    gh release download "v$REST_SERVER_VERSION" --repo restic/rest-server \
        --pattern "$rest_server_asset" --dir "$bin" --clobber
fi
verify_sha256 "$scratch/rest-server/SHA256SUMS" "$rest_server_asset" "$bin/$rest_server_asset"
tar -xzf "$bin/$rest_server_asset" -C "$bin"
