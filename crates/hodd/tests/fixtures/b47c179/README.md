# State written by hodd at b47c179

What a server that ran a build of commit b47c179 has on disk, for `tests/upgrade.rs`.
Never regenerate it with a newer hodd. It stands for servers that still have to be upgraded.

`scripts/make-upgrade-fixture.sh` made it with a `hodd` built from a clone checked out at that
commit. Another run gives other ids, so the constants in the test go with these files.

| File | Content |
| --- | --- |
| `repo/` | The repository. Its password is `secret` |
| `runs.jsonl` | The journal: two complete runs, one partial, one complete with the current config, one killed before the worker, one killed after its snapshot was saved |
| `status.json` | The status of the last run that wrote one |
| `snapshots.json` | What `hodd snapshots --json` printed at the end |
| `hodd.toml` | The current config. Its root is `/etc`, which was empty there |
