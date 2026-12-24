# Sourced by the fetch-*.sh scripts: download a GitHub release asset once and check it against
# its pinned SHA-256.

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

# fetch_asset REPO TAG ASSET SHA256 DESTINATION STAGING_DIR
fetch_asset() {
    fetch_repo=$1
    fetch_tag=$2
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

    gh release download "$fetch_tag" --repo "$fetch_repo" \
        --pattern "$fetch_asset_name" --dir "$fetch_staging_dir" --clobber
    verify_sha256 "$fetch_expected" "$fetch_staging_dir/$fetch_asset_name"
    mv -f "$fetch_staging_dir/$fetch_asset_name" "$fetch_asset_path"
}
