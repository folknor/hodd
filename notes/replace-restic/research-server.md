# `hodd serve`: replacing rest-server

Research only. Nothing was built or run: "verified" below means read in source, not executed.
Tags: **[V]** verified in source, **[I]** inferred, **[K]** general knowledge not checked here.

Versions read: rest-server tip `da3ebef` (0.15.0, the pinned release, plus CI, dependency and
packaging changes), rustic_server tip `2a4b4cc` (0.4.4), restic tip `c1812b9fb` (the interop
pin is 0.20.0), straumr-tls 0.0.1, straumr-time 0.0.1, ureq-proto 0.7.2.

## 0. Codex partner review

One codex session on profile `write-l4`, three exchanges, read-only by instruction; the working
tree was still clean afterwards. Session ID: `01a2a974-fdb8-7653-a83c-99b91c5043bc`. The text
below already carries the agreed result. The partner also only read source.

**Not reviewed: the partner declined these, so they rest on my reading alone.**

- The forged-duplicate prune attack (5.2, L1). It excluded "exploit validation".
- The rustic_server append-only bypass (3.2) and the security rows of the threat table (5.1).

**Confirmed by the partner in source**

- straumr-tls: blocking server role, groups, EMS default, RSA and ECDSA identities, no Ed25519,
  no resumption, quiet limit, `Truncated`, connector refuses a client identity.
- ureq-proto: framing checks, 128 headers, `consume_direct_read`, `abandon`, `log_data`.
- rest-server: `saveConfig` and `saveBlob` behaviour, quota root and quota errors, listings held
  in memory, server construction and shutdown, `TestAbortedRequest`.
- rustic_server: `read_dir` drops errors, `create_new` on the final name, no directory sync.
- The compat table in 7.1, with the corrections below. Client numbers: 600 s, 5 retries, 32 and
  90 s idle, 10 s restic handshake.
- L4, L5, L7, L8, L9, L11, L12; L10 for shards that already exist.
- The key-holding maintenance process outside the server, the admin socket, no network delete,
  one thread per connection.

**Changed after the review**

| Draft | Now | Why |
|---|---|---|
| The ureq-proto server module is already in our build | Only in the lockfile; enable its `server` feature | ureq 3.6.0 sets `default-features = false, features = ["client"]` |
| Repeated upload: same size is enough, and a damaged file is replaced | Hash the stored file; damage is a typed error and an alarm, never repaired by upload | Equal length does not prove equal bytes |
| Legacy writes and in-memory `locks/` for stock restic | Both dropped. REST is a read view for restic plus hodd's object paths | restic's reading commands take `--no-lock`, and the TLS interop test already uses it |
| Receive log written after publish, meaning unclear | The durable receipt is the commit; recovery rolls forward; snapshots get an intent record | A crash between publish and log lost which run had committed |
| One epoch, persisted live sessions | Generation, epoch, sequence and session are separate; admissions are durable, live leases are not | The epoch check gives safety, leases only liveness |
| Open, Draining, Deleting | Open, Draining, Frozen, Applying, plus a durable decision to apply | An interrupted maintenance had no defined recovery |
| Earliest received copy wins | Provenance only; a kept copy must also be verified | An early copy can rot |
| Age from wall time with `max(last, now)` | A separate retention clock | A non-decreasing time does not prove elapsed time |
| Views as of time T | Membership history and pinned inventories; the outside API is later work | A receive time cannot rebuild an inventory after deletions |
| Config upload seals the repository | The init session's end seals it | hodd and restic 0.20.0 write key then config; restic's tip reverses it |
| Packs limited to 256 MiB | Derived bound, shared with `parallelism/budget.rs` | 256 MiB was not proven sufficient |
| Client gives up after 31 s | 31 s is only the sleeps; requests add to it | `retry` in `rest.rs` |
| Retry a 400 on upload | Typed integrity error in hodd's protocol | A plain 400 does not say whether to retry |
| (missing) | Import step for changes made by stock prune (6.5) | I raised it in the second exchange; the partner agreed |

**Conceded by the partner**: maintenance may add repacked packs and indexes while backups run.
It first wanted exclusive publication, then found no losing interleaving under the rules in 6.4.
It also withdrew its call to redesign without persisted leases once the epoch carried safety.

**Still disputed: nothing.** The last exchange ended with "No remaining architectural dispute".
Its final corrections (snapshot recovery is not backup success, trash grace runs from actual
retirement, early purge respects pins, forget alone needs no epoch advance) are adopted below.

## 1. Conclusions

1. **straumr-tls has a real server role.** `ServerConfig`, `ServerPolicy`, `Identity`,
   `Connection::server`, and the blocking `TlsStream` serve TLS 1.2 and 1.3, with no feature
   flag. A Go client should interoperate (section 4), but the peer tests found upstream use
   OpenSSL only, so a hodd test must prove it with the pinned restic.
2. **An HTTP/1.1 server protocol engine is already in `Cargo.lock`.** `ureq-proto`, which ureq
   pulls in, has a sans-IO `server` module, strict about request framing. ureq builds it with
   only the `client` feature, so hodd adds a direct dependency with `server` on. A thread per
   connection over it needs no async runtime and no C.
3. **Append-only is much weaker than it sounds.** It stops deletion and overwriting through
   HTTP. It does not stop a client that holds the repository password from getting old data
   destroyed later, by maintenance. The worst case found: a forged index plus a forged pack
   can make stock `restic prune` discard the genuine pack and keep the forged one, and the
   default structural `check` afterwards does not notice (section 5.2). `--keep-within` does
   not help, because the snapshots survive and the blobs do not.
4. **The server's part of the answer is a receipt per object.** The server alone knows in which
   order objects arrived, from which principal and in which session. That gives maintenance
   provenance and an age floor no client can forge. It does not replace reading and verifying
   the copy that maintenance keeps.
5. **Deletion should not exist on the network listener.** Not a flag: no code path. All
   deletes go through a local admin socket, used by a separate maintenance process that holds
   the repository password. rustic_server shows why a check per handler is not enough: its
   append-only mode does not stop deletes at all (section 3.2).
6. **Server-side sessions with a fence replace lock files.** A snapshot upload is refused if
   anything was retired since its session began.
7. **Backpressure should be waiting, not refusing.** hodd's client sleeps only about 31 s in
   total over its retries and never reads `Retry-After`. A server that answers 429 or 503 at
   once while busy fails backups.
8. **Settle the commit and recovery contract first** (6.4). TLS, HTTP and the REST table are
   the easier part.
9. **The server cannot simply coexist with today's stock prune.** Stock prune changes the
   directory behind the server's records, so an explicit import step is needed (6.5).

Five invariants, agreed with the partner:

1. Every acknowledged publication has durable bytes, membership and operation identity.
2. Every repository view used for publication belongs to a generation and epoch that are still
   authorized at commit.
3. Frozen is a complete, stable inventory with no unresolved publications.
4. Maintenance changes have a durable decision to apply, and deterministic recovery.
5. Irreversible purge requires authorization from format-aware maintenance working on an
   established inventory.

## 2. What must be built

| Area | Minimum | Later |
|---|---|---|
| Transport | TCP listener or inherited systemd socket, TLS by default, plain HTTP only by explicit opt-in | mTLS, once the client can present an identity |
| HTTP | ureq-proto server loop, one thread per connection, deadlines, connection caps | - |
| Auth | one principal per client, random token, role, fixed repository | token rotation with overlap |
| Object API | restic's paths: HEAD, GET, single range, v2 listing for everyone; POST only inside a hodd session | drop the restic view when stock restic is no longer the checker |
| Store | streamed upload, SHA-256 check, durable no-replace publish, streamed listing, trash | fsync batching |
| Records | receipts with sequence numbers, retirements, purges, run records, generation, epoch, retention clock | as-of API for outside use |
| Coordination | sessions, leases, maintenance phases, commit fence, pinned reads | remote status page |
| Admin socket | maintenance plan, delete, early purge, import, principals, status | - |
| Limits | size per type, bytes and object counts per repository, free-space floor | rate limits |
| Operations | sd_notify, socket activation, bounded shutdown, metrics, health, access log | - |

The server can be Linux only.

## 3. What the existing servers learned the hard way

### 3.1 rest-server

| Lesson | Evidence | For hodd |
|---|---|---|
| **An upload cleanup deleted a good file.** The client noticed the broken connection first, retried and finished; the server then cleaned up the first attempt by name | 0.11.0 #142, `82816c6`, `TestAbortedRequest` | Only ever delete a temporary you own. `TempFile` already works this way. Port the test |
| Directory not synced after the rename | `2175029` | Have it (`sync_up_to`) |
| Config could be overwritten in append-only mode | #64 | Config is create-once, always |
| Username containing `/` mapped to another user's repository | #131, `33c41b5` | A principal names its repository in server config. Never derive a path from a username |
| `%2F` in paths, `.` components and depth tricks | #117; `723f29e`, `d4cd47e` | Match the raw path against an exact grammar and refuse any `%`. No decoding at all |
| Missing password file silently disabled auth | #60 | No implicit open mode |
| **A failed credential reload was not retried**, so removed users stayed valid | 0.15.0 #420 | On a failed reload keep the old set, retry, and raise an alarm metric. Same for certificates |
| Credential cache expiry bug | `d9feb75` | No cache needed with random tokens (section 6.3) |
| 401 without `WWW-Authenticate` | #376 | Send it |
| Unreadable files reported as 404 | `991c459` | Only `ENOENT` is 404. hodd's client reads 404 on config as "missing repository" |
| Delete retry failed | `a8fdca3` | Deletes are idempotent |
| Disk full needs its own status | `saveBlob` maps ENOSPC and EDQUOT to 507 | 507. Both clients treat it as permanent |
| Over-quota upload leaked a descriptor and a temporary | #385 | Ownership by RAII covers it |
| Stray files in `data/` broke listing | `22a6412` | `layout::list_files` already handles non-shards |
| Empty directory listed as `null` | `84a8b21` | `[]` |
| fsync-unsupported warning was inverted, then printed per request | `b2e8044`, `be14687` | Probe once at start-up and refuse (section 7.5) |
| Removing fadvise tricks gave "100% speedup" | `267ae63` | Leave the page cache alone |
| World-readable `.htpasswd` | 0.14.0 #318 | Create secrets 0600, refuse to start on looser modes |
| Init race: two concurrent `init` runs | restic unreleased #5717 | Serialise init on the server (section 5.4) |

**Still open in the current rest-server [V]:**

- `http.Server` in `main.go` sets only `Handler` and `TLSConfig`: no header, read, write or
  idle timeout and no connection limit. Slow connections hold resources for ever.
- `srv.Shutdown(context.Background())` has no deadline. One stalled upload blocks shutdown
  until systemd kills it.
- Temporaries (`<id>.rest-server-temp<n>`) of a killed process are never swept. They also
  appear in listings, which do not filter names.
- `saveConfig` writes straight to the final name with no temporary, no fsync, no size limit
  and no quota accounting. An interrupted `init` leaves a truncated config that an
  append-only client can neither replace nor delete.
- The quota covers the whole data directory, all repositories together, despite the
  "repository" naming.
- The quota checks and then adds, so concurrent uploads can overshoot. Its mid-write error is a
  plain error, which `saveBlob` maps to **500**, not 507, so clients retry a full quota.
- `saveBlob` creates missing parents, and `createRepo` is open in append-only mode, up to
  depth 2. A client can create many repositories, about 260 directories each.
- Certificates are loaded once. Renewal needs a restart.
- `saveBlob` stats and later renames, a check-then-act race. Harmless only because the
  content is hash-checked; with `--no-verify-upload` a client can replace files.
- Append-only still lets any client with access to a repository delete any lock in it.
- Listings build every entry and then the whole JSON in memory.

### 3.2 rustic_server: mostly a list of what not to do [V]

- **Append-only does not stop deletion.** `delete_file` and `delete_config` check
  `AccessType::Append`, not `Modify`, and `Acl::is_allowed` permits Append in append-only mode.
  Any client that may append may delete packs, snapshots and the config. The ACL is correct;
  the handlers pass it the wrong argument.
- Locks are always treated as `Read`, so read-only users create and delete locks.
- **Listings swallow errors**: `read_dir` uses `filter_map(Result::ok)`. A short listing of
  `snapshots/` handed to a prune destroys data. hodd's strict `list_files` is right, and the
  server must keep that property over the wire.
- Uploads go directly to the final name (`create_new`), so readers see partial files and a
  crash leaves a truncated one that blocks every retry. The file is synced
  (`Finalizer::finalize`), the directory is not, and the content is not checked.
- An existing name gives 500, and a missing file on GET gives 500.
- `list_files` copies the request's `Authorization` header into the response.
- `Htpasswd::to_file` opens without truncating, so deleting a user can leave a stale tail.
- Path traversal **[I]**: a decoded `%2F` in the repository parameter is joined to the root.
  With the ACL off this looks reachable.
- Worth taking: an ACL that names repositories explicitly with roles per user.

### 3.3 rustic_scheduler [V]

- Any peer that sends a known client name is that client; the server then sends it the
  repository options. Never hand out secrets on a claimed identity.
- History lives in memory only. A malformed handshake panics through `unwrap`. After a lost
  socket the first `select!` branch does not `break`, so the loop spins.
- Worth taking: the server knows which clients should have backed up, and records "missed"
  when they do not. With sessions, hodd gets that nearly free.
- Drop: push scheduling. The Windows task owns the schedule; the server owns admission.

## 4. TLS and HTTP

### 4.1 straumr-tls as a server [V]

- Build an `Identity` from a DER chain and `SigningKey::{Rsa, Ecdsa}`; then
  `ServerConfig::builder(ServerPolicy, identity)` and
  `TlsStream::new(socket, Connection::server(...))`. Keys load through
  `x509::AnyPrivateKey::from_pkcs8_pem`. Set ALPN to `http/1.1`.
- Ed25519 certificates are not supported. Document it.
  The type also covers ML-DSA and external signers; RSA and ECDSA are the subset hodd needs.
  A peer that sends no ALPN gets `Ok(None)`; treat that as HTTP/1.1.
- **The handshake has no deadline of its own.** Per-call timeouts still let one byte at a time
  through. `straumr_time::TimedSocket::read_until` and `write_until` take an absolute
  `Deadline`; a small adapter holds it across TLS calls. `read_until` returns data that is
  already there even after expiry, so check the deadline between operations too.
- `TimedSocket` needs straumr-time's `socket` feature, which adds `rustix`, not in `Cargo.lock`
  today. The alternative is a small poll wrapper over `libc`, which hodd already uses.
- A peer that sends 1 MiB without application data is cut off (`MAX_QUIET`).
- EOF without `close_notify` is `Truncated`. Between requests that is a normal end; inside a
  body it is a broken upload.
- Write failures are latched and surface on a later call. `flush` before counting a response
  as sent.
- No session resumption: each connection costs a full handshake. Cap concurrent ones.
- Client certificates are supported on the server (`ClientAuth`), but the ureq connector
  refuses a client identity, so mTLS needs work in straumr first.
- It is version 0.0.1 and would face the network, so keep the process unprivileged and
  without the repository password.

### 4.2 Will stock restic connect?

Expected yes **[I]**:

- restic offers HTTP/2 and HTTP/1.1 in ALPN. A server list of only `http/1.1` is a match.
- The server's groups are X25519MLKEM768, P-384 and X25519. Go 1.26's default hello shares
  X25519MLKEM768 **[K]**.
- TLS 1.2 requires Extended Master Secret by default; current Go sends it **[K]**.
- `TLSHandshakeTimeout` is 10 s in restic. Queueing handshakes for longer fails the checker.

Test it early: this is the one external assumption the TLS plan rests on.

### 4.3 HTTP/1.1 options

| Option | Verdict |
|---|---|
| **`ureq-proto::server` plus our own loop** | **Recommended.** In the lockfile, sans-IO, and one parser for client and server |
| `httparse` plus our own framing | Also in the lockfile. We would rewrite what ureq-proto already has |
| Fully hand-written | More work again, with the smuggling risks ours |
| `tiny_http` | Not in the graph. It owns accept, threads and timeouts, which is what we need to own **[K]** |
| hyper, axum | Need async. Against the goal |

ureq-proto facts **[V]**: `Reply<State>` runs from RecvRequest to Cleanup. Framing rejects
Transfer-Encoding with Content-Length, conflicting lengths, any coding but chunked, and
Transfer-Encoding on HTTP/1.0. `consume_direct_read` reads a body without an extra copy.
`abandon` answers early and marks the connection for closing. At most 128 headers, and **no
byte limit on the head**: cap it at 16 KiB and answer 431. With trace logging `log_data` logs
the whole request head, `Authorization` included; hodd's logging floor filters that today, so
keep the rule in the server.

Rules for our loop: require `Content-Length` on uploads (411 without); accept only `HTTP/1.1`;
origin-form paths only; one response header set, built from an enum. Also ours: which routes
take a body, `Expect: 100-continue`, keeping unread input between requests, and turning parser
errors into one bounded answer or a close. `try_request` consumes nothing for an incomplete
head, so the size cap must count the head alone, not body bytes from the same read.

## 5. Threat model: a compromised client with valid credentials

It holds the HTTP token **and** the repository password, since backups need both. So it can
read its whole history and produce perfectly valid encrypted files.

### 5.1 What append-only really guarantees

| Attack | rest-server append-only | Proposed `hodd serve` |
|---|---|---|
| Delete packs, indexes, snapshots, keys, config | Blocked | Blocked; no such code on this listener |
| Overwrite an object | Blocked. The name must be the content's SHA-256 | Same, with a no-replace rename |
| Replace the config | Blocked once it exists | Same, and sealed after init |
| **Delete locks** | **Allowed**, any lock, including one that prune holds | hodd does not rely on lock files. Leases belong to the principal that opened them |
| **Fill the disk** | Allowed up to a quota shared by all | Per-repository byte and object quotas, plus a free-space floor |
| Exhaust inodes | Allowed: empty repositories, tiny files, abandoned temporaries | Repositories exist only by server config; object quotas; temporaries swept |
| **Slow connections** | Allowed, unlimited | Deadlines, minimum progress, caps per principal and per address |
| **Forged snapshots** crowding out retention | Allowed | Receive times and session identity recorded (5.3) |
| **Forged index and pack** | Allowed | Recorded; prune must use it (5.2) |
| **Flood of key files** | Allowed; blocks opening (5.4) | Refused after init |
| Undecodable object in `index/` or `snapshots/` | Allowed; can break opens, checks and prune | Allowed, attributed, and an admin can quarantine it |
| Read old backups | Allowed | Allowed. A backup reads indexes and parent trees |
| Reach other clients' data | Prevented only with `--private-repos` | Always prevented |

What remains true under the proposal: **bytes acknowledged before the compromise stay
retrievable until maintenance deletes them.** Everything after that depends on maintenance not
trusting what the client wrote. State it in those words in the docs.

### 5.2 Forged index: the hole that matters for prune

Read in restic's `internal/repository/prune.go`, `packInfoFromIndex` and `decidePackAction`:

- Which copy of a duplicated blob is kept is decided **from index entries alone**.
- A pack whose blobs are all duplicates is taken as soon as the loop meets it. If the genuine
  pack is also all duplicates, the first one iterated wins. The client does not fully control
  the order, so the outcome is possible, not certain.
- A pack left with no used blobs is deleted. Nothing reads the surviving copy. The one check is
  that a needed pack's size matches its index entries.

So a client can upload a pack of the right size with rubbish at the claimed offsets and an
index claiming that it holds the blobs of an old snapshot. If the forged pack is the one
selected, prune deletes the genuine pack. hodd's post-prune `check` is structural unless
`--read-data` is given, so it is expected to pass. This follows from the code; I did not build
a reproduction, and the partner did not review it.

What the server contributes (the algorithm is for the prune researcher):

- Receive order, principal and session for every pack and index. This is provenance, **not**
  proof that a copy is readable: an early copy can rot.
- So the requirement for prune is: before redundant copies are irreversibly retired, every
  required blob they hold has a **verified** retained copy.
- The server refuses to delete an object younger than a configured floor.
- Deletes go to a server-owned trash first (6.4). That also guards against bugs in hodd's own
  new prune.

### 5.3 Receive times

- Snapshot `time`, `hostname` and tags are inside the encrypted file, all chosen by the
  client. The server cannot read them and should not try.
- Record: sequence number, object id, type, size, wall time, retention time, principal, session
  and `run_id`. Keep it outside the restic directory layout, append-only, synced before the ack.
- **Order comes from the sequence number**, never from a clock.
- mtime is not evidence. On import of an existing repository, record "imported at T".
- **Two clocks.** Wall time is for people. Minimum ages use a retention clock: seconds counted
  from a monotonic source while the server runs, saved regularly. After downtime it gets no
  credit by default; an admin may grant it. No local method can tell a long power-off from a
  clock that jumped, so the safe default is to keep data a little longer.
- Record removals and purges too. With both, the inventory at sequence N can be listed after an
  incident, and restored as long as nothing in it was purged. An API for outside use can wait.

### 5.4 Keys and config

- hodd tries at most `MAX_KEY_FILES_PER_OPEN` = 16 key files, and restic at most `maxKeys` =
  20. An append-only client that uploads more can stop both from opening the repository.
- So a repository goes `Uninitialized -> Initializing -> Sealed`. `keys/` and `config` are
  writable only by the one init session, whose successful end seals both. Later key changes go
  through the admin socket.
- No single file marks completion: hodd and restic 0.20.0 write the key first, restic's tip
  writes the config first. An interrupted init can be resumed or discarded by an admin.

## 6. Design

### 6.1 Processes

```
clients --TLS--> hodd serve (unprivileged, no repository password)
                   |  object store, receive log, sessions
                   |  unix socket (admin): phases, delete, status
                 hodd maintenance (own unit, holds the password)
                   reads packs straight from disk, asks the server to delete
```

Maintenance beside the server, not inside it: the network-facing process never holds a
repository password; a prune that exhausts memory cannot take the server down; `LoadCredential`
keeps working; the server stays up and other repositories are unaffected.

The server must be the **only writer**. Hold a `flock` on the repository directory for its
lifetime. New files from maintenance (repacked packs, new indexes) also go in through the
server, so they are logged and fenced like any other.

Shapes weighed: a port of rest-server with prune while it is stopped (keeps every weakness);
prune inside the server (puts the password in the network process); only our own protocol
(loses stock restic as checker); and the chosen one, which is the partner's sharpening of my
draft: **hodd's protocol for writing, a restic-compatible view for reading**, over one store.

### 6.2 Two layers, one listener

```
/<repo>/{config, keys/, snapshots/, index/, data/}     restic's paths: read by anyone
                                                       authorized, written only in a session
/.hodd/v1/...                                          hodd's own
```

Repository names come from server config and match `[a-z0-9][a-z0-9_-]*`, minus the type names,
so `/.hodd/` cannot collide. Both layers call the same store and the same gate. The restic view
is a thin adapter that can be deleted later.

| Request | Answer |
|---|---|
| `GET /.hodd/v1/hello` | version, capabilities, server time |
| `POST /.hodd/v1/repos/<r>/sessions` `{kind, run_id, expected_secs}` | `admitted {session, epoch, lease_secs}` or `wait {reason, poll_secs}` |
| `POST .../sessions/<s>/renew` | `ok`, or `lost {reason}` |
| `POST .../sessions/<s>/finish` `{outcome, snapshot}` | `ok`; repeatable |
| `GET .../runs/<run_id>` | what the server knows: state, objects, snapshot, times |

Object requests carry `Hodd-Session: <s>`, and each one also renews the lease.
`GET .../runs/<run_id>` turns `commit = unknown` into a question the server can answer.

Coexistence rules:

- **Every write needs a session.** Stock restic cannot write through the server. Tests that
  seed with stock restic write to a local directory, which is then imported and served.
- Stock restic reads with `--no-lock`: check, restore, snapshots, ls, dump, find, stats and
  others take it. `locks/` lists as `[]` and accepts nothing, which removes a second,
  incompatible coordination system.
- A `--no-lock` reader is not covered by the gate and may hold an old index. Give the checker a
  pinned read, or run it while no maintenance is applying.
- `hello` is the capability check, and carries the maximum object size and the suggested number
  of parallel uploads. There is no fallback for older hodd versions.

### 6.3 Authentication and repositories

- Basic auth stays, since both clients have it: username = principal, password = a 256-bit
  random token that hodd generates. Store only its SHA-256 and compare in constant time.
  bcrypt and a cache exist for human-chosen passwords; a random token needs neither.
- Roles: `backup` (read, append, own sessions), `read` (restore, check), `init` (one time).
  Admin exists only on the unix socket, checked by socket permissions and peer credentials.
- One principal has exactly one repository. Any other path is 404, not 403.
- 401 closes the connection without reading the body. Limit failures per address.
- Refuse to start without TLS on a non-loopback address unless `insecure-http = true`.
- Reload certificates and principals on SIGHUP. Parse fully, then swap an `Arc`.

### 6.4 Coordination

Four separate things: the **generation** (which repository instance), the **epoch** (since when
a client's view is valid), the **sequence** (total order of commits), and the **session** (what
one principal may do, under one generation and epoch).

```
Open -> Draining -> Frozen -> Applying -> Open
```

- **Open**: backups run. Maintenance may read, plan and add repacked packs and indexes.
- **Draining**: new backup sessions get `wait`. Running ones continue. If they do not finish
  within the maintenance budget, maintenance gives up; it never kills a backup.
- **Frozen**: no publication is pending, including any waiting for its receipt. Maintenance
  **recomputes** reachability from the current snapshots and indexes. A plan made in Open is
  stale: a backup that finished since may use packs it calls unused.
- **Applying**: the full plan and the decision to apply it are durable before the first
  removal. Order: new packs, new indexes, retire old indexes, retire old packs. restic's
  `PrunePlan.Execute` and `MasterIndex.Rewrite` do it in this order.

Adding files in Open is safe under three rules: an index is published only after every pack it
names; nothing is removed outside Applying; the output of an aborted maintenance is ordinary
repository content that a later one may collect.

**The fence.** The epoch advances durably before the first change that invalidates a view,
which includes retiring an index, not only deleting a pack. Publishing requires a session of
the current epoch, checked under the same lock that moves the phase. The permit is held until
the receipt is durable. A client that slept through maintenance gets a typed 409 and must
rebuild its whole view: index, parent and deduplication state. Today `rest.rs` would only treat
409 as a permanent failure, so the restart needs work in the supervisor.

A session must be opened before the worker loads the index (`to_indexed_ids` in `worker.rs`)
and must last past the snapshot, because `check_artifacts` loads the index again.

**Leases are only for liveness.** About 5 minutes, renewed every minute by hodd's supervisor,
since the worker can be silent for long (VSS, hooks, scanning). Live leases are not persisted;
admissions are, as part of a run record:

```
Admitted -> Publishing(snapshot) -> Committed(snapshot, sequence) -> Finished(outcome)
```

One record type covers admission, snapshot intent and result. After a restart, a client that
was admitted before may continue if the epoch is unchanged and the phase is Open or Draining.
Draining then waits one full lease, with a fixed end, so that running backups can return.

**Commit and recovery.** The durable receipt is the commit. Recovery rolls forward, because the
directory must stay readable by stock restic on its own, so files and records must converge:

| Found at recovery | Action |
|---|---|
| Snapshot intent, file definitely absent | Publication failed |
| Snapshot intent, file present, no receipt | Verify the hash, sync, write the receipt, commit the run |
| Snapshot file without intent or receipt | Stop; an admin decides |
| Pack or index without receipt | Verify the hash, adopt with "session unknown" and a fresh age |
| Receipt without file or removal record | Stop; the repository is out of service |
| Maintenance interrupted before the decision to apply | Abandon it, keep what it added |
| Maintenance interrupted after the decision | Finish it |

An unreadable directory never counts as "absent". Recovery also runs after a failed receipt
write on a live server: all publishing and phase changes stop until it is done. A committed
snapshot proves only the publication, not that the backup run succeeded.

**Trash.** Retired files move to a server-owned directory, with both directories synced. Purge
is automatic when the plan is fully applied, its grace period has passed on the retention clock,
nothing pins the object and no recovery concerns it. Count the grace from the end of Applying,
not from the plan. Low space blocks backups and never purges by itself. An admin may purge
early, but not past a pin. Granting a pin and choosing what to purge are serialized.

Forget goes through the same path as prune. Alone it would not need an epoch advance: a backup
whose parent snapshot is forgotten still references blobs that exist. One path is simply less to
build and test.

What this offers the prune researcher: exclusion with a fence, a stable inventory, receive order
and provenance, a minimum age, a durable plan with recovery, trash and pinned reads. What it
asks of prune: reachability, choice of copies, and verification of what is kept.

### 6.5 Import, and living with stock prune

Until hodd has its own prune, `maintenance.rs` runs stock restic directly on the directory. That
removes files the server has receipts for and adds files it has none for. Recovery must not
guess at that. So there is an explicit admin operation, needed anyway to adopt an existing
repository:

1. Stop admissions, take exclusive ownership, record that outside maintenance begins.
2. Release the directory, run the existing maintenance, take ownership again.
3. Validate and import: unchanged objects keep their receipts, new ones are "imported at T",
   missing ones are recorded as retired outside.
4. Commit a new generation, which fences every earlier session, then reopen.

If step 2 fails, the repository stays closed until the import. **Stock prune bypasses the
trash**, so only a filesystem snapshot taken beforehand can undo it. Say so in the docs.

## 7. Behaviour in detail

### 7.1 What the compat API must answer

| Case | Answer | Why |
|---|---|---|
| Any success | exactly **200** | restic rejects anything else for POST, DELETE and HEAD; hodd's config probe also needs 200 |
| `POST ?create=true` | 200 if configured, else 403 | The directories already exist |
| Upload, name free | 200 after the durable publish | |
| HEAD | 200 with the exact `Content-Length` | restic's `Stat` rejects an unknown length |
| Upload, name taken, stored bytes verified | **200, once the receipt is durable** | rest-server says 403. See below |
| Upload, name taken, stored file damaged | typed integrity error, alarm | No repair through upload |
| Body does not match its name | 400, nothing stored | |
| Config exists, same bytes / other bytes | 200 / 403 | |
| Over quota, free-space floor, disk full | 507 | Permanent for both clients |
| Object too large for its type | 413 | |
| Stale session or wrong phase | 409 with a typed reason | Ends hodd's HTTP retries; the supervisor must then restart the run |
| Missing object | 404, only for `ENOENT` | |
| Listing a missing type directory | **`[]`** | restic treats 404 as empty; hodd's listing fails on it |
| Listing | content type exactly `application/vnd.x.restic.rest.v2` | restic compares the whole value; a charset parameter breaks it. Drop v1 |
| Range `a-b`, `a-` | 206 with `Content-Range` and exact `Content-Length` | hodd requires 206 and the range, and checks the length if present; restic can require the length. restic sends `bytes=0-` even for whole files |
| Range past the end | 416 with `bytes */size` | |
| Several ranges | ignore the header, 200 | Neither client sends them |
| GET without Range | 200 with `Content-Length`, no codings | |

**Why 200 for a repeated upload.** After a lost reply the client retries. rest-server answers
403, so hodd's `write_bytes` (packs, indexes, snapshots) fails although the data is safe. A 200
must mean: these bytes are stored under this name, durably, with a receipt. So hash the stored
file, sync its directory (the first attempt may have failed exactly there), make sure the
receipt exists, then answer. Equal size is not enough. The read is cheap in practice: encryption
uses a fresh nonce, so a pack name comes back only on a retry **[I]**. If the stored file is
damaged, answer with an integrity error and leave it as evidence; repair is an admin operation.

restic treats only 401, 403, 404, 416 and 507 as permanent, so it retries 400, 409 and 413. That
no longer matters, since it does not write through the server.

### 7.2 Upload path

1. Authorise, check phase, session and size class, then **reserve** the declared length
   against quota and free space, atomically. Release on any failure.
2. Create a temporary in a server-owned directory on the same filesystem. Prefer `O_TMPFILE`
   with `linkat`: a crash leaves nothing, and `linkat` never replaces. Fall back to a named
   temporary with the existing no-replace rename.
3. Preallocate when the length is known, ignoring `EOPNOTSUPP`.
4. Stream in chunks, hashing as it goes. Memory per upload is one buffer.
5. Compare the hash, `fsync` the file, publish, `fsync` the shard directory, append and sync
   the receive record, answer.
   For a snapshot, the run record says `Publishing(id)` before the publish.
6. A failure **before** publish: discard the temporary, answer with an error. Never retry
   `fsync` on the same file: a later success does not prove the earlier pages were written
   **[K]**. A failure **after** publish (directory or receipt): keep the file, stop publishing
   for this repository and run the recovery of 6.4.

Map every storage error the same way at every step. rest-server returns 507 for a full disk
while copying, but 500 if the sync finds it. Because the server owns the directory exclusively,
it can sweep its temporaries at start-up.

### 7.3 Sizes and limits

- A pack can exceed its target by its last blob and header. `parallelism/budget.rs` already
  computes that bound from `PACK_TARGET_CEILING` (128 MiB). Share the calculation, use it as
  the pack limit and announce it in `hello`.
- Count separately: committed objects, reserved uploads, temporaries, trash, records, and the
  space maintenance says it needs.
- Other types: reuse `max_stored`: config 1 MiB, key 64 KiB, index and snapshot 256 MiB.
- Per repository: bytes and object count per type. Warn before the limit.
- **Free-space floor**: refuse backup writes below it while still admitting maintenance.
  Pruning needs room to repack, so a client that fills the disk otherwise blocks the cure.

### 7.4 Connections, deadlines and backpressure

The numbers are starting points, not measurements.

| Limit | Suggested | Reason |
|---|---|---|
| Handshake plus first request head | 10 s total | restic itself gives up on TLS after 10 s |
| Idle keep-alive | **120 s** | hodd and restic both keep idle connections for 90 s. A shorter server limit closes them just as they are reused |
| Body | 60 s without progress, and slightly over 600 s in total | hodd's whole-request timeout is 600 s. The server's limit only cleans up after a client that vanished |
| Response write | 60 s without progress | |
| Connections | 256 total, 64 per principal, 16 per address before login | hodd keeps up to 32 idle |
| Concurrent handshakes | number of CPUs | Signatures are the unauthenticated CPU cost |
| Concurrent uploads writing | 4 to 8, configurable | A hard disk does worse with more |

- **At the upload limit, wait before reading the body**, at most about 30 s, then 503. That
  bounds one wait, not the upload: six attempts and the sleeps between them make about 211 s.
- Waiting is visible to the client as a stalled transfer. hodd allows 600 s per request,
  restic's watchdog 5 minutes without progress.
- Admit sessions with their declared parallelism in mind.
- Give reads and lease renewals their own capacity, so neither waits behind uploads.
- Long waits belong in session admission, where the client waits on purpose.
- Threads: one per connection, spawned with `thread::Builder` (`clippy.toml` bans
  `thread::spawn`), small stacks, buffers on the heap.

### 7.5 Listings and NAS filesystems

- rest-server does a `stat` per file, per listing. On a cold hard disk with hundreds of
  thousands of packs that can approach hodd's 600 s timeout **[I]**.
- Keep a catalogue in memory: id, size, sequence. It holds committed membership, built at
  start-up from the records and checked against the directories. Serve listings from it.
  Rescan periodically; a difference is an alarm and blocks maintenance.
- Serve listings chunked and streamed. If reading fails midway, **close without the final
  chunk**, so the client sees a broken body and retries. Never end a short listing cleanly.
- Keep `list_files`' strictness when building the catalogue.
- Start-up probe: create, `fsync`, rename without replacing, `fsync` the directory, delete. If
  any step is unsupported, refuse to start unless explicitly overridden.
- Check `statfs`: refuse NFS, SMB and FUSE by default.
- ZFS: preallocation does little; quotas appear as `EDQUOT` **[K]**.
- Treat `EROFS` and `EIO` as "repository out of service": stop admitting, alarm, keep reading.
- Recommend filesystem snapshots in the docs. They protect against a compromised server.

### 7.6 Operations

**systemd**

- Socket activation needs only `LISTEN_FDS`, `LISTEN_PID` and `LISTEN_FDNAMES`: no library, no
  C. systemd holds the socket across restarts, so connections queue instead of being refused.
- `sd_notify` is one datagram to `NOTIFY_SOCKET`. Use `Type=notify`, `READY=1` after probe and
  catalogue, and `EXTEND_TIMEOUT_USEC` during a long first scan.
- Start from rest-server's example unit, which is good. Differences:
  `RestrictAddressFamilies=AF_UNIX` for notify, and `LoadCredential` for the TLS key.

**Shutdown and restart**

- First SIGTERM: stop accepting, send `Connection: close`, finish requests in progress for a
  bounded time, then drop the rest. Set `TimeoutStopSec` above that. Exit 0.
- A client upload cut by a restart is retried, with about 31 s of sleeps in all. Without socket
  activation, connections are refused at once, so a longer restart fails backups.

**Metrics, health, logs**

- Write the Prometheus text by hand. Serve it on the admin socket or loopback only.
- Per repository: bytes and objects, quota used, uploads, hash mismatches, sync latency,
  sessions, **age of the last completed backup**, last maintenance. Per process: connections,
  queue time, rejected logins, reload failures, certificate expiry, free space, clock jumps.
- Labels come from configured names only. rest-server uses URL paths, which clients choose.
- Liveness: the accept loop responds. Readiness: storage writable, catalogue loaded, space
  above the floor.
- One structured line per write, delete, login failure and session change. Never log headers.

## 8. What must understand the format

| Part | Knows the format? |
|---|---|
| TLS, HTTP, auth, sessions, quotas, metrics, admin | No |
| Object store: types, SHA-256 names, two-digit shards, sizes, publish, list | Only the *layout*, behind one table |
| Compat API: type names, paths, v2 listing, create-once config | Yes: restic's protocol, one module |
| Receive log, catalogue | No: type tag, id, size, time |
| "Snapshot publication is the commit", "keys and config are sealed after init" | A policy per type, in the same table |
| Maintenance, check, quarantine, retention | Yes, and only there |

A new format is then a new table and a new adapter.

**The rule is that no repository key ever reaches the server process.** Support it by
dependency: the server crate does not depend on `hodd-repo`. What it needs from there is small
and format-free (`durable.rs`, the strict listing in `layout.rs`) and belongs in a small storage
crate that offline maintenance uses too.

Keep content addressing in the next format. "The name is the hash of the stored bytes" is what
lets a keyless server verify uploads, make retries safe and guarantee no overwrites.

## 9. Take, change, drop

Agreed with the partner.

**Take**: restic's object names, paths and v2 listing; hash check on upload; temporary, sync,
rename, sync directory; 507; the example unit; `/healthz` without auth; `TestAbortedRequest`,
`TestListWithUnexpectedFiles` and `TestSplitURLPath` as test ideas.

**Change**: append-only from a flag to structure; publication into a recoverable commit;
initialization into a session; maintenance into a recoverable state machine; quota per
repository with reservation; repeated uploads succeed; repositories declared, not created by
URL; random tokens; deadlines everywhere; bounded shutdown; certificate reload; strict streamed
listings; storage probe that refuses.

**Drop**: writes by stock restic, lock files, every `DELETE` on the network, repository creation
over REST, listing v1, htpasswd, bcrypt, `--no-auth` on a network address,
`--no-verify-upload`, nested repositories, proxy auth, HTTP/2, Windows support.

## 10. Settle first, then build in parallel

### 10.1 Shared pieces, in this order

0. **The commit and recovery contract of 6.4**, written down with its state tables, together
   with the prune owner. First version: receipts, run records, epoch and generation, phases with
   the decision to apply, retention clock, pins, import, init states, enforced quotas and a
   maintenance reserve. Trash is not needed for the five invariants, but protects against a
   wrong maintenance decision, so keep it. Later: quota forecasts, as-of API, mTLS.
1. **Where the shared code lives.** `durable.rs` is public but its no-replace publish
   (`TempFile::commit`) is `pub(crate)`. Move it into a small crate used by `hodd-repo`, `hodd`
   and the server.
2. **Wire crate**: session messages, reasons, versions, header names, object type names.
3. **Object type table** and `ObjectId` (64 lowercase hex digits).
4. **The store interface**: begin upload, write, publish, open, list as of, delete batch,
   usage. One error enum, mapped to HTTP status in one place.
5. **The gate**: `admit(session, operation) -> Permit`. A publish holds its permit across the
   rename. Agree on it with the prune researcher.
6. **Request and response types** between the HTTP loop and the handlers.
7. **Server config schema**: listen, storage, TLS, limits, repositories, principals.

### 10.2 Parallel work by file ownership

Suggested crate `crates/hodd-serve`. No two rows share a file.

| Owner | Files | Depends on |
|---|---|---|
| A. HTTP | `http/{conn,head,body,response}.rs` | 6 |
| B. Transport | `tls.rs`, `listen.rs`, `systemd.rs`, `deadline.rs` | nothing |
| C. Config and auth | `config.rs`, `auth.rs`, token command | 7 |
| D. Store | `store/{upload,read,list,catalogue,quota,probe,trash}.rs` | 0, 1, 3, 4, 5 |
| D2. Records and recovery | `journal/{receipts,runs,clock,recover,import}.rs` | 0, 3 |
| E. Object API | `rest.rs`, `route.rs` | 3, 4, 6 |
| F. Coordination | `session.rs`, `phase.rs`, `admin.rs` | 0, 2, 5 |
| G. Metrics and health | `metrics.rs`, `health.rs`, `access_log.rs` | names only |
| H. Client side | new `crates/hodd/src/session.rs`, changes in the supervisor, worker and `rest.rs` | 2 |
| I. Conformance tests | `crates/hodd/tests/serve_conformance.rs` | the table in 7.1 |

B and I can start at once. `main.rs`, `cli.rs`, manifests, docs and units stay with the
integrator. First milestone: B with a fixed response, proving that pinned restic completes a
handshake.

### 10.3 Tests worth having

- **Conformance**: one request script against the pinned rest-server and `hodd serve`, with
  the intended differences written out as expectations.
- Crash at every state of 6.4's recovery table, and a full import after a real stock prune.
- The `rest_server.rs` scenarios against `hodd serve`, including TLS, changed so that stock
  restic seeds a local directory and reads through the server with `--no-lock`, then
  `check --read-data` and `restore` by stock restic.
- **Every handler against every role**, generated from the route table.
- Kill the process at each step of the upload path, restart, and check that acknowledged
  objects verify.
- Fault injection for `ENOSPC`, `EDQUOT`, `EIO`, and failing file and directory sync.
- Slow head, slow body, slow reader, idle connections at the caps, a stalled handshake.
- Session state machine as a plain function with an injected clock.
- Fuzz the route parser, range parser and session messages.

## 11. Open risks

1. Go against a straumr-tls server is untested. Prove it first. The partner found the expected
   hybrid group and EMS behaviour in the Go source installed here, but that is 1.25.5, while
   restic requires 1.26.
2. The server's records are a second copy of the truth. The start-up check and the rescan are
   not optional.
3. The server becomes a dependency of maintenance. Keep an offline mode: server stopped,
   exclusive `flock`, the same store code in process.
4. A compromised NAS defeats all of this. Only a second copy or filesystem snapshots help.

## Lateral findings

**L1. Stock prune can destroy old data after a client compromise.** See 5.2. It affects
`hodd maintenance --apply` as it is today. `--keep-within` does not cover it. Until hodd prunes
itself, `--read-data` is the safer choice on an append-only server. Its first check runs before
retention and prune, and `checkPackInner` verifies every blob an index claims for a pack, so it
should report a forged one. It reads only packs named in an index, not every file in `data/`;
that covers this case, since a forged pack must be indexed to matter, but it is no proof that
the following prune is safe. Derived from restic's code, not reproduced. The partner confirmed
the order of the steps and the limit to indexed packs, and did not review the attack.

**L2. The key search can be blocked by an append-only client.** See 5.4. It exists today with
rest-server. restic can still open the repository with a key hint. The partner confirmed the two
limits, not the attack. `docs/maintenance.md` could say how to recognise and clear it.

**L3. Upstream's socket unit would break the maintenance unit.**
`systemd/hodd-maintenance.service` conflicts only with `rest-server.service`. With upstream's
example `rest-server.socket` in use, the next client connection would start the service, and the
conflict would stop maintenance in the middle of a prune **[I, systemd semantics]**. Upstream's
service has `Requires=rest-server.socket`; the partner agrees on the units and also regards the
outcome as inferred.

**L4. Per-client isolation is not in the setup docs.** README and `docs/` never mention
`--private-repos`. Without it, every client may read and append to every repository.

**L5. One lost reply on a pack upload fails the whole backup.** `write_bytes` gets 403 on the
retry and has no read-back, unlike `write_new`. The server change in 7.1 fixes it.

**L6. A corrupted upload is not retried.** rest-server answers a hash mismatch with 400, and
hodd treats 400 as permanent. A plain 400 cannot say whether a retry helps, so give hodd's own
protocol a typed integrity error instead of retrying every 400.

**L7. A full rest-server quota can look transient**, because of the 500 described in 3.1.

**L8. A missing type directory fails a hodd listing.** hodd treats 404 on a listing as an
error; restic treats it as empty.

**L9. `Retry-After` is never read.** Honouring it, bounded by the budget, would make 429 and
503 useful.

**L10. `ensure_shard_dir` lists `data/` on every pack write**, and `write_file` then syncs up to
four times. Avoidable by remembering checked shards.

**L11. `interop-bin/` is absent in this tree**, so the interop tests cannot run here until
`scripts/fetch-interop-bins.sh` is run.

**L12. HTTP credentials live in the repository URL**, so they sit in `hodd.toml`, whereas the
repository password has its own DPAPI file. Per-client tokens deserve the same treatment.
