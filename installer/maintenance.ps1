[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [ValidateSet('Install', 'PrepareUpgrade', 'Stop', 'PreflightUninstall', 'Uninstall')]
    [string]$Action,

    [Parameter(Mandatory)]
    [string]$InstallRoot,

    [switch]$TrustCertificate,

    [string]$DiagnosticLogPath
)

# Setup starts Windows PowerShell 5.1, but its parent may export PowerShell 7
# modules. Resolve inbox commands before any cmdlet can autoload the wrong one.
if ($PSVersionTable.PSEdition -eq 'Desktop' -and $MyInvocation.InvocationName -ne '.') {
    $env:PSModulePath = "$PSHOME\Modules"
}

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$taskPath = '\SBMS\'
$taskName = 'Tray-7EB4D7A8-16A9-4B6F-82E3-31A77BC81B6A'
$legacyTaskPath = '\'
$legacyTaskName = 'SBMS Tray'
$tray = Join-Path $InstallRoot 'sbms-tray.exe'
$cli = Join-Path $InstallRoot 'sbms.exe'
$driverInf = Join-Path $InstallRoot 'driver\SBMSIndirectDisplay.inf'
$deviceInstance = 'SWD\SBMS\VirtualDisplay-01'
$configRoot = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'SBMS'
$backupRetention = 5
$backupOwnershipMarker = '.sbms-upgrade-snapshot-v1'
$backupOwnershipContent = 'SBMS upgrade snapshot v1'
$script:restartRequired = $false
$script:maintenanceStage = 'Initialize'
$script:reportedException = $null

function Write-MaintenanceDiagnostic {
    param([string]$Message)

    $line = '{0:O} [{1}] {2}' -f [DateTimeOffset]::Now, $script:maintenanceStage, $Message
    # Diagnostics cannot change the maintenance result or interrupt rollback.
    try { [Console]::Out.WriteLine($line) } catch { }
    try {
        if ($DiagnosticLogPath) {
            [IO.File]::AppendAllText($DiagnosticLogPath, $line + [Environment]::NewLine,
                [Text.UTF8Encoding]::new($false))
        }
    }
    catch {
        try { [Console]::Error.WriteLine("Detailed log write failed: $($_.Exception.Message)") } catch { }
    }
}

function Write-MaintenanceError {
    param([Management.Automation.ErrorRecord]$Record)

    # Rethrowing after rollback must not relabel the original failure as rollback.
    if ([object]::ReferenceEquals($script:reportedException, $Record.Exception)) {
        return
    }
    $script:reportedException = $Record.Exception
    try {
        Write-MaintenanceDiagnostic ("ErrorId={0}; Category={1}; Target={2}" -f
            $Record.FullyQualifiedErrorId, $Record.CategoryInfo, $Record.TargetObject)
        $exception = $Record.Exception
        while ($null -ne $exception) {
            Write-MaintenanceDiagnostic ('Exception={0}; HResult=0x{1:X8}; Message={2}' -f
                $exception.GetType().FullName, $exception.HResult, $exception.Message)
            if ($exception -is [Microsoft.Management.Infrastructure.CimException]) {
                Write-MaintenanceDiagnostic ("CIM NativeErrorCode={0}; ErrorData={1}" -f
                    $exception.NativeErrorCode, ($exception.ErrorData | Format-List * | Out-String -Width 4096))
            }
            $exception = $exception.InnerException
        }
        Write-MaintenanceDiagnostic $Record.InvocationInfo.PositionMessage
        Write-MaintenanceDiagnostic $Record.ScriptStackTrace
    }
    catch {
        Write-MaintenanceDiagnostic "Could not format error details: $($_.Exception.Message)"
    }
}

function Get-Sha256Hex {
    param([Parameter(Mandatory)][string]$LiteralPath)

    $algorithm = [Security.Cryptography.SHA256]::Create()
    $stream = [IO.File]::OpenRead($LiteralPath)
    try {
        return [BitConverter]::ToString(
            $algorithm.ComputeHash($stream)
        ).Replace('-', '')
    }
    finally {
        $stream.Dispose()
        $algorithm.Dispose()
    }
}

function Get-InteractiveIdentity {
    $sessionId = (Get-Process -Id $PID).SessionId
    $explorer = Get-Process -Name 'explorer' -ErrorAction SilentlyContinue |
        Where-Object { $_.SessionId -eq $sessionId } |
        Select-Object -First 1
    if (-not $explorer) {
        throw 'No interactive Explorer process exists in the installer session.'
    }
    $process = Get-CimInstance -ClassName Win32_Process `
        -Filter "ProcessId = $($explorer.Id)"
    $owner = Invoke-CimMethod -InputObject $process -MethodName GetOwnerSid
    if ($owner.ReturnValue -ne 0 -or -not $owner.Sid) {
        throw 'The interactive user identity could not be resolved.'
    }
    $sid = [Security.Principal.SecurityIdentifier]::new($owner.Sid)
    $account = $sid.Translate([Security.Principal.NTAccount])
    $resolvedSid = $account.Translate([Security.Principal.SecurityIdentifier])
    if ($resolvedSid.Value -ne $sid.Value) {
        throw 'The interactive account name does not resolve to its process owner SID.'
    }
    Write-MaintenanceDiagnostic "Interactive account=$($account.Value); SID=$($sid.Value); Session=$sessionId; ExplorerPID=$($explorer.Id)"
    [pscustomobject]@{
        Name = $account.Value
        Sid = $sid.Value
    }
}

function Assert-InstallIdentity {
    $interactive = Get-InteractiveIdentity
    $current = [Security.Principal.WindowsIdentity]::GetCurrent()
    if ($interactive.Sid -ne $current.User.Value) {
        throw (
            'SBMS must be installed from the intended administrator account. ' +
            'Over-the-shoulder credentials would register auto-start for the wrong user.'
        )
    }
    $principal = [Security.Principal.WindowsPrincipal]::new($current)
    if (-not $principal.IsInRole(
        [Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'SBMS setup maintenance requires an elevated administrator token.'
    }
    $interactive
}

function Get-InstalledSbmsProcesses {
    $targets = @(
        [IO.Path]::GetFullPath($tray),
        [IO.Path]::GetFullPath($cli)
    )
    $found = @()
    foreach ($process in Get-Process -Name 'sbms-tray', 'sbms' `
        -ErrorAction SilentlyContinue) {
        try {
            $path = $process.Path
        }
        catch {
            throw "Cannot verify path for SBMS-named process $($process.Id)."
        }
        if (-not $path) {
            throw "Cannot verify path for SBMS-named process $($process.Id)."
        }
        $fullPath = [IO.Path]::GetFullPath($path)
        $matchesInstalledPath = $false
        foreach ($target in $targets) {
            if ($target.Equals(
                $fullPath,
                [StringComparison]::OrdinalIgnoreCase)) {
                $matchesInstalledPath = $true
                break
            }
        }
        if ($matchesInstalledPath) {
            $found += $process
        }
    }
    $found
}

function Stop-Sbms {
    $running = @(Get-InstalledSbmsProcesses)
    if ($running.Count -eq 0) {
        return
    }
    if (-not (Test-Path -LiteralPath $cli)) {
        throw 'An installed SBMS process is running but its shutdown CLI is missing.'
    }

    & $cli shutdown | Out-Null
    $shutdownExit = $LASTEXITCODE
    if ($shutdownExit -ne 0) {
        throw (
            'The installed SBMS version has no compatible graceful shutdown channel. ' +
            'Stop the mapping and exit its tray before upgrading.'
        )
    }

    $deadline = [DateTime]::UtcNow.AddSeconds(30)
    while ([DateTime]::UtcNow -lt $deadline) {
        if (@(Get-InstalledSbmsProcesses).Count -eq 0) {
            return
        }
        Start-Sleep -Milliseconds 200
    }
    throw 'An installed SBMS process did not stop within 30 seconds.'
}

function Stop-ManagedSunshineInstances {
    $manager = Join-Path $InstallRoot 'installer\manage-sunshine-instance.ps1'
    if (-not (Test-Path -LiteralPath $manager -PathType Leaf)) {
        return
    }

    $powershell = Join-Path $PSHOME 'powershell.exe'
    $managerArgs = @(
        '-NoLogo'
        '-NoProfile'
        '-NonInteractive'
        '-ExecutionPolicy'
        'Bypass'
        '-File'
        $manager
        '-Action'
        'StopAll'
    )
    $output = @(& $powershell @managerArgs 2>&1)
    $exitCode = $LASTEXITCODE
    $jsonLine = $output |
        Where-Object { -not [string]::IsNullOrWhiteSpace([string]$_) } |
        Select-Object -Last 1
    if ($exitCode -ne 0 -or $null -eq $jsonLine) {
        throw "Managed Sunshine cleanup failed with exit code $exitCode."
    }

    try {
        $result = [string]$jsonLine | ConvertFrom-Json
    } catch {
        throw "Managed Sunshine cleanup returned an invalid result: $jsonLine"
    }
    if (-not [bool]$result.ok) {
        throw "Managed Sunshine cleanup failed: $($result.message)"
    }
}

function Test-OwnedUpgradeSnapshot {
    param(
        [Parameter(Mandatory)]
        [IO.DirectoryInfo]$Snapshot,

        [Parameter(Mandatory)]
        [string]$BackupRoot
    )

    if ($Snapshot.Name -notmatch '^\d{8}T\d{9}Z$' -or
        ($Snapshot.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
        return $false
    }

    $rootPath = [IO.Path]::GetFullPath((Join-Path $BackupRoot '.'))
    $snapshotPath = [IO.Path]::GetFullPath($Snapshot.FullName)
    $parent = [IO.Directory]::GetParent($snapshotPath)
    if (-not $parent -or
        -not [string]::Equals(
            [IO.Path]::GetFullPath($parent.FullName),
            $rootPath,
            [StringComparison]::OrdinalIgnoreCase) -or
        -not [string]::Equals(
            $snapshotPath,
            [IO.Path]::GetFullPath((Join-Path $rootPath $Snapshot.Name)),
            [StringComparison]::OrdinalIgnoreCase)) {
        return $false
    }

    $markerPath = Join-Path $snapshotPath $backupOwnershipMarker
    $marker = Get-Item -LiteralPath $markerPath -Force -ErrorAction SilentlyContinue
    if (-not $marker -or
        $marker.PSIsContainer -or
        ($marker.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
        return $false
    }

    try {
        [IO.File]::ReadAllText($marker.FullName, [Text.Encoding]::UTF8) -ceq
            $backupOwnershipContent
    }
    catch {
        $false
    }
}

function Backup-SbmsConfiguration {
    $persistentNames = @(
        'config-v1.json'
        'config-v2.json'
        'config-profiles-v1.json'
        'display-overrides-v1.json'
    )
    $sources = @(
        $persistentNames |
            ForEach-Object { Join-Path $configRoot $_ } |
            Where-Object { Test-Path -LiteralPath $_ -PathType Leaf }
    )
    if ($sources.Count -eq 0) {
        return
    }

    $backupRoot = Join-Path $configRoot 'upgrade-backups'
    $stamp = [DateTime]::UtcNow.ToString(
        'yyyyMMddTHHmmssfffZ',
        [Globalization.CultureInfo]::InvariantCulture)
    $snapshot = Join-Path $backupRoot $stamp
    New-Item -ItemType Directory -Path $snapshot -Force | Out-Null

    foreach ($source in $sources) {
        $name = Split-Path -Leaf $source
        $destination = Join-Path $snapshot $name
        Copy-Item -LiteralPath $source -Destination $destination
        $sourceHash = Get-Sha256Hex -LiteralPath $source
        $backupHash = Get-Sha256Hex -LiteralPath $destination
        if ($sourceHash -ne $backupHash) {
            throw "Configuration snapshot verification failed for $name."
        }
    }

    [IO.File]::WriteAllText(
        (Join-Path $snapshot $backupOwnershipMarker),
        $backupOwnershipContent,
        [Text.UTF8Encoding]::new($false))

    $staleSnapshots = @(
        Get-ChildItem -LiteralPath $backupRoot -Directory -Force |
            Where-Object {
                Test-OwnedUpgradeSnapshot -Snapshot $_ -BackupRoot $backupRoot
            } |
            Sort-Object Name -Descending |
            Select-Object -Skip $backupRetention
    )
    foreach ($staleSnapshot in $staleSnapshots) {
        $current = Get-Item -LiteralPath $staleSnapshot.FullName -Force `
            -ErrorAction SilentlyContinue
        if (-not $current -or
            -not (Test-OwnedUpgradeSnapshot `
                -Snapshot $current `
                -BackupRoot $backupRoot)) {
            throw "Upgrade snapshot ownership changed before retention cleanup."
        }
        Remove-Item -LiteralPath $current.FullName -Recurse -Force
    }
}

function Prepare-SbmsUpgrade {
    Assert-InstallIdentity | Out-Null
    Stop-Sbms
    Backup-SbmsConfiguration
}

function Get-VerifiedTask {
    param(
        [Parameter(Mandatory)]
        [string]$Path,

        [Parameter(Mandatory)]
        [string]$Name
    )

    $task = Get-ScheduledTask -TaskPath $Path -TaskName $Name `
        -ErrorAction SilentlyContinue
    if (-not $task) {
        return $null
    }
    if ($task.Actions.Count -ne 1) {
        throw "Scheduled task collision at $Path$Name."
    }
    $action = $task.Actions[0]
    $ownedArguments = [string]::IsNullOrEmpty($action.Arguments) -or
        $action.Arguments -ceq '--background'
    if (-not [string]::Equals(
            $action.Execute,
            $tray,
            [StringComparison]::OrdinalIgnoreCase) -or
        -not $ownedArguments -or
        -not [string]::Equals(
            $action.WorkingDirectory,
            $InstallRoot,
            [StringComparison]::OrdinalIgnoreCase)) {
        throw "Scheduled task collision at $Path$Name."
    }
    $task
}

function Get-OwnedTask {
    Get-VerifiedTask -Path $taskPath -Name $taskName
}

function Get-LegacyOwnedTask {
    Get-VerifiedTask -Path $legacyTaskPath -Name $legacyTaskName
}

function Get-OwnedTaskEntries {
    @(
        [pscustomobject]@{
            Task = Get-OwnedTask
            Path = $taskPath
            Name = $taskName
        },
        [pscustomobject]@{
            Task = Get-LegacyOwnedTask
            Path = $legacyTaskPath
            Name = $legacyTaskName
        }
    )
}

function Remove-SbmsTask {
    foreach ($entry in (Get-OwnedTaskEntries)) {
        if (-not $entry.Task) {
            continue
        }
        Stop-ScheduledTask -TaskPath $entry.Path -TaskName $entry.Name `
            -ErrorAction SilentlyContinue
        Unregister-ScheduledTask -TaskPath $entry.Path -TaskName $entry.Name `
            -Confirm:$false
    }
}

function Get-OwnedTaskSnapshots {
    foreach ($entry in (Get-OwnedTaskEntries)) {
        if (-not $entry.Task) {
            continue
        }
        [pscustomobject]@{
            Path = $entry.Path
            Name = $entry.Name
            Xml = Export-ScheduledTask `
                -TaskPath $entry.Path `
                -TaskName $entry.Name
            WasRunning = $entry.Task.State -eq 'Running'
        }
    }
}

function Restore-SbmsTasks {
    param([object[]]$Snapshots)

    Remove-SbmsTask
    foreach ($snapshot in $Snapshots) {
        Register-ScheduledTask `
            -TaskPath $snapshot.Path `
            -TaskName $snapshot.Name `
            -Xml $snapshot.Xml |
            Out-Null
        if ($snapshot.WasRunning) {
            Start-ScheduledTask `
                -TaskPath $snapshot.Path `
                -TaskName $snapshot.Name
        }
    }
}

function Test-SbmsTrayReady {
    param([int[]]$ProcessIds)
    if (-not ('SBMS.TrayStartup' -as [type])) {
        Add-Type -IgnoreWarnings -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
namespace SBMS {
    public static class TrayStartup {
        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        private static extern IntPtr FindWindow(string className, string title);
        [DllImport("user32.dll")]
        private static extern uint GetWindowThreadProcessId(IntPtr window, out uint processId);
        public static int HostProcessId() {
            uint processId;
            GetWindowThreadProcessId(FindWindow("SbmsTrayHostWindow", null), out processId);
            return (int)processId;
        }
    }
}
'@
    }
    $hostProcessId = [SBMS.TrayStartup]::HostProcessId()
    $hostProcessId -gt 0 -and $hostProcessId -in $ProcessIds
}

function Install-SbmsTask {
    param([switch]$DeferStart)

    $script:maintenanceStage = 'Build startup task'
    $interactive = Assert-InstallIdentity
    Write-MaintenanceDiagnostic "Task=$taskPath$taskName; Account=$($interactive.Name); SID=$($interactive.Sid); DeferStart=$DeferStart"
    if (Get-OwnedTask) {
        throw "Owned scheduled task already exists at $taskPath$taskName."
    }
    $taskAction = New-ScheduledTaskAction -Execute $tray `
        -Argument '--background' `
        -WorkingDirectory $InstallRoot
    $trigger = New-ScheduledTaskTrigger -AtLogOn -User $interactive.Name
    if ($DeferStart) {
        # Only future logons may start the new host while its driver awaits reboot.
        $trigger.StartBoundary = [DateTime]::Now.ToString('yyyy-MM-ddTHH:mm:ss')
    }
    $principal = New-ScheduledTaskPrincipal `
        -UserId $interactive.Name `
        -LogonType Interactive `
        -RunLevel Highest
    $settings = New-ScheduledTaskSettingsSet `
        -AllowStartIfOnBatteries `
        -DontStopIfGoingOnBatteries `
        -ExecutionTimeLimit ([TimeSpan]::Zero) `
        -MultipleInstances IgnoreNew
    # A current-session logon trigger may fire as soon as the task is registered.
    # Snapshot existing processes first so that immediate start counts as the new tray.
    $existingProcessIds = @(
        Get-InstalledSbmsProcesses |
            ForEach-Object { $_.Id }
    )
    $brokerMarker = [System.Threading.Mutex]::new($false, 'Local\SBMS-Manual-Launch-Broker-7EB4D7A8')
    try {
        try {
            foreach ($part in @($taskAction, $trigger, $principal, $settings)) {
                $properties = [ordered]@{ Class = $part.CimSystemProperties.ClassName }
                foreach ($property in $part.CimInstanceProperties) {
                    $properties[$property.Name] = $property.Value
                }
                Write-MaintenanceDiagnostic ($properties | ConvertTo-Json -Depth 4)
            }
        }
        catch {
            Write-MaintenanceDiagnostic "Could not format task details: $($_.Exception.Message)"
        }
        $script:maintenanceStage = 'Register startup task'
        Register-ScheduledTask `
            -TaskPath $taskPath `
            -TaskName $taskName `
            -Action $taskAction `
            -Trigger $trigger `
            -Principal $principal `
            -Settings $settings `
            -Description 'Starts the SBMS tray with the privileges required by its protected session gate.' |
            Out-Null
        if ($DeferStart) {
            return
        }
        $script:maintenanceStage = 'Start startup task'
        Start-ScheduledTask -TaskPath $taskPath -TaskName $taskName
        $deadline = [DateTime]::UtcNow.AddSeconds(10)
        while ([DateTime]::UtcNow -lt $deadline) {
            $started = @(
                Get-InstalledSbmsProcesses |
                    Where-Object { $_.Id -notin $existingProcessIds }
            )
            # Keep the marker alive until the new tray has read it and published
            # its host window, not merely until its process exists.
            if ($started.Count -gt 0 -and (Test-SbmsTrayReady -ProcessIds @($started.Id))) {
                return
            }
            Start-Sleep -Milliseconds 200
        }
        throw 'The SBMS tray did not start from its registered logon task.'
    }
    finally {
        $brokerMarker.Dispose()
    }
}

function Find-SbmsDriverPackages {
    $infRoot = Join-Path $env:SystemRoot 'INF'
    foreach ($file in Get-ChildItem -LiteralPath $infRoot -Filter 'oem*.inf' -File) {
        $text = [IO.File]::ReadAllText($file.FullName)
        if ($text -match '(?i)SBMS\\IndirectDisplay' -and
            $text -match '(?i)Provider\s*=\s*"SBMS"' -and
            $text -match '(?i)4D36E968-E325-11CE-BFC1-08002BE10318') {
            $file
        }
    }
}

function Find-ObsoleteSbmsDriverPackages {
    $sourceText = [IO.File]::ReadAllText($driverInf)
    $sourceMatch = [regex]::Match(
        $sourceText,
        '(?im)^\s*DriverVer\s*=\s*(?<value>.+?)\s*$'
    )
    if (-not $sourceMatch.Success) {
        throw "DriverVer is missing from $driverInf"
    }
    $currentVersion = $sourceMatch.Groups['value'].Value.Trim()

    foreach ($package in Find-SbmsDriverPackages) {
        $packageText = [IO.File]::ReadAllText($package.FullName)
        $packageMatch = [regex]::Match(
            $packageText,
            '(?im)^\s*DriverVer\s*=\s*(?<value>.+?)\s*$'
        )
        if (-not $packageMatch.Success -or
            $packageMatch.Groups['value'].Value.Trim() -ne $currentVersion) {
            $package
        }
    }
}

function Install-SbmsDriver {
    if (-not (Test-Path -LiteralPath $driverInf)) {
        throw "Driver package is missing: $driverInf"
    }
    . (Join-Path $PSScriptRoot 'driver-trust.ps1')
    Invoke-SbmsDriverInstall -DriverInf $driverInf -TrustCertificate:$TrustCertificate `
        -RestartRequired ([ref]$script:restartRequired)
}

function Remove-DriverPackages {
    param([IO.FileInfo[]]$Packages)

    foreach ($package in $Packages) {
        $nativeArgs = @('/delete-driver', $package.Name, '/uninstall')
        & pnputil.exe @nativeArgs
        if ($LASTEXITCODE -ne 0) {
            throw "pnputil delete-driver $($package.Name) failed with exit code $LASTEXITCODE"
        }
    }
}

function Remove-SbmsDriver {
    $device = Get-PnpDevice -InstanceId $deviceInstance `
        -ErrorAction SilentlyContinue
    if ($device) {
        & pnputil.exe /remove-device $deviceInstance
        if ($LASTEXITCODE -ne 0) {
            throw "pnputil remove-device failed with exit code $LASTEXITCODE"
        }
    }
    Remove-DriverPackages -Packages @(Find-SbmsDriverPackages)
}

function Test-UninstallPreflight {
    Assert-InstallIdentity | Out-Null
    Get-InstalledSbmsProcesses | Out-Null
    Get-OwnedTask | Out-Null
    Get-LegacyOwnedTask | Out-Null
    Find-SbmsDriverPackages | Out-Null
}

function Install-Sbms {
    $script:maintenanceStage = 'Install preflight'
    Assert-InstallIdentity | Out-Null
    $taskSnapshots = @(Get-OwnedTaskSnapshots)
    Remove-SbmsTask
    $before = @(
        Find-SbmsDriverPackages |
            ForEach-Object { $_.Name }
    )
    try {
        $script:maintenanceStage = 'Install driver'
        Install-SbmsDriver
        Write-MaintenanceDiagnostic "Driver installation completed; RestartRequired=$script:restartRequired"
        Install-SbmsTask -DeferStart:$script:restartRequired
    }
    catch {
        $failure = $_
        Write-MaintenanceError $failure
        $script:maintenanceStage = 'Rollback installation'
        Remove-SbmsTask
        $added = @(
            @(Find-SbmsDriverPackages) |
                Where-Object { $_.Name -notin $before }
        )
        if ($added.Count -gt 0) {
            Remove-DriverPackages -Packages $added
        }
        if ($taskSnapshots.Count -gt 0) {
            try {
                Restore-SbmsTasks -Snapshots $taskSnapshots
            }
            catch {
                throw (
                    "$failure Startup-task compensation also failed: " +
                    $_.Exception.Message
                )
            }
        }
        throw $failure
    }

    # Keep the old package while Windows still needs a reboot to finish updating it.
    if ($script:restartRequired) {
        return
    }
    # The new package and startup task are working. Old SBMS packages are no
    # longer useful for rollback and otherwise accumulate in DriverStore.
    $script:maintenanceStage = 'Remove obsolete drivers'
    Remove-DriverPackages -Packages @(Find-ObsoleteSbmsDriverPackages)
}

function Uninstall-Sbms {
    Test-UninstallPreflight
    Stop-Sbms
    Stop-ManagedSunshineInstances
    $taskSnapshots = @(Get-OwnedTaskSnapshots)
    Remove-SbmsTask
    try {
        Remove-SbmsDriver
    }
    catch {
        $failure = $_
        try {
            Install-SbmsDriver
            if ($taskSnapshots.Count -gt 0) {
                Restore-SbmsTasks -Snapshots $taskSnapshots
            }
        }
        catch {
            throw (
                "$failure Compensation also failed: $($_.Exception.Message)"
            )
        }
        throw "$failure External state was restored; application files were retained."
    }
}

function Invoke-MaintenanceAction {
    param([scriptblock]$Operation)

    try {
        # Inno captures UTF-8. Set the console code page before native commands run.
        [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
        $OutputEncoding = [Console]::OutputEncoding
        $current = [Security.Principal.WindowsIdentity]::GetCurrent()
        Write-MaintenanceDiagnostic ("Action=$Action; Root=$InstallRoot; PID=$PID; PS=$($PSVersionTable.PSVersion); OS=$([Environment]::OSVersion.VersionString); Is64Bit=$([Environment]::Is64BitProcess); Culture=$([Globalization.CultureInfo]::CurrentCulture.Name); OutputCodePage=$([Console]::OutputEncoding.CodePage); Account=$($current.Name); SID=$($current.User.Value)")
        if (Test-Path -LiteralPath $tray) {
            try {
                Write-MaintenanceDiagnostic "TrayVersion=$([Diagnostics.FileVersionInfo]::GetVersionInfo($tray).FileVersion)"
            }
            catch {
                Write-MaintenanceDiagnostic "Could not read tray version: $($_.Exception.Message)"
            }
        }
        & $Operation
        Write-MaintenanceDiagnostic 'Completed'
    }
    catch {
        # Setup captures stdout/stderr even if PowerShell cannot start this script.
        # Keep the original exception and location visible in the persistent log.
        [Console]::Error.WriteLine("SBMS $Action failed: $($_.Exception.Message)")
        Write-MaintenanceError $_
        exit 1
    }
}

switch ($Action) {
    'PrepareUpgrade' {
        Invoke-MaintenanceAction { Prepare-SbmsUpgrade }
    }
    'Stop' {
        Invoke-MaintenanceAction { Stop-Sbms }
    }
    'PreflightUninstall' {
        Invoke-MaintenanceAction { Test-UninstallPreflight }
    }
    'Install' {
        Invoke-MaintenanceAction { Install-Sbms }
        if ($script:restartRequired) {
            exit 3010
        }
    }
    'Uninstall' {
        Invoke-MaintenanceAction { Uninstall-Sbms }
    }
}
