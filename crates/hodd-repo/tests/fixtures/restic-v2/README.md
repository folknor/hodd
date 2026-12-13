# Restic v2 read fixtures

The `.bin` files here are byte-for-byte copies from a throwaway repository made with
the stock binary `interop-bin/restic_0.20.0_linux_amd64` (restic 0.20.0,
go1.27.4, linux/amd64). The public fixture password is `hodd-restic-fixture`.
The key uses scrypt with N=8192, r=8 and p=1.

From the project root, the generation used a scratch directory under `target/`
and set `TMPDIR` to that directory. The following shows the init and backups.
For init only, a Python parent started the command via `subprocess.Popen` and
repeatedly let it run for 4 ms, sent SIGSTOP, waited 100 ms and sent SIGCONT
until it exited. This slows restic's wall-clock calibration so it chooses a low
KDF cost while leaving its key file intact. Check the resulting JSON's N, r and p
if regenerating, since calibration depends on timing.

```sh
scratch=$(mktemp -d "$PWD/target/restic-fixtures.XXXXXX")
export TMPDIR="$scratch" RESTIC_PASSWORD=hodd-restic-fixture
restic="$PWD/interop-bin/restic_0.20.0_linux_amd64"
repo="$scratch/low"

# Run this command with the stop/continue loop described above.
"$restic" --no-cache -r "$repo" init --repository-version 2

python3 -c 'import sys; sys.stdout.buffer.write(b"restic fixture payload\n" * 1000)' |
    "$restic" --no-cache -r "$repo" backup --compression auto --host fixture \
        --stdin --stdin-filename payload.txt --time '2026-01-01 00:00:00'
printf 'raw restic fixture\n' |
    "$restic" --no-cache -r "$repo" backup --compression off --host fixture \
        --stdin --stdin-filename raw.txt --time '2026-01-01 00:00:00'
```

Copy `config` to `config.bin` and the sole file in `keys/` to `key.bin`.
Use `restic cat index <id>` to identify each index and its data pack, then
copy the encrypted index from `index/` and the full data pack from
`data/<first two hex digits>/<pack id>`. The compressed data blob has an
uncompressed length of 23000 bytes. The raw data blob has no such field.
Both indexes are compressed metadata.

| Fixture | Repository object ID |
| --- | --- |
| `key.bin` | `607731e667bf8f5075ea59e0091785fd4db25bc70d4eaf2e42fbe52d0e5e7b71` |
| `compressed-index.bin` | `6be4c9414b77f42cfcd013c1c36ce2157ccd0bb80704b7d95a63db30c6ab7f42` |
| `compressed-pack.bin` | `d73737d692533216ef24133bbac7d5f367d575fb90baaf55d279ad5ddc265477` |
| `raw-index.bin` | `b12077b51c7591b4a024062141834a54397b376b4f5e448de0208ebe095f207a` |
| `raw-pack.bin` | `5c5660d0b10687db303e9e0b7e66bc3be20a7d29aa69cbaa700daffc1ca52d42` |

Remove the scratch directory after copying. Regenerating creates new IDs and
ciphertexts because init and encryption use randomness. Update the tests'
expected repository ID and chunker polynomial from `restic cat config`.
