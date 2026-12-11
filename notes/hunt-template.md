hodd is a backup tool for Windows servers. It writes snapshots to a restic-format
repository, served by a rest-server on a NAS, and those repositories must stay restorable
by stock restic. It is a Rust workspace. `crates/hodd` is the binary: a CLI, a
supervisor/worker process split, config, logging, the Windows event log, a status
journal and pre/post hooks. `crates/hodd-repo` is our hard fork of rustic_core and no
longer tracks upstream. `crates/hodd-source` walks the filesystem. `crates/hodd-vss` is
our own Volume Shadow Copy requester. Code under `#[cfg(windows)]` is clippy-checked from
Linux and has not been run on Windows.

The reference documents are `docs/design.md` (the whole tool), `docs/design-vss.md`
(hodd-vss) and `crates/hodd-repo/README.md` (what the fork changed). They record how the
system is built today and why, so read them to understand the reasoning behind its
current shape. They describe what is, not what should be, and they are open to the same
challenge as the code.

Read every file in your scope in full, not excerpts. Your scope is where you start and
what you are answerable for. Following a question outside it is expected.

The question: **what in this scope has more than one owner, or rests on an assumption
about its host?**

Per scope:

1. **One value, one owner.** Values that are spelled at more than one site instead of
   being defined once and read: environment variables, tunable constants and thresholds,
   ports, endpoints and other addresses, filesystem paths and root directories, timeouts
   and limits, exit codes and status strings. For an environment variable, the copy that
   matters is the resolution rule - which name wins, what the fallback is, what an empty
   value means - because a second site restates that rule field by field and the two then
   disagree about the same process. For any of them, check whether the copies have
   already diverged; that turns the finding from a prediction into a fact.

2. **Values nobody can find, change, or trust.** The same subject as above from three
   other directions, and none of them is duplication. A knob defined exactly once, but
   wherever it was first needed rather than somewhere a person tuning this system would
   look - ask what the set of tunables for this scope even is, and whether anything
   answers that question. A value with no injection point, which forces every test that
   touches it to accept whatever it says and to wait out whatever it means. And
   configuration read at the moment of use rather than validated once at startup, which
   turns a typo into a failure hours in, on the path that happened to be exercised first,
   instead of a refusal at boot.

3. **One channel, one implementation.** Output and diagnostics written directly where the
   project has a channel for them - writes to standard output or standard error that
   should go through the logging or output path, and operator-facing text assembled ad
   hoc at the site instead of by the code that owns how this project talks to an
   operator. With it, the quality of what goes through the channel: levels used
   inconsistently for the same class of event, a line that omits the identifiers someone
   would need to act on it, a line so long nobody reads it, and the places where
   something significant happens and nothing is logged at all.

4. **Errors.** Failures swallowed where they should travel to a caller that can decide;
   failures that do travel but shed the context that made them actionable, so what
   reaches an operator names no subject; and the mirror of swallowing - code that aborts
   the process on input some caller or operator controls, where a refusal was owed
   instead.

5. **Policy invented per call site.** One rule implemented independently wherever it was
   needed: retry and backoff, timeout budgets, cleanup on the error path, how a value
   coming off the wire or out of storage is validated and what an unrecognised one does.

6. **Ambient dependencies production logic should have been handed.** The clock,
   randomness, identifier generation, the environment, the working directory, reached
   directly from production logic, since that is usually what makes tests need the
   environment in the first place.

7. **Shared state and locking whose safety is not structural.** Shared mutable state in
   production code whose safety rests on the order calls happen to be made in today
   rather than on anything structural, a lock held across a suspension or a blocking
   call, an invariant maintained by two writers who have never been introduced.

8. **Unbounded growth.** Resources that can grow without bound when something upstream
   misbehaves.

9. **Secrets or personal data in diagnostic output.** Secrets or personal data that reach
   logs or diagnostic output.

10. **Code that is no longer load-bearing.** Modules, functions, flags and configuration
    keys that nothing reads; a switch that has had one value since it was added; a script
    or tool superseded by what replaced it and still sitting beside it; a compatibility
    path for a version nobody runs. This is a hygiene question rather than a tidiness
    one, because dead code is read as live by everyone who comes after: it gets
    maintained, ported through refactors, cited as precedent, and counted as a site in
    every finding above. Say what tells you it is dead, since the cost of being wrong
    here is the one deletion nobody can undo by reading.

11. **Where production code assumes it runs, and what it assumes it may touch.**
    Production code, including code that tests share with it. Host configuration taken
    for granted rather than detected or handed in: core count and cache or NUMA topology,
    a home or install layout, absolute paths, a sibling checkout beside this one, the
    running user and its permissions, kernel features and versions, locale, timezone, and
    filesystem behaviour such as mtime resolution or case sensitivity. Say what happens on
    a host that differs - a refusal, a wrong answer, or a silent degradation nobody
    notices. And writes outside the locations it owns: files dropped into the build output
    directory, another tool's cache or state directory, or any other ignored folder
    because version control will not show them there. An ignored directory is not a
    scratch area. It belongs to whatever tool created it, and writes into it collide with
    that tool, survive its cleanup or are destroyed by it, and leave state no review ever
    sees. Name the location each write should use instead and who owns it.

How to read all of them:

- Smallness is not a filter. Many findings here are minor one at a time, and the
  aggregate is what costs. Do not drop one because it looks too small to write down, and
  do not rank them for us.
- Say whether the fixed version can be enforced, and by what. A one-off tidy-up of
  scattered values decays back to scattered; a rule that the build runs does not. For
  each finding, say whether the consolidated version could be held mechanically - by a
  lint or text rule, a structural or dependency rule, a check wired into the build, a type
  or signature that makes the bad spelling unrepresentable, or a test - and if it cannot
  be, say that too. Read the project's existing enforcement first (`brokkr.toml`, clippy
  configuration and lint attributes, `tools/lint-stub-ar.sh`): each rule there is a
  finding of this kind somebody already paid for, and they show what this build can
  enforce.
- A value that must be duplicated is a finding with an answer, not a non-finding. Where a
  cycle, a boundary or a deployment constraint forces a second copy, report it with that
  reason, and say what keeps the copies in step.

Posture:

- This is NOT primarily about preserving existing stage boundaries.
- This is NOT primarily about preserving existing internal APIs.
- Prefer structural and architectural opportunities over micro-optimizations.
- Assume pre-1.0: breaking internal API is acceptable.
- Do not assume public or internal API stability matters pre-1.0.
- Assume we are willing to rewrite internals aggressively if the payoff is real.
- We do care about correctness and maintainability, but not about preserving old
  abstractions just because they already exist.
- Do not preserve structure just because it exists today.
- Do not preserve abstractions just because they are shared.
- Do not optimize for minimal or least-invasive change by default.
- Do not default to conservative or minimal suggestions.
- If you think the right move is a big rewrite, say so directly.
- Do not assume engineering time or resource constraints. We have unlimited resources.

In this hunt, "prefer structural opportunities over micro-optimisations" means do not
spend the hunt making a loop faster. It does not mean passing over a small finding:
much of what is asked here is small on its own, the aggregate is the structural problem,
and filtering for significance one finding at a time returns an empty report from a scope
full of them.

If you notice anything else while doing this - a bug, an optimisation, a smell, anything
surprising - flag it, even outside these questions or outside your scope.

Do not edit any code. Your single permitted write is your report file.
