#!/bin/sh
# Fetch the stock restic and rest-server release binaries that
# crates/hodd/tests/rest_server.rs runs against, into research/bin/.
# The versions must match RESTIC and REST_SERVER in that test.
set -eu

restic=0.20.0
rest_server=0.15.0

root=$(dirname "$0")/..
bin=$root/research/bin
mkdir -p "$bin"

if [ ! -x "$bin/restic_${restic}_linux_amd64" ]; then
    gh release download "v$restic" --repo restic/restic \
        --pattern "restic_${restic}_linux_amd64.bz2" --dir "$bin" --clobber
    bunzip2 -f "$bin/restic_${restic}_linux_amd64.bz2"
    chmod +x "$bin/restic_${restic}_linux_amd64"
fi

if [ ! -x "$bin/rest-server_${rest_server}_linux_amd64/rest-server" ]; then
    gh release download "v$rest_server" --repo restic/rest-server \
        --pattern "rest-server_${rest_server}_linux_amd64.tar.gz" --dir "$bin" --clobber
    tar -xzf "$bin/rest-server_${rest_server}_linux_amd64.tar.gz" -C "$bin"
fi
