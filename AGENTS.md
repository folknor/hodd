# hodd

Backup tool for Windows servers to a restic-format repository (rest-server on the NAS).
Built on rustic_core as a library, plus our own VSS requester crate.

- Design: `docs/design.md` (whole tool), `docs/design-vss.md` (`hodd-vss`).
- Background research: `~/Projects/mgmt/docs/backup-tool-research.md`.
- `research/` holds cloned reference sources and is gitignored. GPL sources there
  (mapache, pbsgui) are read for ideas only; never copy their code. restic (BSD) may be
  ported. Our code is MIT OR Apache-2.0 so it can go upstream to rustic.
- Build only through `brokkr` (`brokkr check`, `brokkr fmt`, `brokkr run`), never raw
  cargo. The `windows-msvc` lint sweep clippy-checks Windows code from Linux; it does not
  run it. Anything under `#[cfg(windows)]` is unproven until run on a Windows box.
- Repositories must stay restorable by stock restic. The interop test proves it against
  release binaries kept in `research/bin/` (fetch with `gh release download` from
  restic/restic and restic/rest-server):
  `HODD_RESTIC=<restic> HODD_REST_SERVER=<rest-server> brokkr check -- --test rest_server -- --ignored`
- rustic_core is patched (`[patch.crates-io]` in `Cargo.toml`, design §9) from
  `research/rustic_core-0.14.0-patched`, which is gitignored. Recreate it from the
  committed patch:
  ```sh
  cp -r ~/.cargo/registry/src/index.crates.io-*/rustic_core-0.14.0 research/rustic_core-0.14.0-patched
  git -C research/rustic_core-0.14.0-patched apply ../../patches/rustic_core-generic-attributes.patch
  ```
  (If the registry has no copy, any build with the patch line removed downloads it.)
  To change the patch: `git init` the tree before editing, commit the pristine state,
  and regenerate with `git diff --output=../../patches/rustic_core-generic-attributes.patch`.
  Its own tests run with a one-line `brokkr.toml` (`project = "rustic_core-patched"`) in
  that tree: `env -C research/rustic_core-0.14.0-patched brokkr test --debug -p
  "path+file://$PWD/research/rustic_core-0.14.0-patched#rustic_core@0.14.0" generic_attributes`.
