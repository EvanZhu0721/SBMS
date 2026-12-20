$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

Describe 'Windows PowerShell maintenance module resolution' {
    It 'uses inbox modules even when the parent exports incompatible modules first' {
        $path = Join-Path $PSScriptRoot '..\maintenance.ps1'
        $source = [IO.File]::ReadAllText($path, [Text.Encoding]::UTF8)
        # Run the real initialization, without dispatching any maintenance action.
        $probe = Join-Path $TestDrive 'module-probe.ps1'
        $source = $source.Substring(0, $source.LastIndexOf('switch ($Action) {')) + @'
Get-AuthenticodeSignature -LiteralPath "$PSHOME\powershell.exe" | Out-Null
Get-Command Get-ScheduledTask | Out-Null
'@
        [IO.File]::WriteAllText($probe, $source, [Text.Encoding]::UTF8)

        $module = Join-Path $TestDrive 'Microsoft.PowerShell.Security'
        New-Item -ItemType Directory -Path $module | Out-Null
        $stub = 'function Get-AuthenticodeSignature { throw "Loaded inherited module" }'
        [IO.File]::WriteAllText((Join-Path $module 'Microsoft.PowerShell.Security.psm1'), $stub)

        $start = New-Object Diagnostics.ProcessStartInfo
        $start.FileName = "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe"
        $start.Arguments = '-NoProfile -NonInteractive -File "' + $probe +
            '" -Action Install -InstallRoot "' + $TestDrive + '"'
        $start.UseShellExecute = $false
        $start.CreateNoWindow = $true
        $start.EnvironmentVariables['PSModulePath'] = "$TestDrive;$env:PSModulePath"
        $process = [Diagnostics.Process]::Start($start)
        try {
            $process.WaitForExit()
            $process.ExitCode | Should Be 0
        }
        finally {
            $process.Dispose()
        }
    }
}
