#!/usr/bin/env bash
# Hash working-tree bytes, using the index only to enumerate tracked paths.
set -euo pipefail
export LC_ALL=C
cd -- "$(dirname -- "$0")/.."

if [[ ! -f Cargo.toml || ! -f Cargo.lock ]]; then
    printf '%s\n' 'source identity requires Cargo.toml and Cargo.lock' >&2
    exit 1
fi

source_paths() {
    git ls-files -z -- \
        crates/hodd crates/hodd-source crates/hodd-repo crates/hodd-vss \
        crates/hodd-test-fixture
    printf '%s\0' Cargo.toml Cargo.lock
    # The compiler and enabled features are not inputs: this names the source, not the
    # build. A toolchain file, if one is ever added, is hashed like source.
    for pin in rust-toolchain rust-toolchain.toml; do
        if [[ -f "$pin" ]]; then
            printf '%s\0' "$pin"
        fi
    done
    # Cargo auto-discovers this file, including before it is staged.
    printf '%s\0' crates/hodd/build.rs
}

hash_inputs() {
    printf '%s\0' hodd-source-v1
    source_paths | sort -zu | while IFS= read -r -d '' path; do
        # Omit deletions so staging a deletion does not change the digest.
        if [[ -e "$path" || -L "$path" ]]; then
            printf '%s\0' "$path"
        fi
    done | xargs -0 -r sha256sum --zero --
}

# sha256sum --zero frames each path and file digest without quoting or ambiguity.
digest=$(hash_inputs | sha256sum)
printf '%s\n' "${digest%% *}"
