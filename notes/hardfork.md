# Hard fork of rustic_core / rustic_backend

Owner's ruling (2026-12-11): hodd hard-forks rustic. Upstream (rustic-rs/rustic and
rustic-rs/rustic_core) has a large backlog of open issues and PRs, several RUSTSEC
advisories among them, and we no longer track it or offer patches back. No looking back.

## HF1: Own the code, drop the rustic dependencies

The rustic code lives in `crates/hodd-repo`. Links 1 and 2 cut over to the fork and
pruned the unused commands and backends. Link 3 verifies the resulting tree and closes
HF1. The plan and rulings are in `notes/HF1-design.md`.

## HF2: Upstream backlog sweep (after HF1)

Go through the open issues and open PRs of rustic-rs/rustic and rustic-rs/rustic_core,
and the RUSTSEC advisories against them and their dependencies, and decide for each
whether it applies to the code we forked. Everything that should be applied to our code
is filed as an entry in `notes/upstream.md`, each with the upstream link and what it
would change here; those entries then join this session's queue.
