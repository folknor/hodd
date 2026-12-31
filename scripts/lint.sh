#!/bin/sh
# The script gates of `brokkr check`: lint.sh powershell | powershell-tests | workflows
# Everything a tool prints goes to stderr. Stdout gets one line, and only when all passed:
# brokkr judges that line and accepts any exit status. A missing tool fails, it never skips.
set -eu

root=$(CDPATH='' cd "$(dirname "$0")/.." && pwd)
. "$root/scripts/lint-tools.sh"
cd "$root"

require_tool() {
    if [ ! -f "$1" ]; then
        printf '%s missing: run scripts/fetch-lint-tools.sh\n' "$1" >&2
        exit 1
    fi
}

# without_host_mounts COMMAND [ARGUMENT...]: run with only the system directories and the
# checkout mounted. PowerShell queries every mounted filesystem at startup and has no switch
# for it, so one network mount whose server is down stalls each start until it times out.
without_host_mounts() {
    bwrap --die-with-parent \
        --ro-bind /usr /usr --ro-bind /etc /etc \
        --symlink usr/bin /bin --symlink usr/lib /lib --symlink usr/lib64 /lib64 \
        --proc /proc --dev /dev --tmpfs /tmp --setenv TMPDIR /tmp \
        --bind "$root" "$root" --chdir "$root" \
        "$@"
}

run_pwsh() {
    # A host without bwrap, or one that refuses it, runs PowerShell directly.
    if without_host_mounts "$pwsh_dir/pwsh" -Version >/dev/null 2>&1; then
        set -- without_host_mounts "$pwsh_dir/pwsh" -NoProfile -NonInteractive -File "$@"
    else
        set -- "$pwsh_dir/pwsh" -NoProfile -NonInteractive -File "$@"
    fi
    POWERSHELL_TELEMETRY_OPTOUT=1 POWERSHELL_UPDATECHECK=Off NO_COLOR=1 "$@"
}

# run_script SCRIPT LAST_LINE [ARGUMENT...]: a fresh process each, since the tests replace
# commands. Both the exit status and the script's own last line have to say it passed.
run_script() {
    script=$1
    script_expected=$2
    shift 2
    if script_output=$(run_pwsh "$script" "$@" 2>&1); then
        script_last=$(printf '%s\n' "$script_output" | tail -n 1)
        if [ "$script_last" = "$script_expected" ]; then
            return 0
        fi
    fi
    printf '%s\nFAIL %s\n' "$script_output" "$script" >&2
    return 1
}

case "${1-}" in
    powershell)
        require_tool "$pwsh_dir/pwsh"
        require_tool "$analyzer_dir/PSScriptAnalyzer.psd1"
        run_script scripts/lint-powershell.ps1 'PASS every PowerShell file' -AnalyzerDirectory "$analyzer_dir"
        printf 'powershell lint ok\n'
        ;;
    powershell-tests)
        require_tool "$pwsh_dir/pwsh"
        require_tool "$analyzer_dir/PSScriptAnalyzer.psd1"
        run_script scripts/test-lint-powershell.ps1 'PASS PowerShell lint' -AnalyzerDirectory "$analyzer_dir"
        run_script scripts/test-windows-scripts.ps1 'PASS shared code of the Windows scripts'
        run_script scripts/test-image.ps1 'Image backend tests passed'
        run_script scripts/test-scheduled-completion.ps1 \
            'PASS scheduled task completion with unchanged LastRunTime'
        run_script scripts/test-smoke-password.ps1 'PASS smoke password placement'
        printf 'powershell tests ok\n'
        ;;
    workflows)
        require_tool "$actionlint_dir/actionlint"
        # Without these flags the result depends on which shellcheck and pyflakes the host has.
        "$actionlint_dir/actionlint" -no-color -shellcheck= -pyflakes= >&2
        printf 'workflow lint ok\n'
        ;;
    *)
        printf 'usage: lint.sh powershell | powershell-tests | workflows\n' >&2
        exit 2
        ;;
esac
