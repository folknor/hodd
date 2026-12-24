#!/usr/bin/env bash
# Makes the state of a server that ran an older hodd, for crates/hodd/tests/upgrade.rs.
#
#   scripts/make-upgrade-fixture.sh HODD OUTPUT
#
# HODD is the older hodd executable, built from a clone of this repository at the commit the
# fixture is named after. OUTPUT is a directory that does not exist yet. Needs bubblewrap,
# whose sandbox gives the state neutral paths and keeps the host's name out of it.
set -euo pipefail

[ $# -eq 2 ] || { echo "usage: $0 HODD OUTPUT" >&2; exit 2; }
hodd=$(realpath "$1")
mkdir "$2"
output=$(realpath "$2")

# Everything below runs in the sandbox, where OUTPUT is /srv/hodd.
bwrap --unshare-all --hostname fixture --clearenv \
    --setenv PATH /usr/bin --setenv TZ UTC --setenv LC_ALL C.UTF-8 \
    --ro-bind /usr /usr --symlink usr/bin /bin --symlink usr/lib /lib --symlink usr/lib64 /lib64 \
    --dir /etc --proc /proc --dev /dev \
    --bind "$output" /srv/hodd --ro-bind "$hodd" /srv/bin/hodd --chdir /srv/hodd \
    bash -s <<'EOF'
set -euo pipefail

# Runs a backup and checks its exit code.
backup() {
    local expected=$1 code=0
    /srv/bin/hodd backup --config "$2" || code=$?
    [ "$code" -eq "$expected" ] || { echo "backup exited $code, not $expected" >&2; exit 1; }
}

# config FILE PATHS EXTRA
config() {
    cat > "$1" <<TOML
version = 1

[repository]
url = "/srv/hodd/repo"
password-file = "/srv/hodd/password"
password-format = "plain"
host = "server"

[backup]
paths = ["$2"]
vss = "off"
state-dir = "/srv/hodd/state"
tags = ["site"]
$3
TOML
}

# A hook that kills hodd at the given point of the run, as a power loss would.
kill_at() {
    printf '\n[[hook]]\nname = "kill"\nwhen = "%s"\ncommand = ["/bin/sh", "-c", "kill -KILL $PPID"]\n' "$1"
}

mkdir -p state data/sub data/empty
printf 'secret\n' > password
printf 'alpha\n' > data/a.txt
printf 'beta\n' > data/sub/b.txt
: > data/sub/nothing
ln -s sub/b.txt data/link
ln data/a.txt data/hard
# More than one chunk, and small once compressed.
seq -f '%0120.0f' 1 20000 > data/chunks

config data.toml /srv/hodd/data ""
# Every host has /etc, so a test can continue this lineage. It is empty here, and the glob
# keeps a test from reading it elsewhere.
config etc.toml /etc $'\n[exclude]\nglobs = ["/etc/**"]'
config killed-before.toml /srv/hodd/data "$(kill_at before-snapshot)"
config killed-after.toml /srv/hodd/data "$(kill_at after-success)"

/srv/bin/hodd init --config data.toml
backup 0 data.toml
printf 'gamma\n' > data/sub/c.txt
backup 0 data.toml
printf 'x' > data/unreadable
chmod 0 data/unreadable
backup 3 data.toml
rm -f data/unreadable
backup 0 etc.toml
cp state/status.json status.json
backup 137 killed-before.toml
# Its snapshot is in the repository, but the journal does not say so.
backup 137 killed-after.toml
/srv/bin/hodd snapshots --json --config data.toml > snapshots.json

cp state/runs.jsonl runs.jsonl
rm -rf state data password data.toml killed-before.toml killed-after.toml
mv etc.toml hodd.toml
EOF
