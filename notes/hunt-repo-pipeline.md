# Hunt: repo-pipeline (hodd-repo archiver, packer, chunker, index, pipeline)

Scope walked: `archiver.rs`, `archiver/{file_archiver,parent,tree,tree_archiver}.rs`,
`blob/{packer,tree}.rs`, `chunker.rs`, `chunker/{fixed_size,rabin}.rs`, `index.rs`,
`index/indexer.rs`, `pipeline.rs`, `commands/backup.rs`, `parallelism.rs`, plus the
far ends in `hodd-source/src/source.rs` and `hodd/src/worker.rs` where a value crossed.

Overall: the stop/cancel design, the packer's per-type admission set, the
writer-before-index-before-snapshot ordering and the tree repair bookkeeping hold up
under the failure cases I traced (pack write failure, compression failure, panics,
cancel mid-file, parent root unreadable, tree read failures before and after a skip).
The findings below are what is left. None breaks restorability by stock restic.

## F1. Metadata-only files are reported as "size changed during read" on every run and never match their parent

Claim broken: `Progress::file_size_changed` / the worker's "changed files" group means
the file changed between stat and read (`file_archiver.rs` comment: "Live files and
filters can supply a different length from stat"); and `Parent::is_parent` claims an
unchanged file matches its parent so it is counted `files_unmodified`.

Path: `hodd-source/src/source.rs`, `Kind::MetadataOnly` emits a `NodeType::File` node
whose `meta.size` is the stat size but whose opener is `BackupFile::empty` (reads 0
bytes). In `FileArchiver::process`, `filesize` (0) differs from `stat_size`, so
`p.file_size_changed(path, stat, 0)` fires; the worker files it under changed files
with "stat size N bytes, read 0 bytes". The node is then stored with `meta.size = 0`
(`backup_reader`). On the next run the stat size is N again, the parent node says 0,
so `is_parent` returns `NotMatched`: the file is counted in `files_changed` on every
backup forever, and is re-"read" (cheaply, but counted).

So every metadata-only file (offline/recall files etc.) produces two diagnostics per
run (the source's own "metadata only" note plus a false size-change) and inflates
`files_changed`. The code is what is wrong, not the docs: the archiver cannot tell a
deliberately empty reader from a truncated one. Fix direction: let the source mark the
entry as metadata-only (e.g. a node/entry flag or an `open` variant) so the archiver
skips the size-change report and records size consistently, or have the source set
`meta.size = 0` on the node it emits so stat, read and parent agree.

## F2. A cancelled or failed backup discards the index entries of packs it already wrote

Claim broken: `Packer` docs and `crates/hodd-repo/README.md` ("waits for a write
already in progress and its index entry"); the implication that a written pack is
indexed.

`Actor` writes a pack and calls `SharedIndexer::add`, which only appends to the
in-memory `IndexFile`; the file is saved when it reaches 50 000 blobs or 5 minutes, or
in `Indexer::finalize`. `Archiver::run` returns at the first `stopped()?` before
`self.indexer.finalize()`, and nothing else saves the pending `IndexFile`. Every pack
written since the last periodic index save (up to five minutes of uploads) stays in
`data/` with no index file naming it. Stock restic stays consistent (they are
unreferenced packs, prune removes them), but the retry after a transient failure
re-uploads all of it, and the "its index entry" wording promises more than happens.
Either save the pending index on the stop path once both writers are joined (the packs
are complete and verified-written, so indexing them is safe even though no snapshot
follows), or reword the docs to say the entry is recorded in memory only.

## F3. Rabin chunker permanently shrinks its read buffer after one short read

Claim broken: `rabin::constants::BUF_SIZE` ("Buffer size used for reading").

`ChunkIter::next` refills with `self.reader.read(&mut self.buf[..])` and then
`self.buf.truncate(size)`. The buffer is never grown back, so after a read that
returns fewer than 4 KiB (pipes, network or filter readers, any `Read` that returns
short counts) every later read for the rest of that file is at most that size; one
1-byte read degrades the file to 1-byte `read` calls. Correctness is unaffected, but
throughput can collapse for any reader that returns partial reads. Fix: keep a separate
`filled` length (or `buf.resize(BUF_SIZE, 0)` before each read). Inherited from
upstream rustic. The 4 KiB size itself is also small for a byte-at-a-time loop fed by
VSS reads; worth a measurement.

## F4. A file entry without a reader is swallowed as a per-file source error

Claim broken: the archiver's stance (README: "a walk that closes a directory it never
opened stops the backup with an internal error instead of dropping the entry") and the
error's own `ErrorKind::Internal` + `ask_report()`.

`FileArchiver::process` builds an internal "Backup traversal did not provide a reader"
error for a `NodeType::File` entry with `open == None`, but returns it through `?` as
`FileError::Source`, which `walk` counts in `error_count` and drops the file. A walk
contract violation is thus treated like an unreadable file: the backup succeeds with
the file missing and only an error count. It should go to `cancel.fail` like the
directory-close case (or the source contract should allow `None` and the archiver
should store an empty file). Today hodd-source never emits a file with `open: None`,
so this is latent.

## F5. `ctime` is treated as matching whenever either side lacks it

Claim broken: `Parent::is_parent` doc ("type, size, mtime, device id, and ctime and
inode unless ignored"), and the device-id doc's own reasoning that "a zero on one side
is a gap, not a match".

`match_ctime = ignore_ctime || p_meta.ctime.zip(meta.ctime).is_none_or(eq)`: if the
source omits ctime (hodd-source drops out-of-range timestamps with a note) or the
parent node has none, ctime silently stops being compared, unlike device id where a
gap forces a reread. `mtime` has the same shape through `Option` equality (both `None`
compares equal). Low impact, but the doc and the device-id rationale say gaps should
not count as matches; either make a one-sided `None` a mismatch or document the
wildcard as for inode.

## Smaller observations (not claim breaks)

- `Parent::process` (including parent tree reads from the backend) runs inside the
  `ordered_map` input lock, so every parent tree read stalls all file readers. With a
  slow NAS this serialises the start of every directory. Prefetching parent trees on
  their own stage would decouple it.
- `Indexer::save` uploads the index file while holding the shared indexer's write lock,
  blocking both pack writers for the duration of that upload.
- `p.finish()` is only called on the success path of `Archiver::run`; a failed backup
  leaves the progress open (cosmetic, depends on the progress implementation).
- `PackSizeLimit::MAX` (4076 MiB) is far above what stock restic itself writes (its
  `--pack-size` caps at 128 MiB). Restic reads larger packs, but `restic check
  --read-data` and prune repack hold whole packs; a config that grows packs to GiB
  sizes is legal here and painful there. Not a format break.
