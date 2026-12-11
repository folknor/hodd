#!/bin/sh
# Archiver stub for the windows-msvc lint sweep (brokkr.toml). The sweep never links, so C
# objects for the target are not needed; cc-rs only insists that the archive file exists.
# Creates the output archive (`-out:X` in lib.exe style, or a bare *.a / *.lib argument in
# ar style) as an empty file and succeeds.
for arg in "$@"; do
    case "$arg" in
        -out:* | /out:*) : >"${arg#*:}" ;;
        *.a | *.lib) : >"$arg" ;;
    esac
done
exit 0
