#!/usr/bin/env python3
"""Frozen backup fixture generator v1. All integer domain fields are little endian."""
import base64
import hashlib
import json
import os
from pathlib import Path
import sys

BLOCK = 65536
MTIME = 1_700_000_000
EDIT_MTIME = 1_700_086_400
TEXT = b"2023-11-14 INFO backup fixture: completed synthetic record\n"


def require(condition, reason):
    if not condition:
        raise SystemExit(reason)


def load(path):
    return json.loads(path.read_text(encoding="utf-8"))


def save(path, value):
    path.write_text(json.dumps(value, sort_keys=True) + "\n", encoding="utf-8")


def stream(domain, file, block, size):
    seed = domain + file.to_bytes(8, "little") + block.to_bytes(8, "little")
    return hashlib.shake_256(seed).digest(size)


def source_path(work, number, recipe):
    root = work / "source"
    if recipe == "small-v1":
        root = root / f"d{number // 2048:02d}" / f"d{number // 64 % 32:02d}"
    return root / f"f{number:05d}"


def clone_repository(fixture_path, repo):
    """Write the empty repository of the fixture, in restic's directory layout. Returns its password."""
    fixture = load(fixture_path)
    for directory in ("data", "index", "keys", "snapshots"):
        (repo / directory).mkdir(parents=True)
    for prefix in range(256):
        (repo / "data" / f"{prefix:02x}").mkdir()
    (repo / "config").write_bytes(base64.b64decode(fixture["config"], validate=True))
    key_id = bytes.fromhex(fixture["key_id"]).hex()
    (repo / "keys" / key_id).write_bytes(base64.b64decode(fixture["key"], validate=True))
    return fixture["password"]


def prepare(recipe_path, work, config, files, mib, repository_path, max_runtime_seconds):
    recipe = load(recipe_path)
    name = recipe["recipe"]
    require(name in ("small-v1", "large-mixed-v1"), "unknown fixture recipe")
    require(max_runtime_seconds > 0, "max-runtime must be positive")
    require(files <= recipe["files"], "file limit exceeds recipe")
    require(not mib or name == "large-mixed-v1", "MiB limit requires large-mixed-v1")
    count = files or recipe["files"]
    length = mib * 1048576 or recipe["file_bytes"]
    require(length <= recipe["file_bytes"], "file length exceeds recipe")
    hashes = []
    for i in range(count):
        path = source_path(work, i, name)
        path.parent.mkdir(parents=True, exist_ok=True)
        seed_file = i - 1 if name == "small-v1" and i % 8 == 7 else i
        digest = hashlib.sha256()
        with path.open("xb") as f:
            for block, offset in enumerate(range(0, length, BLOCK)):
                size = min(BLOCK, length - offset)
                random_size = size // (4 if name == "small-v1" else 2)
                text_size = size - random_size
                content = (TEXT * ((text_size + len(TEXT) - 1) // len(TEXT)))[:text_size]
                content += stream(name.encode("ascii"), seed_file, block, random_size)
                f.write(content)
                digest.update(content)
        os.chmod(path, 0o644)
        os.utime(path, (MTIME, MTIME))
        hashes.append(digest.hexdigest())
    for path in sorted((work / "source").rglob("*"), reverse=True):
        if path.is_dir():
            os.chmod(path, 0o755)
            os.utime(path, (MTIME, MTIME))
    os.chmod(work / "source", 0o755)
    os.utime(work / "source", (MTIME, MTIME))
    save(work / "hashes.json", hashes)
    save(work / "fixture.json", {
        "recipe": name, "generator_sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
        "files": count, "file_bytes": length, "logical_bytes": count * length,
        "directories_in_source": 1 + sum(p.is_dir() for p in (work / "source").rglob("*")),
        "mtime_unix": MTIME, "file_mode": "0644", "directory_mode": "0755",
        "edit_bytes_per_file": recipe["edit_bytes"],
        "planned_edit_files": (max(1, count * recipe["edit_files"] // recipe["files"])
                               if recipe["edit_files"] else 0),
    })
    if repository_path is None:
        return
    password = clone_repository(repository_path, work / "repo")
    (work / "password").write_text(password + "\n", encoding="utf-8")
    # JSON's basic quoted strings are also TOML basic strings for these paths.
    def quote(path):
        return json.dumps(str(path), ensure_ascii=False).replace("\x7f", r"\u007f")
    config.write_text(
        "version = 1\n\n[repository]\n"
        f"url = {quote('local:' + str(work / 'repo'))}\n"
        f"password-file = {quote(work / 'password')}\n"
        'password-format = "plain"\nhost = "fixture"\n'
        "[backup]\n"
        f"paths = [{quote(work / 'source')}]\n"
        f"state-dir = {quote(work / 'state')}\n"
        f'vss = "off"\nmax-runtime = "{max_runtime_seconds}s"\ncleanup-budget = "1m"\n',
        encoding="utf-8",
    )


def exclude_heavy(work, config):
    # Exercise misses, basename matches, and directory matches. Prune d31 and
    # keep files whose names end in 00 in the remaining directories.
    rules = [f"**/d{i:02d}/f[0-9]*.missing" for i in range(32)]
    rules += [f"f*{i}" for i in range(1, 10)]
    rules += ["f*[1-9]0", "**/source/d[3]1"]
    with config.open("a", encoding="utf-8") as output:
        output.write("\n[exclude]\nglobs = " + json.dumps(rules) + "\n")
    fixture = load(work / "fixture.json")
    fixture["exclude_rules"] = rules
    fixture["included_files"] = (min(31 * 2048, fixture["files"]) + 99) // 100
    save(work / "fixture.json", fixture)


def repository_shape(work):
    shape = {}
    for name, directory in (("snapshots", "snapshots"), ("indexes", "index"), ("packs", "data")):
        sizes = [p.stat().st_size for p in (work / "repo" / directory).rglob("*") if p.is_file()]
        shape[name] = {"files": len(sizes), "bytes": sum(sizes)}
    return shape


def mutate(work):
    fixture = load(work / "fixture.json")
    status = load(work / "state/status.json")
    require(status["snapshot_id"], "seed backup did not publish a parent")
    count = fixture["planned_edit_files"]
    require(count > 0, "recipe has no few-edits mutation")
    hashes = load(work / "hashes.json")
    changes = []
    for edit in range(count):
        number = edit * fixture["files"] // count
        path = source_path(work, number, fixture["recipe"])
        size = fixture["edit_bytes_per_file"]
        offset = fixture["file_bytes"] // 2
        with path.open("r+b") as f:
            f.seek(offset)
            f.write(stream(b"small-v1-edit", number, 0, size))
        with path.open("rb") as f:
            hashes[number] = hashlib.file_digest(f, "sha256").hexdigest()
        os.utime(path, (EDIT_MTIME, EDIT_MTIME))
        changes.append([number, offset, size])
    fixture["mutation"] = {"regions": changes, "mtime_unix": EDIT_MTIME,
                           "changed_bytes": count * fixture["edit_bytes_per_file"]}
    fixture["seed"] = {"snapshot_id": status["snapshot_id"], **repository_shape(work)}
    save(work / "fixture.json", fixture)
    save(work / "hashes.json", hashes)


def summarize(work, report, mode):
    fixture = load(work / "fixture.json")
    status = load(work / "state/status.json")
    worker = load(report)
    seed = fixture.get("seed")
    included = fixture.get("included_files", fixture["files"])
    expected_opens = fixture["planned_edit_files"] if seed else included
    require(status["parent_id"] == (seed and seed["snapshot_id"]), "unexpected parent selection")
    require(worker["summary"]["total_files_processed"] == included
            and worker["source"]["file_opens"] == expected_opens
            and worker["source"]["chunk_bytes"] == expected_opens * fixture["file_bytes"],
            "backup did different source work than requested")
    fixture["content_sha256"] = hashlib.sha256(
        b"".join(bytes.fromhex(digest) for digest in load(work / "hashes.json"))
    ).hexdigest()
    print(json.dumps({
        "fixture": fixture, "mode": mode, "os_cache": "as-prepared",
        "client_cache_before": "seeded" if seed else "empty",
        "repository_before": seed or {
            kind: {"files": 0, "bytes": 0} for kind in ("snapshots", "indexes", "packs")
        },
        "repository_after": repository_shape(work),
        "snapshot_id": status["snapshot_id"], "parent_id": status["parent_id"],
        "warnings": status["warnings"], **worker,
    }, sort_keys=True))


if __name__ == "__main__":
    action, *args = sys.argv[1:]
    if action == "preflight":
        require(sys.version_info >= (3, 11), "backup benchmark needs Python 3.11 or later")
        require(sys.platform.startswith("linux") and Path("/proc/self/status").is_file(),
                "backup benchmark needs Linux procfs for worker VmHWM")
    elif action == "prepare":
        # The pipeline verifier takes only the source tree: it makes its own repository and
        # does not run the config.
        recipe, work, config, files, mib, *backup = args
        repository, max_runtime_seconds = backup or (None, 3600)
        prepare(Path(recipe).absolute(), Path(work).absolute(), Path(config).absolute(),
                int(files), int(mib), repository and Path(repository), int(max_runtime_seconds))
    elif action == "exclude-heavy":
        exclude_heavy(Path(args[0]), Path(args[1]))
    elif action == "mutate":
        mutate(Path(args[0]))
    elif action == "summarize":
        summarize(Path(args[0]), Path(args[1]), args[2])
    else:
        raise SystemExit("unknown fixture action")
