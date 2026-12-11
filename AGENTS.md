# hodd

Backup tool for Windows servers to a restic-format repository (rest-server on the NAS).
Built on `crates/hodd-repo`, our hard fork of rustic_core (no upstream tracking; design §1,
§9), plus our own VSS requester crate.

- Design: `docs/design.md` (whole tool), `docs/design-vss.md` (`hodd-vss`).
- Background research: `~/Projects/mgmt/docs/backup-tool-research.md`.
- `research/` holds cloned reference sources and is gitignored. GPL sources there
  (mapache, pbsgui) are read for ideas only; never copy their code. restic (BSD) may be
  ported. Our code is MIT OR Apache-2.0, as is the rustic code `hodd-repo` carries; keep
  upstream's licence files and record changes in that crate's README.
- There are no live hosts and no deployments. We keep no backwards compatibility: not in
  config keys, the worker protocol, `status.json`, the journal, cache layout or snapshot
  lineage. Rip and tear, move fast, break things. The one compatibility we keep is the
  next bullet's: repositories stay restorable by stock restic.
- Build only through `brokkr` (`brokkr check`, `brokkr fmt`, `brokkr run`), never raw
  cargo. The `windows-msvc` lint sweep clippy-checks Windows code from Linux; it does not
  run it. Anything under `#[cfg(windows)]` is unproven until run on a Windows box.
- Repositories must stay restorable by stock restic. On Linux x86_64, the interop test proves
  it against release binaries kept in `interop-bin/` during `brokkr check`. It fails when
  they are missing; fetch them with `scripts/fetch-interop-bins.sh`.
