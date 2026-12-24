#!/bin/sh
# Fetch the lint tools pinned in lint-versions.env into lint-bin/ (gitignored) for scripts/lint.sh.
# Linux x86_64 only. A tool is unpacked in a staging directory and renamed into place, so a tool
# directory that exists is complete. Old versions are left alone: a check may be running from
# one. Delete them by hand.
set -eu

root=$(CDPATH='' cd "$(dirname "$0")/.." && pwd)
. "$root/scripts/release-assets.sh"
. "$root/scripts/lint-tools.sh"

mkdir -p "$lint_bin"
scratch=$(mktemp -d "$lint_bin/.fetch.XXXXXX")
trap 'rm -rf "$scratch"' 0

# install_tool REPO TAG ASSET SHA256 DESTINATION MAIN_FILE
install_tool() {
    install_dir=$5
    # MAIN_FILE is what lint.sh looks for. A directory without it was damaged later.
    if [ -f "$install_dir/$6" ]; then
        return 0
    fi
    rm -rf "$install_dir"
    install_archive=$scratch/$3
    install_unpacked=$scratch/unpacked
    mkdir "$scratch/download" "$install_unpacked"
    fetch_asset "$1" "$2" "$3" "$4" "$install_archive" "$scratch/download"
    case "$3" in
        *.tar.gz) tar -xzf "$install_archive" -C "$install_unpacked" ;;
        # A nupkg is a zip file.
        *.nupkg) python3 -I -m zipfile -e "$install_archive" "$install_unpacked" ;;
    esac
    # The PowerShell archive does not mark its executable as one.
    if [ -f "$install_unpacked/pwsh" ]; then
        chmod +x "$install_unpacked/pwsh"
    fi
    mv -T "$install_unpacked" "$install_dir"
    rmdir "$scratch/download"
    rm "$install_archive"
}

install_tool PowerShell/PowerShell "v$POWERSHELL_VERSION" \
    "powershell-$POWERSHELL_VERSION-linux-x64.tar.gz" "$POWERSHELL_LINUX_X64_SHA256" "$pwsh_dir" pwsh
install_tool PowerShell/PSScriptAnalyzer "$PSSCRIPTANALYZER_VERSION" \
    "PSScriptAnalyzer.$PSSCRIPTANALYZER_VERSION.nupkg" "$PSSCRIPTANALYZER_SHA256" "$analyzer_dir" \
    PSScriptAnalyzer.psd1
install_tool rhysd/actionlint "v$ACTIONLINT_VERSION" \
    "actionlint_${ACTIONLINT_VERSION}_linux_amd64.tar.gz" "$ACTIONLINT_LINUX_AMD64_SHA256" \
    "$actionlint_dir" actionlint
