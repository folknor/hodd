# Hunt: binary-reporting

Scope: crates/hodd/src status.rs, journal.rs, eventlog.rs, logging.rs, commands/report.rs,
rest.rs, repo.rs, units.rs, plus the callers they feed (supervisor::publish_status,
commands::status, cli).

## Findings

### 1. A status write whose directory sync fails leaves status.json saying the opposite of the process exit

`status::write` returns `Err` on `ReplaceError::NotDurable`, i.e. after the new
status.json is already in place. `supervisor::publish_status` treats every `Err` as "not
written": it flips `Exit::Ok` to `Exit::Fatal`, pushes "writing status: ..." into
`st.errors`, and sends that amended status to the event log. The file on disk still holds
the pre-amendment status: `exit_code: 0`, no error.

Claim broken: status.json is the record of the run (`status` "Show the last run's status";
README "Details of each run are in status.json and the Application event log"). After this
path, status.json says exit 0, the process exited 1 and the event says 1002 with an error
that status.json does not contain. The two documents of record disagree, and the visible
one is the stale one.

Fix direction: distinguish "published but not durable" from "not published" in the
return type. The published-not-durable case should either keep the exit as written (the
file is visible and correct) and warn, or rewrite status.json with the amended exit before
reporting. Today the one outcome the function can actually observe precisely is collapsed
into the generic failure.

### 2. Event log truncation drops the most important error lines first

`eventlog::message` trims oversized status by popping from the *end* of `warnings`, then of
`errors` ("Preserve the earliest diagnostics"). But the supervisor appends its summary and
fatal lines last:

- `Diagnostics::write_status` appends "`N` more file errors not shown" and "`N` more warnings
  not shown" as the final entries.
- `publish_status` appends "run ...: writing status: ..." as the final error when the status
  write failed, which is exactly the case in which the event is the only surviving record.

So the first entries removed are the omission counts and the status-write failure. The
trimmed event carries no marker that anything was removed, and no count.

Claims broken: status.rs module doc ("the Application log receives the same report subject
to its message size limit"; truncation bounds size) and the "give errors priority" comment
in `message`, since it silently loses the very errors that explain the exit code. The
fallback notice string ("see status.json") is also wrong in the status-write-failed case,
since status.json is what failed.

Fix direction: trim from the middle (keep first k and last entry) or always append an
explicit `"... K errors trimmed for the event log"` entry; never drop the supervisor's own
trailing lines.

### 3. README documents a `check-config` form that the CLI rejects

README "Set up": `& $h check-config --config $c 'C:\some\path'   # is this path excluded?`.
`cli.rs` declares the test paths as `#[arg(long = "test-path")]`, an option, not a
positional. The README command fails with a clap usage error. The README is the wrong side:
either the README should say `--test-path 'C:\some\path'`, or the arg should become
positional if that was the intent.

### 4. `--max-age` boundary contradicts its help text

`cli.rs`: "Exit 1 unless the last complete backup is younger than this". README: "fails
unless a complete backup is under 24h old". `commands::status` returns `Exit::Ok` for
`age <= max`, so a backup exactly `max` old passes. Trivial, but it is a stated contract.
Either use `<` or reword to "at most".

### 5. Contradictory statements about what the reqwest timeout covers (rest.rs)

`bounded` says the per-request timeout "in reqwest also covers reading the body".
`read_body` says the reverse: "The client's timeout applies to each read of a blocking
body, not to the whole of it as with `Response::bytes`". The blocking client applies the
timeout per read of the body, so `read_body`'s description is right and `bounded`'s doc is
wrong. The code itself relies on the correct reading (the `BoundedBody` deadline), so this
is a doc defect, but it is the kind that leads someone to delete the body deadline as
redundant.

A related consequence that the docs do state but the `Budget` contract arguably does not:
`BoundedBody::start` is set when the body read begins, after headers arrived, so one
request can consume up to its clamped timeout for headers and again for the body. The
supervisor's `Budget` ("give up at `deadline`") can therefore be overrun by roughly one
extra clamped timeout per request. The clamp is recomputed in `RestBackend::timeout()` at
body time, which narrows this, but the body window starts fresh rather than at request
send.

### 6. `read_partial` treats a short clean body as permanent, unlike every other read

`read_partial`'s doc: "Transport and body errors are retried; a complete reply that breaks
these rules is not." `read_body` turns a body that ends (n == 0) short of `length` into
`Attempt::Refused`, which `retry` never retries. `read_file_body` and `ListingBody` treat
the same condition (body ended short of the declared length) as `Attempt::Body`, retried.
A short body is not "a complete reply"; it is a broken-off one. Inconsistent with the doc
and with the sibling readers. Low impact (hyper usually reports a premature close on
Content-Length or chunked framing as an error), but where it does surface it fails the
read on the first attempt.

## Lateral observations (not clearly defects, flagged for judgement)

- `status --max-age` reports green on a repository nobody is backing up to. If the config is
  pointed at a different repository, every run is refused at the binding check, and each
  refused run's status.json still carries `last_success` from the old journal binding (the
  entries are attributable: one binding). `--max-age` stays green until the old success ages
  out. `repository_id` is in status.json but `status` never compares it with anything. The
  doc on `repository_id` hints at this ("reports this binding unverified"), so it may be
  intended; the README's "fails unless a complete backup is under 24h old" reads stronger.
- `last_success` can name a snapshot that has been pruned by stock restic: compaction with a
  complete listing deliberately keeps the newest good run even when it is not in the
  listing. `--max-age` then counts a backup that no longer exists as fresh. Nothing claims
  otherwise explicitly, but `LastSuccess`'s "Discovery of an old snapshot must not make it
  look fresh" is in the same spirit.
- `status` without `--max-age` exits 0 whatever the last run's `exit_code` was. Documented
  in `commands::status`, but README's `status --config $c  # last run` next to the
  `--max-age` line invites using it as a check.
- `Journal::latest` picks the "newest" good run by first-appearance order, and
  `publish_status` uses the same order for `last_success`. A run whose `started` line is
  older but whose commit was reconciled later sorts by its start; correct for lineage, but
  `last_success.time` then may not be the maximum time among good entries. Harmless as long
  as runs are serialised by the run lock.
- `publish`: when the final journal append fails, `last_success` in status.json is computed
  from in-memory entries including this run, so status.json claims a success the journal
  does not hold. The next run reconciles it from the `started` line and the run tag, so it
  self-heals, but in between the two records disagree.
- `local_path` rejects a drive-relative Windows path such as `C:repo` as "unsupported
  repository scheme \"C\"". Not promised either way; the error text is misleading.
- `eventlog::message` measures the pretty JSON first and then the compact JSON; the pretty
  form always loses, so the first check only saves a parse for small statuses. Fine, just
  noting the trimming arithmetic is done on the compact form, which is what is sent.
