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

# without_statfs SECONDS COMMAND [ARGUMENT...]: for a host without bwrap, or a sandbox that
# refuses it, as codex's does. The host's mounts stay visible, and only the call that waits on
# a dead one is refused. Another PowerShell release may wait in another call, so the time is
# limited too, well below that of brokkr's check.
without_statfs() {
    limit=$1
    shift
    timeout -k 5 "$limit" python3 "$root/scripts/refuse-statfs.py" "$@"
}

# timed_out STATUS: whether `timeout` ended the command, by TERM or by KILL.
timed_out() {
    [ "$1" -eq 124 ] || [ "$1" -eq 137 ]
}

# Chooses how run_pwsh keeps PowerShell off the host's mounts, and proves that it starts.
# brokkr shows the `note:` line of a check that passed.
prepare_pwsh() {
    export POWERSHELL_TELEMETRY_OPTOUT=1 POWERSHELL_UPDATECHECK=Off NO_COLOR=1
    if bwrap_error=$(without_host_mounts "$pwsh_dir/pwsh" -Version 2>&1); then
        pwsh_wrapper=without_host_mounts
        return 0
    fi
    pwsh_wrapper='without_statfs 100'
    printf 'note: PowerShell runs without bwrap, with statfs refused: %s\n' "$bwrap_error" >&2
    start_status=0
    start_output=$(without_statfs 20 "$pwsh_dir/pwsh" -NoProfile -NonInteractive -Command 'exit 0' \
        2>&1 </dev/null) || start_status=$?
    if timed_out "$start_status"; then
        printf 'PowerShell did not start in 20 seconds. Without bwrap it sees the mounts of the host,\n' >&2
        printf 'and it probably waits for one whose server is down, in a call refuse-statfs.py allows.\n' >&2
        exit 1
    elif [ "$start_status" -ne 0 ]; then
        printf '%s\nPowerShell does not start: exit %s\n' "$start_output" "$start_status" >&2
        exit 1
    fi
}

run_pwsh() {
    # Unquoted: the wrapper of a refused bwrap has an argument.
    $pwsh_wrapper "$pwsh_dir/pwsh" -NoProfile -NonInteractive -File "$@"
}

# run_script SCRIPT LAST_LINE [ARGUMENT...]: a fresh process each, since the tests replace
# commands. Both the exit status and the script's own last line have to say it passed.
run_script() {
    script=$1
    script_expected=$2
    shift 2
    script_status=0
    script_output=$(run_pwsh "$script" "$@" 2>&1) || script_status=$?
    if [ "$script_status" -eq 0 ]; then
        script_last=$(printf '%s\n' "$script_output" | tail -n 1)
        if [ "$script_last" = "$script_expected" ]; then
            return 0
        fi
    fi
    printf '%s\nFAIL %s: exit %s\n' "$script_output" "$script" "$script_status" >&2
    if [ "$pwsh_wrapper" != without_host_mounts ] && timed_out "$script_status"; then
        printf 'It ran out of time without bwrap: perhaps it waits for a mount whose server is down.\n' >&2
    fi
    return 1
}

case "${1-}" in
    powershell)
        require_tool "$pwsh_dir/pwsh"
        require_tool "$analyzer_dir/PSScriptAnalyzer.psd1"
        prepare_pwsh
        run_script scripts/lint-powershell.ps1 'PASS every PowerShell file' -AnalyzerDirectory "$analyzer_dir"
        printf 'powershell lint ok\n'
        ;;
    powershell-tests)
        require_tool "$pwsh_dir/pwsh"
        require_tool "$analyzer_dir/PSScriptAnalyzer.psd1"
        prepare_pwsh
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
