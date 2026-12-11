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
- Removed the upstream repository maintenance, reporting, restore and VFS operations and
  their supporting tree, pack and index code. Removed local source scanning, stdin and
  command sources, hot/cold and warm-up support, and CLI-only features and dependencies.
  The archive path still writes the same format. It retains both chunkers, parent
  resolution, tree lookup, and the node attribute fields.
- Removed the upstream backend selector. hodd chooses REST or local storage and passes
  local options directly to `LocalBackend`. The post-create and post-delete hooks still
  parse shell words and run the resulting command directly.
- Retained `ConfigFile::is_hot` for existing repositories and reject hot-only configs on
  open. Retained the `jiff` re-export for hodd's existing callers.
- The hodd worker sets the snapshot's producer version from the executable package version.
  The library leaves the producer field empty by default. Error text identifies hodd and
  carries no default upstream documentation or issue destination.
