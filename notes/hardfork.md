# Hard fork of rustic_core / rustic_backend

Owner's ruling (2026-12-11): hodd hard-forks rustic. Upstream (rustic-rs/rustic and
rustic-rs/rustic_core) has a large backlog of open issues and PRs, several RUSTSEC
advisories among them, and we no longer track it or offer patches back. No looking back.

## HF1: Own the code, drop the rustic dependencies

The rustic code now lives in `crates/hodd-repo` and nothing depends on crates.io
`rustic_core`/`rustic_backend`; docs, patch and recreate steps are gone. Remaining: the
crate still carries code hodd does not use (most commands, vfs, local source and
destination, hot/cold, warm-up, the `clap`/`merge` features, rustic_backend's URL
dispatch). Prune it, then verify; the plan and rulings are in `notes/HF1-design.md`
(links 2 and 3).

## HF2: Upstream backlog sweep (after HF1)

Go through the open issues and open PRs of rustic-rs/rustic and rustic-rs/rustic_core,
and the RUSTSEC advisories against them and their dependencies, and decide for each
whether it applies to the code we forked. Everything that should be applied to our code
is filed as an entry in `notes/upstream.md`, each with the upstream link and what it
would change here; those entries then join this session's queue.
