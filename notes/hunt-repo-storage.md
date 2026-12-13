# Hunt: repo-storage (hodd-repo format, keys, crypto, cache, durable writes)

Scope read: backend/cache.rs, backend/decrypt.rs, backend/layout.rs, backend.rs
(write_atomically, AtomicFile), backends/local.rs, durable.rs, repository.rs,
commands/init.rs, commands/key.rs, repofile/keyfile.rs, crypto/aespoly1305.rs.
Followed process_data into blob/packer.rs.

Overall the format, crypto and durable-write code held up well: MAC is checked in
constant time before decrypting, key-file envelopes are bounded before scrypt, listing
is strict, no-clobber publication is correct on Unix (renameat2 / hard-link fallback)
and the Windows path uses write-through renames as documented. The findings below are
the gaps that remain.

## 1. Compressed empty blob is recorded as uncompressed (latent format violation)

`DecryptBackend::encrypt_data` (backend/decrypt.rs): with compression on, the data is
always zstd-encoded, but the uncompressed length is `NonZeroU32::new(data_len)`. For an
empty input that is `None`, so the blob is stored as a zstd frame while the index entry
(through packer.rs `compress_blob`) carries no `uncompressed_length`, i.e. claims an
uncompressed blob.

- Claim broken: the restic repository format (an index entry without
  `uncompressed_length` holds the plaintext directly); `process_data`'s own doc
  ("when compression is used, the uncompressed length").
- Effect: any reader, stock restic included, decrypts to the zstd frame bytes, which do
  not hash to the blob id (the hash of the empty string). With `extra_verify` the write
  fails verification instead, so the failure mode depends on a config flag.
- Reachability: latent. Tree blobs are never empty and the chunker should not emit an
  empty chunk, so nothing today is known to feed it an empty blob. But the function
  accepts one and silently produces a damaged entry. Fix: for `data.is_empty()` store
  uncompressed (restic does the equivalent: it only marks a blob compressed when it has
  a non-zero uncompressed length), or reject.

## 2. Cache doc claims "nothing is deleted", but two paths delete cached copies

`CachedBackend::read_full_verified_at_most` documents: "Nothing is deleted, so
concurrent readers, in this or another process, can never remove a good copy another
reader just published." The read path indeed never deletes. But:

- `CachedBackend::list_with_size` calls `Cache::remove_not_in_list`, deleting every
  cached file absent from (or differently sized than) the store listing just taken.
  A process whose store listing predates another process's write (cache root shared
  across configs, and `hodd snapshots` opens the cache without the run lock, per
  `Cache::new`'s own comment) deletes the copy the writer just published.
- `Repository::to_indexed_ids` evicts cached packs no index names; its doc already
  admits "a copy another process refills between the load and the removal can still go".

Consequence is only lost cache hits, never wrong data (every cache read is id- or
check-verified), so this is a documentation defect: the "never remove a good copy"
sentence is false for the cache as a whole. Reword it to scope the guarantee to the
read path.

Related smell: `remove_not_in_list` routes through `Cache::remove`, which reports
`NotFound` as an error, so a concurrent removal by another process (or the
`to_indexed_ids` eviction) surfaces as a "Failed to remove some files from the cache"
warning for a file that is in the desired state.

## 3. CACHEDIR.TAG is never repaired once a write of it fails

`ensure_cachedir_tag` (cache.rs) creates the tag with `create_new` and `write_all`, no
temp-and-rename. If the write fails (full disk) or the process dies between create and
write, an empty or truncated `CACHEDIR.TAG` stays. The first `Cache::new` returns an
error (cache disabled for that run, with a warning), every later one sees
`AlreadyExists` and succeeds, so the cache silently stays untagged.

- Claim broken: the function name and the tag's purpose (Cache Directory Tagging spec:
  the file must begin with the signature). Its doc comment does say "whatever its
  content", so the doc matches the code; the name `ensure_` and the spec do not.
  Fix: write it through `write_atomically` with replace, or accept an existing file only
  if it starts with the signature.

## 4. Temporary files of killed writers accumulate in the repository itself

`AtomicFile` names temps `<id>-tmp-<random>` next to their target. Killed writers leave
them; `remove_stale_cache_temps` only cleans the cache root. In a local repository
(`LocalBackend`) nothing ever removes them. hodd's listing ignores them, and stock
restic's backend layer skips names that are not ids, so restorability holds. Not a
contract break; flagged as a smell (unbounded garbage up to a pack size per kill in
`data/`), relevant only to the local backend.

## Checked and found consistent (no finding)

- `durable.rs`: Unix replace = rename + dir fsync; no-clobber via `RENAME_NOREPLACE` with
  hard-link fallback whose leftover source name is removed (TempPath drop) before the
  caller's directory sync. Windows: `ReOpenFile` with `DELETE` works because std opens
  with full sharing; legacy rename collision maps to `AlreadyExists`.
- `LocalBackend::write_file`: a taken name is accepted only as a regular file under the
  exact spelling with identical bytes, and the directory chain is synced on every write,
  so a retry after a failed sync repairs durability. Windows non-durability of directory
  entries is documented as an open limitation.
- `init`: key-before-config ordering, resume only with a single key that opens with the
  password and an empty store, post-publish key-list check. Concurrent init is
  documented as needing external serialization.
- Key files: envelope checks before scrypt, scrypt cost ceilings, padded base64 written,
  unpadded accepted, master-key JSON errors scrubbed of decrypted content.
- Crypto: Poly1305-AES over ciphertext with AES-128(k, nonce) pad, constant-time compare
  before decryption, all-zero nonce and short ciphertext refused as restic does.
- Decoding: `{`/`[` uncompressed vs `2` compressed matches restic; decoded size bounded
  by restic's own 16 GiB ceiling, and writes over it are refused.
- Cache fills: whole file hashed before commit; a store copy failing its id is never
  cached; partial hits are only served through the caller's check.
