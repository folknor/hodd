# hodd-repo

Restic-format repository access for hodd. hodd hard-forked rustic: this crate is ours and
does not track upstream.

## Provenance

- `src/` except `src/backends*`: `rustic_core` 0.14.0 as published on crates.io (upstream
  monorepo `rustic-rs/rustic_core`, path `crates/core`, commit
  `bf1de630bd2e9b3bc82b0b481c12a009f9e07874`).
- `src/backends/{choose,local,util}.rs`: `rustic_backend` 0.8.0 as published on crates.io
  (same commit, path `crates/backend`), without the rclone, REST and OpenDAL backends.

Copyright the rustic-rs team, licensed Apache-2.0 OR MIT (`LICENSE-APACHE`, `LICENSE-MIT`
in this directory, copied from upstream). hodd's changes are under the same terms.

## Changes from upstream

- `Node::generic_attributes` (`src/backend/node.rs`): restic's `generic_attributes` node
  field (Windows security descriptors, file attributes), placed between `meta` and
  `content` as restic writes it, with `PartialEq`/`Eq`/`PartialOrd`/`Ord` in field order.
  The `vfs.rs` node constructors and the `archiver::tree` insta snapshots carry it, and
  `serde_json` is built with `raw_value`.
- Crate renamed; imports, doctests and insta snapshot names follow.
- `rustic_backend`'s URL dispatch lost its feature-gated backends.
