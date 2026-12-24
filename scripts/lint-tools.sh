# Sourced by fetch-lint-tools.sh and lint.sh, with $root set to the checkout: where each pinned
# lint tool is installed. The digest is in the name, so a changed pin never finds an old copy.
. "$root/scripts/lint-versions.env"

lint_bin=$root/lint-bin
pwsh_dir=$lint_bin/powershell-$POWERSHELL_VERSION-$(printf '%.12s' "$POWERSHELL_LINUX_X64_SHA256")
analyzer_dir=$lint_bin/psscriptanalyzer-$PSSCRIPTANALYZER_VERSION-$(printf '%.12s' "$PSSCRIPTANALYZER_SHA256")
actionlint_dir=$lint_bin/actionlint-$ACTIONLINT_VERSION-$(printf '%.12s' "$ACTIONLINT_LINUX_AMD64_SHA256")
