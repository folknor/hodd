# Rules for scripts/lint-powershell.ps1: the analyzer's defaults without the ones below.
@{
    Severity = @('Error', 'Warning', 'Information')
    IncludeDefaultRules = $true
    ExcludeRules = @(
        # The scripts are run by hand or by CI, and their console output is their report.
        'PSAvoidUsingWriteHost'
        # Join-Path and New-Item with a leading path read better without the name.
        'PSAvoidUsingPositionalParameters'
        # Private functions of a script, never exported as cmdlets.
        'PSUseShouldProcessForStateChangingFunctions'
        'PSUseSingularNouns'
        # The modules are only for the scripts of this repository. Comments document them.
        'PSProvideCommentHelp'
        # Both judge one scope at a time. The scripts read parameters inside functions and script
        # blocks, so every report was false.
        'PSReviewUnusedParameter'
        'PSUseDeclaredVarsMoreThanAssignments'
    )
    Rules = @{
        # Checks the parameters of Windows-only cmdlets from Linux. The profile is the closest one
        # shipped with the analyzer: Windows Server 2019 with PowerShell 7.0.
        PSUseCompatibleCommands = @{
            Enable = $true
            TargetProfiles = @('win-8_x64_10.0.17763.0_7.0.0_x64_3.1.2_core')
        }
    }
}
