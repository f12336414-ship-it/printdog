param(
    [string]$InstallDir = "C:\printdog",
    [string]$PrinterName = "PrintDog",
    [int]$Port = 631,
    [string]$IppHost = "",
    [ValidateSet("dry-run", "system", "command")]
    [string]$PrintMode = "dry-run",
    [string]$ApiToken = "",
    [string]$PrinterUuid = "",
    [switch]$ForceConfig,
    [switch]$ReinstallPrinter,
    [switch]$SkipPrinter,
    [switch]$SkipFirewall,
    [switch]$SkipWindowsFeature,
    [switch]$KeepServiceOnPrinterFailure,
    [switch]$SkipStartupCheck,
    [switch]$NoOpenAdmin,
    [ValidateSet("auto", "ipp-url", "internet-port", "printui-class", "connection-name", "printui-connection")]
    [string]$PrinterInstallMethod = "auto",
    [switch]$NoSelfElevate
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$ServiceName = "PrintDog"
$LegacyTaskName = "PrintDog"
$FirewallRulePrefix = "PrintDog IPP"
$UriPath = "/ipp/printdog"
$ScriptPath = $MyInvocation.MyCommand.Path
$PackageRoot = Split-Path -Parent $ScriptPath
$InstallStarted = $false
$TranscriptStarted = $false
$PortWasSpecified = $MyInvocation.BoundParameters.ContainsKey("Port")
$PrinterNameWasSpecified = $MyInvocation.BoundParameters.ContainsKey("PrinterName")

$State = [ordered]@{
    CreatedService = $false
    StartedService = $false
    StoppedExistingService = $false
    LegacyTaskXml = $null
    RemovedLegacyTask = $false
    CreatedFirewallRuleNames = New-Object System.Collections.Generic.List[string]
    CreatedPrinterPortNames = New-Object System.Collections.Generic.List[string]
    AddedPrinter = $false
    RemovedExistingPrinter = $false
    ExeBackup = $null
    ConfigBackup = $null
    CreatedConfig = $false
}

function Open-AdminPage {
    if ($NoOpenAdmin) { return }
    $url = "http://127.0.0.1:$Port/admin/"
    Write-Host "Opening admin page: $url"
    try {
        Start-Process -FilePath $url -ErrorAction Stop | Out-Null
    } catch {
        Write-Warning "Could not open admin page automatically: $($_.Exception.Message). Open $url manually."
    }
}

function Test-IsAdmin {
    return ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
        [Security.Principal.WindowsBuiltInRole]::Administrator
    )
}

function Restart-ElevatedIfNeeded {
    if ((Test-IsAdmin) -or $NoSelfElevate) {
        return
    }

    Write-Host "Administrator privileges are required. Relaunching elevated..."
    $args = New-Object System.Collections.Generic.List[string]
    $args.Add("-NoProfile")
    $args.Add("-ExecutionPolicy")
    $args.Add("Bypass")
    $args.Add("-File")
        $args.Add($ScriptPath)
    foreach ($entry in $MyInvocation.BoundParameters.GetEnumerator()) {
        if ($entry.Key -eq "NoSelfElevate") {
            continue
        }
        if ($entry.Value -is [System.Management.Automation.SwitchParameter]) {
            if ($entry.Value.IsPresent) {
                $args.Add("-$($entry.Key)")
            }
            continue
        }
        $args.Add("-$($entry.Key)")
        $args.Add([string]$entry.Value)
    }
    $args.Add("-NoSelfElevate")

    try {
        $proc = Start-Process -FilePath "powershell.exe" -ArgumentList $args.ToArray() -Verb RunAs -Wait -PassThru
        exit $proc.ExitCode
    } catch {
        Write-Error "Elevation was cancelled or failed: $($_.Exception.Message)"
        exit 1
    }
}

function Write-Step([string]$Message) {
    Write-Host ""
    Write-Host "==> $Message"
}

function Write-Info([string]$Message) {
    Write-Host "    $Message"
}

function Start-InstallLog {
    $logDir = Join-Path $PackageRoot "logs"
    New-Item -ItemType Directory -Force -Path $logDir | Out-Null
    $logPath = Join-Path $logDir ("install-" + (Get-Date -Format "yyyyMMdd-HHmmss") + ".log")
    Start-Transcript -Path $logPath -Force | Out-Null
    $script:TranscriptStarted = $true
    Write-Info "Install log: $logPath"
}

function New-SecretToken {
    $bytes = New-Object byte[] 32
    $rng = [System.Security.Cryptography.RandomNumberGenerator]::Create()
    try {
        $rng.GetBytes($bytes)
    } finally {
        $rng.Dispose()
    }
    return [Convert]::ToBase64String($bytes).TrimEnd("=").Replace("+", "-").Replace("/", "_")
}

function To-TomlPath([string]$Path) {
    return $Path.Replace("\", "/")
}

function Backup-FileIfExists([string]$Path, [string]$BackupDir) {
    if (-not (Test-Path $Path)) {
        return $null
    }
    New-Item -ItemType Directory -Force -Path $BackupDir | Out-Null
    $backupPath = Join-Path $BackupDir ((Split-Path -Leaf $Path) + "." + (Get-Date -Format "yyyyMMddHHmmss") + ".bak")
    Copy-Item -LiteralPath $Path -Destination $backupPath -Force
    return $backupPath
}

function Restore-FileBackup([string]$BackupPath, [string]$TargetPath) {
    if ($BackupPath -and (Test-Path $BackupPath)) {
        Copy-Item -LiteralPath $BackupPath -Destination $TargetPath -Force
    }
}

function Write-Utf8NoBomFile([string]$Path, [string]$Content) {
    $encoding = New-Object System.Text.UTF8Encoding -ArgumentList $false
    [System.IO.File]::WriteAllText($Path, $Content, $encoding)
}

function Test-CommandExists([string]$Name) {
    return $null -ne (Get-Command $Name -ErrorAction SilentlyContinue)
}

function Get-OsSummary {
    try {
        $os = Get-CimInstance Win32_OperatingSystem -ErrorAction Stop
    } catch {
        $os = Get-WmiObject Win32_OperatingSystem -ErrorAction SilentlyContinue
    }

    if ($os) {
        return "$($os.Caption) version=$($os.Version) build=$($os.BuildNumber)"
    }
    return [System.Environment]::OSVersion.VersionString
}

function Invoke-ExternalCommand([string]$FilePath, [string[]]$Arguments, [string]$FailureMessage) {
    $output = & $FilePath @Arguments 2>&1
    if ($LASTEXITCODE -ne 0) {
        throw "$FailureMessage (exit=$LASTEXITCODE): $($output | Out-String)"
    }
    return $output
}

function Get-RecentFileText([string]$Path, [int]$Lines = 80) {
    if (-not (Test-Path $Path)) {
        return "<missing: $Path>"
    }
    try {
        $text = (Get-Content $Path -Tail $Lines -ErrorAction Stop) -join "`n"
    } catch {
        $text = (Get-Content $Path -ErrorAction SilentlyContinue | Select-Object -Last $Lines) -join "`n"
    }
    if ($text.Trim().Length -eq 0) {
        return "<empty: $Path>"
    }
    return $text
}

function Get-PortListenerDetails([int]$TargetPort) {
    if (Test-CommandExists "Get-NetTCPConnection") {
        $listeners = @(Get-NetTCPConnection -LocalPort $TargetPort -State Listen -ErrorAction SilentlyContinue)
        if ($listeners.Count -eq 0) {
            return "No TCP listener on port $TargetPort."
        }

        return ($listeners | ForEach-Object {
            $proc = Get-Process -Id $_.OwningProcess -ErrorAction SilentlyContinue
            if ($proc) {
                "$($_.LocalAddress):$($_.LocalPort) pid=$($_.OwningProcess) process=$($proc.ProcessName)"
            } else {
                "$($_.LocalAddress):$($_.LocalPort) pid=$($_.OwningProcess)"
            }
        }) -join "`n"
    }

    $matches = @(netstat -ano -p tcp | Select-String -Pattern "LISTENING\s+\d+$" | Where-Object {
        $_.Line -match "[:\.]$TargetPort\s"
    })
    if ($matches.Count -eq 0) {
        return "No TCP listener on port $TargetPort."
    }
    return ($matches | ForEach-Object { $_.Line }) -join "`n"
}

function Get-PrintDogProcessDetails {
    $installExe = Join-Path $InstallDir "printdog.exe"
    $processes = @(Get-PrintDogProcesses $installExe)
    if ($processes.Count -eq 0) {
        return "No printdog.exe process for $installExe."
    }
    return ($processes | ForEach-Object {
        "pid=$($_.ProcessId) path=$($_.ExecutablePath) command=$($_.CommandLine)"
    }) -join "`n"
}

function Get-PrintDogServiceDetails {
    try {
        $svc = Get-CimInstance Win32_Service -Filter "Name='$ServiceName'" -ErrorAction Stop
    } catch {
        $svc = $null
    }
    if (-not $svc) {
        return "Windows service '$ServiceName' is not installed."
    }
    return "Service state=$($svc.State) start_mode=$($svc.StartMode) exit_code=$($svc.ExitCode) pid=$($svc.ProcessId)`nbinPath=$($svc.PathName)"
}

function Get-LatestServiceLog {
    # The service logs through tracing-appender's daily roller, so the file on
    # disk is printdog.log.<date>, not a fixed printdog.log.
    $logDir = Join-Path $InstallDir "logs"
    if (-not (Test-Path $logDir)) {
        return $null
    }
    return Get-ChildItem -Path $logDir -Filter "printdog.log*" -File -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTime -Descending |
        Select-Object -First 1 -ExpandProperty FullName
}

function Get-StartupDiagnostics {
    $logPath = Get-LatestServiceLog
    $configPath = Join-Path $InstallDir "printdog.toml"
    $out = New-Object System.Collections.Generic.List[string]
    $out.Add("Service:`n$(Get-PrintDogServiceDetails)") | Out-Null
    $out.Add("Processes:`n$(Get-PrintDogProcessDetails)") | Out-Null
    $out.Add("Port $Port listeners:`n$(Get-PortListenerDetails $Port)") | Out-Null
    $out.Add("Config: $configPath exists=$(Test-Path $configPath)") | Out-Null
    if ($logPath) {
        $out.Add("Recent printdog.log:`n$(Get-RecentFileText $logPath 120)") | Out-Null
    } else {
        $out.Add("Recent printdog.log:`n<no printdog.log* under $(Join-Path $InstallDir 'logs')>") | Out-Null
    }
    return $out -join "`n`n"
}

function Get-ConfigString([string]$Path, [string]$Key, [string]$DefaultValue) {
    if (-not (Test-Path $Path)) {
        return $DefaultValue
    }
    $pattern = "^\s*$([regex]::Escape($Key))\s*=\s*`"([^`"]*)`""
    $match = Select-String -Path $Path -Pattern $pattern | Select-Object -First 1
    if ($match) {
        return $match.Matches[0].Groups[1].Value
    }
    return $DefaultValue
}

function Get-ConfigInt([string]$Path, [string]$Key, [int]$DefaultValue) {
    if (-not (Test-Path $Path)) {
        return $DefaultValue
    }
    $pattern = "^\s*$([regex]::Escape($Key))\s*=\s*(\d+)"
    $match = Select-String -Path $Path -Pattern $pattern | Select-Object -First 1
    if ($match) {
        return [int]$match.Matches[0].Groups[1].Value
    }
    return $DefaultValue
}

function Assert-ExistingConfigUsesRedb([string]$Path) {
    if (-not (Test-Path $Path)) {
        return
    }
    $content = Get-Content $Path -Raw -ErrorAction SilentlyContinue
    $requiredPatterns = @(
        '(?ms)^\s*\[database\][^\[]*?driver\s*=\s*"?redb"?',
        '(?ms)^\s*\[queue\][^\[]*?driver\s*=\s*"?redb"?'
    )
    foreach ($pattern in $requiredPatterns) {
        if ($content -notmatch $pattern) {
            throw "Existing config $Path uses legacy database settings. PrintDog now supports only [database].driver=redb and [queue].driver=redb. Use -ForceConfig to regenerate config, or edit $Path manually."
        }
    }
}

function Apply-ExistingConfigValues([string]$Path) {
    Assert-ExistingConfigUsesRedb $Path
    $configuredPrinterName = Get-ConfigString $Path "printer_name" $PrinterName
    $configuredPort = Get-ConfigInt $Path "port" $Port

    if ($PortWasSpecified -and $configuredPort -ne $Port) {
        throw "Existing config $Path uses port=$configuredPort, but installer was called with -Port $Port. Use -ForceConfig to regenerate config, or edit $Path manually."
    }
    if ($PrinterNameWasSpecified -and $configuredPrinterName -ne $PrinterName) {
        throw "Existing config $Path uses printer_name='$configuredPrinterName', but installer was called with -PrinterName '$PrinterName'. Use -ForceConfig to regenerate config, or edit $Path manually."
    }

    $script:PrinterName = $configuredPrinterName
    $script:Port = $configuredPort
    Write-Info "Effective config values: printer_name=$PrinterName, port=$Port"
}

function Test-PortAvailable([int]$TargetPort) {
    if (Test-CommandExists "Get-NetTCPConnection") {
        $listeners = @(Get-NetTCPConnection -LocalPort $TargetPort -State Listen -ErrorAction SilentlyContinue)
        if ($listeners.Count -eq 0) {
            return
        }

        $details = $listeners | ForEach-Object {
            $proc = Get-Process -Id $_.OwningProcess -ErrorAction SilentlyContinue
            if ($proc) {
                "$($_.LocalAddress):$($_.LocalPort) pid=$($_.OwningProcess) process=$($proc.ProcessName)"
            } else {
                "$($_.LocalAddress):$($_.LocalPort) pid=$($_.OwningProcess)"
            }
        }
        throw "Port $TargetPort is already listening:`n$($details -join "`n")"
    }

    $matches = @(netstat -ano -p tcp | Select-String -Pattern "LISTENING\s+\d+$" | Where-Object {
        $_.Line -match "[:\.]$TargetPort\s"
    })
    if ($matches.Count -gt 0) {
        throw "Port $TargetPort is already listening:`n$($matches | ForEach-Object { $_.Line } | Out-String)"
    }
}

function Enable-InternetPrintingClientFeature {
    if ($SkipWindowsFeature) {
        Write-Info "Skipping Windows optional feature checks."
        return
    }

    $featureName = "Printing-Foundation-InternetPrinting-Client"
    if (Test-CommandExists "Get-WindowsOptionalFeature") {
        $feature = Get-WindowsOptionalFeature -Online -FeatureName $featureName -ErrorAction SilentlyContinue
        if ($feature) {
            if ($feature.State -eq "Enabled") {
                Write-Info "Windows Internet Printing Client feature is enabled."
                return
            }

            Write-Info "Enabling Windows Internet Printing Client feature."
            Enable-WindowsOptionalFeature -Online -FeatureName $featureName -All -NoRestart -ErrorAction Stop | Out-Null
            return
        }
    }

    $dism = Join-Path $env:WINDIR "System32\dism.exe"
    if (Test-Path $dism) {
        $featureInfo = & $dism /Online /Get-FeatureInfo "/FeatureName:$featureName" 2>&1 | Out-String
        if ($LASTEXITCODE -eq 0 -and $featureInfo -match "State\s*:\s*Enabled") {
            Write-Info "Windows Internet Printing Client feature is enabled."
            return
        }
        if ($LASTEXITCODE -eq 0 -and $featureInfo -match "State\s*:\s*Disabled") {
            Write-Info "Enabling Windows Internet Printing Client feature through DISM."
            Invoke-ExternalCommand $dism @("/Online", "/Enable-Feature", "/FeatureName:$featureName", "/All", "/NoRestart") "Failed to enable Internet Printing Client"
            return
        }
    }

    Write-Info "Could not query Internet Printing Client feature; continuing with printer install fallbacks."
}

function Assert-Preflight {
    Write-Step "Preflight checks"
    if ([System.Environment]::OSVersion.Platform -ne [System.PlatformID]::Win32NT) {
        throw "This installer supports Windows only."
    }
    Write-Info "OS: $(Get-OsSummary)"
    if ($Port -lt 1 -or $Port -gt 65535) {
        throw "Invalid port: $Port"
    }
    if ($PrinterName.Contains('"')) {
        throw "PrinterName cannot contain double quotes."
    }
    if ($IppHost.Contains('"')) {
        throw "IppHost cannot contain double quotes."
    }
    if ($InstallDir.Trim().Length -lt 4) {
        throw "InstallDir is too short or unsafe: $InstallDir"
    }

    foreach ($commandName in @("powershell.exe", "rundll32.exe", "sc.exe")) {
        if (-not (Get-Command $commandName -ErrorAction SilentlyContinue)) {
            throw "Required Windows command is missing: $commandName"
        }
    }
    if ((-not $SkipFirewall) -and (-not (Get-Command "netsh.exe" -ErrorAction SilentlyContinue))) {
        throw "Required Windows command is missing: netsh.exe"
    }
    if (-not (Test-CommandExists "Get-Printer")) {
        Write-Info "Get-Printer is not available; installer will use WMI printer detection fallback."
    }
    if (-not (Test-CommandExists "Remove-Printer")) {
        Write-Info "Remove-Printer is not available; installer will use printui.dll printer removal fallback."
    }
    if ((-not $SkipFirewall) -and (-not (Test-CommandExists "New-NetFirewallRule"))) {
        Write-Info "NetSecurity PowerShell module is not available; installer will use netsh firewall fallback."
    }

    $spooler = Get-Service Spooler -ErrorAction Stop
    if ($spooler.Status -ne "Running") {
        Write-Info "Starting Print Spooler"
        Start-Service Spooler
    }
    Set-Service Spooler -StartupType Automatic

    Enable-InternetPrintingClientFeature

    $addPrinter = Get-Command Add-Printer -ErrorAction SilentlyContinue
    if ($addPrinter -and $addPrinter.Parameters.ContainsKey("IppURL")) {
        Write-Info "Add-Printer supports -IppURL."
    } else {
        Write-Info "Add-Printer does not support -IppURL; installer will use printui.dll fallback."
        $inf = Join-Path $env:WINDIR "inf\ntprint.inf"
        if (-not (Test-Path $inf)) {
            throw "Fallback requires Windows inbox printer INF, but it was not found: $inf"
        }
    }
    Write-Info "Preflight passed."
}

function Get-PrintDogService {
    return Get-Service -Name $ServiceName -ErrorAction SilentlyContinue
}

# --- Legacy scheduled task (pre-service deployments) --------------------
# Older installs ran printdog.exe from a "PrintDog" scheduled task. The
# installer migrates those to a Windows service: the task is exported (so a
# failed install can restore it) and then removed so the two don't both
# launch printdog.exe at boot and fight over the port.

function Test-LegacyTaskExists {
    if (Test-CommandExists "Get-ScheduledTask") {
        return $null -ne (Get-ScheduledTask -TaskName $LegacyTaskName -ErrorAction SilentlyContinue)
    }
    & schtasks.exe /Query /TN $LegacyTaskName > $null 2>&1
    return $LASTEXITCODE -eq 0
}

function Export-LegacyTaskXml {
    if (Test-CommandExists "Export-ScheduledTask") {
        return Export-ScheduledTask -TaskName $LegacyTaskName -ErrorAction SilentlyContinue
    }
    $output = & schtasks.exe /Query /TN $LegacyTaskName /XML 2>$null
    if ($LASTEXITCODE -eq 0) {
        return ($output | Out-String)
    }
    return $null
}

function Remove-LegacyTask {
    & schtasks.exe /End /TN $LegacyTaskName > $null 2>&1
    & schtasks.exe /Delete /TN $LegacyTaskName /F > $null 2>&1
    if (Test-CommandExists "Unregister-ScheduledTask") {
        Unregister-ScheduledTask -TaskName $LegacyTaskName -Confirm:$false -ErrorAction SilentlyContinue
    }
}

function Restore-LegacyTask([string]$Xml) {
    if (-not $Xml) {
        return
    }
    if (Test-CommandExists "Register-ScheduledTask") {
        Register-ScheduledTask -TaskName $LegacyTaskName -Xml $Xml -Force | Out-Null
        return
    }
    $tmp = Join-Path $env:TEMP ("printdog-task-" + [guid]::NewGuid().ToString() + ".xml")
    try {
        Write-Utf8NoBomFile $tmp $Xml
        & schtasks.exe /Create /TN $LegacyTaskName /XML $tmp /F > $null 2>&1
    } finally {
        Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue
    }
}

function Remove-LegacyTaskForMigration {
    if (-not (Test-LegacyTaskExists)) {
        return
    }
    Write-Info "Found legacy '$LegacyTaskName' scheduled task; migrating to a Windows service."
    try {
        $State.LegacyTaskXml = Export-LegacyTaskXml
    } catch {
        Write-Info "Could not export legacy scheduled task: $($_.Exception.Message)"
    }
    Remove-LegacyTask
    $State.RemovedLegacyTask = $true
}

function Get-PrintDogProcesses([string]$ExePath) {
    try {
        return @(Get-CimInstance Win32_Process -Filter "name='printdog.exe'" -ErrorAction Stop |
            Where-Object { $_.ExecutablePath -eq $ExePath })
    } catch {
        return @(Get-WmiObject Win32_Process -Filter "name='printdog.exe'" -ErrorAction SilentlyContinue |
            Where-Object { $_.ExecutablePath -eq $ExePath })
    }
}

function Stop-ExistingPrintDog {
    $installExe = Join-Path $InstallDir "printdog.exe"

    # Stop the service first so it releases the lock on printdog.exe before
    # the installer overwrites the binary.
    $svc = Get-PrintDogService
    if ($svc -and $svc.Status -ne "Stopped") {
        Write-Info "Stopping existing '$ServiceName' service."
        try {
            Stop-Service -Name $ServiceName -Force -ErrorAction Stop
        } catch {
            Write-Info "Stop-Service reported: $($_.Exception.Message)"
        }
        $State.StoppedExistingService = $true
    }

    # A legacy scheduled-task deployment may still have printdog.exe running.
    if (Test-LegacyTaskExists) {
        & schtasks.exe /End /TN $LegacyTaskName > $null 2>&1
    }

    Start-Sleep -Seconds 1
    Get-PrintDogProcesses $installExe |
        ForEach-Object {
            Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue
        }
}

function Write-PrintDogConfig([string]$ConfigPath, [string]$Token, [string]$Uuid) {
    $dataDir = To-TomlPath (Join-Path $InstallDir "data\printdog.redb")
    $filesDir = To-TomlPath (Join-Path $InstallDir "files")
    $apiUrl = "http://127.0.0.1:$Port"

    $config = @"
[server]
host = "0.0.0.0"
port = $Port
body_limit_bytes = 536870912

[database]
driver = "redb"
path = "$dataDir"

[storage]
driver = "local"
path = "$filesDir"

[queue]
driver = "redb"

[worker]
enabled = true
poll_interval_ms = 1000
batch_size = 16
max_attempts = 3
processing_timeout_secs = 300

[print]
mode = "$PrintMode"
timeout_secs = 60
dry_run_delay_ms = 0

[ipp]
enabled = true
printer_name = "$PrinterName"
printer_uuid = "$Uuid"
printer_info = "PrintDog Virtual IPP Printer"
printer_make_and_model = "PrintDog IPP Virtual Printer"
uri_path = "$UriPath"
target_printer = "default"
document_formats = ["application/pdf", "image/pwg-raster", "image/jpeg"]

[webhook]
timeout_secs = 10
max_attempts = 3
poll_interval_ms = 1000
batch_size = 16

[security]
require_auth = true
api_token = "$Token"

[maintenance]
enabled = true
retention_days = 30
cleanup_interval_secs = 3600
cleanup_batch_size = 100

[local_file]
enabled = false
allowed_roots = []

[client]
api_url = "$apiUrl"
api_token = "$Token"

[[printers]]
name = "default"
driver = "system"
enabled = true
"@

    Write-Utf8NoBomFile $ConfigPath $config
}

function Install-PrintDogService([string]$ExePath, [string]$ConfigPath) {
    # `printdog service install` opens the SCM, drops any prior PrintDog
    # service, and registers an autostart service (LocalSystem, no Spooler
    # dependency, crash-restart) whose binPath carries the absolute --config.
    $output = Invoke-ExternalCommand $ExePath @("service", "install", "--config", $ConfigPath) "Failed to install the PrintDog service"
    $State.CreatedService = $true
    $text = ($output | Out-String).Trim()
    if ($text) {
        Write-Info $text
    }
}

function Start-PrintDogService([string]$ExePath) {
    # `printdog service start` blocks until the SCM reports Running, which
    # the service only does after the HTTP listener is bound.
    $output = Invoke-ExternalCommand $ExePath @("service", "start") "Failed to start the PrintDog service"
    $State.StartedService = $true
    $text = ($output | Out-String).Trim()
    if ($text) {
        Write-Info $text
    }
}

function Ensure-FirewallRule {
    if ($SkipFirewall) {
        Write-Info "Skipping firewall rule."
        return
    }

    $displayName = "$FirewallRulePrefix $Port"
    if (Test-CommandExists "Get-NetFirewallRule") {
        $matchingRule = Get-NetFirewallRule -DisplayName $displayName -ErrorAction SilentlyContinue
        if ($matchingRule) {
            Write-Info "Firewall rule already exists: $displayName"
            return
        }

        New-NetFirewallRule `
            -DisplayName $displayName `
            -Direction Inbound `
            -Action Allow `
            -Protocol TCP `
            -LocalPort $Port | Out-Null
    } else {
        $existing = netsh advfirewall firewall show rule name="$displayName" 2>&1 | Out-String
        if ($LASTEXITCODE -eq 0 -and $existing -match [regex]::Escape($displayName)) {
            Write-Info "Firewall rule already exists: $displayName"
            return
        }
        Invoke-ExternalCommand "netsh.exe" @(
            "advfirewall", "firewall", "add", "rule",
            "name=$displayName",
            "dir=in",
            "action=allow",
            "protocol=TCP",
            "localport=$Port"
        ) "Failed to create firewall rule"
    }
    $State.CreatedFirewallRuleNames.Add($displayName) | Out-Null
}

function Test-HealthEndpoint([string]$Url) {
    try {
        $request = [System.Net.WebRequest]::Create($Url)
        $request.Proxy = $null
        $request.Timeout = 2000
        $response = $request.GetResponse()
        try {
            $reader = New-Object System.IO.StreamReader($response.GetResponseStream())
            try {
                $body = $reader.ReadToEnd()
            } finally {
                $reader.Dispose()
            }
        } finally {
            $response.Close()
        }
        $health = $body | ConvertFrom-Json
        return $health.status -eq "ok"
    } catch {
        return $false
    }
}

function Wait-Health([int]$TimeoutSeconds = 45) {
    $deadline = (Get-Date).AddSeconds($TimeoutSeconds)
    $url = "http://127.0.0.1:$Port/health"
    while ((Get-Date) -lt $deadline) {
        if (Test-HealthEndpoint $url) {
            return
        }
        Start-Sleep -Milliseconds 500
    }

    throw "PrintDog health check failed: $url`n`nDiagnostics:`n$(Get-StartupDiagnostics)"
}

function Assert-PrintDogExecutableRuns([string]$ExePath) {
    Write-Info "Checking printdog.exe can start."
    try {
        $output = & $ExePath --help 2>&1 | Out-String
        if ($LASTEXITCODE -ne 0) {
            throw "exit=$LASTEXITCODE output=$output"
        }
    } catch {
        throw "printdog.exe failed to run. This often means the binary is blocked or a Windows runtime dependency is missing. Error: $($_.Exception.Message)"
    }
}

function Test-PrintDogForegroundStartup([string]$ExePath, [string]$ConfigPath) {
    if ($SkipStartupCheck) {
        Write-Info "Skipping foreground startup check."
        return
    }

    Write-Step "Verifying PrintDog startup"
    Assert-PrintDogExecutableRuns $ExePath

    $stdoutPath = Join-Path $InstallDir "logs\startup-check.out.log"
    $stderrPath = Join-Path $InstallDir "logs\startup-check.err.log"
    Remove-Item -LiteralPath $stdoutPath -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $stderrPath -Force -ErrorAction SilentlyContinue

    $proc = Start-Process `
        -FilePath $ExePath `
        -ArgumentList @("serve", "--config", $ConfigPath) `
        -WorkingDirectory $InstallDir `
        -RedirectStandardOutput $stdoutPath `
        -RedirectStandardError $stderrPath `
        -WindowStyle Hidden `
        -PassThru

    try {
        $deadline = (Get-Date).AddSeconds(20)
        $url = "http://127.0.0.1:$Port/health"
        while ((Get-Date) -lt $deadline) {
            if ($proc.HasExited) {
                throw "printdog.exe exited during startup check with code $($proc.ExitCode)"
            }
            if (Test-HealthEndpoint $url) {
                Write-Info "Foreground startup check passed."
                return
            }
            Start-Sleep -Milliseconds 500
        }
        throw "foreground startup check timed out: $url"
    } catch {
        $stdout = Get-RecentFileText $stdoutPath 120
        $stderr = Get-RecentFileText $stderrPath 120
        throw "PrintDog foreground startup check failed: $($_.Exception.Message)`nstdout:`n$stdout`nstderr:`n$stderr"
    } finally {
        if ($proc -and -not $proc.HasExited) {
            Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
            try {
                $proc.WaitForExit(5000) | Out-Null
            } catch {
            }
        }
        Start-Sleep -Milliseconds 500
    }
}

function Get-IppCandidateHosts {
    $hosts = New-Object System.Collections.Generic.List[string]
    if ($IppHost.Trim().Length -gt 0) {
        $hosts.Add($IppHost.Trim())
    }

    if (Test-CommandExists "Get-NetIPAddress") {
        Get-NetIPAddress -AddressFamily IPv4 -ErrorAction SilentlyContinue |
            Where-Object {
                $_.IPAddress -ne "127.0.0.1" -and
                $_.IPAddress -notlike "169.254.*"
            } |
            Select-Object -ExpandProperty IPAddress -Unique |
            ForEach-Object { if (-not $hosts.Contains($_)) { $hosts.Add($_) } }
    } else {
        try {
            $adapters = Get-CimInstance Win32_NetworkAdapterConfiguration -ErrorAction Stop
        } catch {
            $adapters = Get-WmiObject Win32_NetworkAdapterConfiguration -ErrorAction SilentlyContinue
        }
        $adapters |
            Where-Object { $_.IPEnabled } |
            ForEach-Object {
                foreach ($address in @($_.IPAddress)) {
                    if ($address -match "^\d+\.\d+\.\d+\.\d+$" -and
                        $address -ne "127.0.0.1" -and
                        $address -notlike "169.254.*" -and
                        -not $hosts.Contains($address)) {
                        $hosts.Add($address)
                    }
                }
            }
    }

    $hostName = [System.Net.Dns]::GetHostName()
    if (-not $hosts.Contains($hostName)) {
        $hosts.Add($hostName)
    }
    if (-not $hosts.Contains("127.0.0.1")) {
        $hosts.Add("127.0.0.1")
    }
    return $hosts
}

function Test-AddPrinterIppUrlSupported {
    $command = Get-Command Add-Printer -ErrorAction SilentlyContinue
    return $command -and $command.Parameters.ContainsKey("IppURL")
}

function Test-AddPrinterConnectionNameSupported {
    $command = Get-Command Add-Printer -ErrorAction SilentlyContinue
    return $command -and $command.Parameters.ContainsKey("ConnectionName")
}

function Test-AddPrinterPortNameSupported {
    $command = Get-Command Add-Printer -ErrorAction SilentlyContinue
    return $command -and
        $command.Parameters.ContainsKey("Name") -and
        $command.Parameters.ContainsKey("DriverName") -and
        $command.Parameters.ContainsKey("PortName")
}

function Get-WindowsPrinterByName([string]$Name) {
    if (Test-CommandExists "Get-Printer") {
        return Get-Printer -Name $Name -ErrorAction SilentlyContinue
    }

    try {
        return Get-CimInstance Win32_Printer -ErrorAction Stop | Where-Object { $_.Name -eq $Name } | Select-Object -First 1
    } catch {
        return Get-WmiObject Win32_Printer -ErrorAction SilentlyContinue | Where-Object { $_.Name -eq $Name } | Select-Object -First 1
    }
}

function Get-PrinterDriverProperty([object]$Printer, [string]$PropertyName) {
    if ($Printer -and ($Printer.PSObject.Properties.Name -contains $PropertyName)) {
        return $Printer.$PropertyName
    }
    return ""
}

function Wait-WindowsPrinterByName([string]$Name, [int]$TimeoutSeconds) {
    $deadline = (Get-Date).AddSeconds($TimeoutSeconds)
    while ((Get-Date) -lt $deadline) {
        $printer = Get-WindowsPrinterByName $Name
        if ($printer) {
            return $printer
        }
        Start-Sleep -Milliseconds 500
    }
    return $null
}

function Remove-WindowsPrinterByName([string]$Name) {
    if (Test-CommandExists "Remove-Printer") {
        Remove-Printer -Name $Name -ErrorAction SilentlyContinue
        return
    }

    $argument = @(
        "printui.dll,PrintUIEntry",
        "/dl",
        "/n", (Escape-PrintUiArgument $Name),
        "/q"
    ) -join " "
    $proc = Start-Process -FilePath "rundll32.exe" -ArgumentList $argument -Wait -PassThru -WindowStyle Hidden
    if ($proc.ExitCode -ne 0) {
        throw "printui.dll printer removal exited with code $($proc.ExitCode)"
    }
}

function Get-WindowsPrinterPortByName([string]$Name) {
    if (Get-Command Get-PrinterPort -ErrorAction SilentlyContinue) {
        return Get-PrinterPort -Name $Name -ErrorAction SilentlyContinue
    }
    return $null
}

function Remove-WindowsPrinterPortByName([string]$Name) {
    if (Get-Command Remove-PrinterPort -ErrorAction SilentlyContinue) {
        Remove-PrinterPort -Name $Name -ErrorAction SilentlyContinue
    }
}

function Get-IppClassDriverName {
    if (Test-CommandExists "Get-PrinterDriver") {
        $driver = Get-PrinterDriver -Name "Microsoft IPP Class Driver" -ErrorAction SilentlyContinue
        if ($driver) {
            return "Microsoft IPP Class Driver"
        }
    }

    if (Test-CommandExists "Add-PrinterDriver") {
        try {
            Add-PrinterDriver -Name "Microsoft IPP Class Driver" -ErrorAction Stop
            return "Microsoft IPP Class Driver"
        } catch {
            Write-Info "Could not pre-load Microsoft IPP Class Driver: $($_.Exception.Message)"
        }
    }

    return "Microsoft IPP Class Driver"
}

function Escape-PrintUiArgument([string]$Value) {
    if ($Value.Contains('"')) {
        throw "printui.dll arguments cannot contain double quotes: $Value"
    }
    return '"' + $Value + '"'
}

function Add-PrinterUsingIppUrl([string]$Url) {
    Add-Printer -IppURL $Url -ErrorAction Stop
}

function Add-PrinterUsingConnectionName([string]$Url) {
    Add-Printer -ConnectionName $Url -ErrorAction Stop
}

function Add-PrinterUsingInternetPort([string]$Url) {
    if (-not $Url.StartsWith("http://", [System.StringComparison]::OrdinalIgnoreCase)) {
        throw "Internet Port fallback requires an http:// URL."
    }

    $port = Get-WindowsPrinterPortByName $Url
    if (-not $port) {
        try {
            Add-Printer -ConnectionName $Url -ErrorAction Stop
        } catch {
            Write-Info "ConnectionName probe returned an error while creating Internet Port: $($_.Exception.Message)"
        }

        $deadline = (Get-Date).AddSeconds(5)
        while ((Get-Date) -lt $deadline -and -not $port) {
            $port = Get-WindowsPrinterPortByName $Url
            if (-not $port) {
                Start-Sleep -Milliseconds 500
            }
        }

        if ($port) {
            $State.CreatedPrinterPortNames.Add($Url) | Out-Null
        }
    }

    if (-not $port) {
        throw "Internet Port was not created for $Url"
    }

    Add-Printer `
        -Name $PrinterName `
        -DriverName (Get-IppClassDriverName) `
        -PortName $Url `
        -ErrorAction Stop
}

function Add-PrinterUsingPrintUiClassDriver([string]$Url) {
    $inf = Join-Path $env:WINDIR "inf\ntprint.inf"
    $driverName = Get-IppClassDriverName
    $argument = @(
        "printui.dll,PrintUIEntry",
        "/if",
        "/b", (Escape-PrintUiArgument $PrinterName),
        "/f", (Escape-PrintUiArgument $inf),
        "/r", (Escape-PrintUiArgument $Url),
        "/m", (Escape-PrintUiArgument $driverName),
        "/q",
        "/z",
        "/u"
    ) -join " "

    Write-Info "Using printui.dll fallback for IPP printer install."
    $proc = Start-Process -FilePath "rundll32.exe" -ArgumentList $argument -Wait -PassThru -WindowStyle Hidden
    if ($proc.ExitCode -ne 0) {
        throw "printui.dll exited with code $($proc.ExitCode)"
    }
}

function Add-PrinterUsingPrintUiConnection([string]$Url) {
    $argument = @(
        "printui.dll,PrintUIEntry",
        "/in",
        "/n", (Escape-PrintUiArgument $Url),
        "/q"
    ) -join " "

    Write-Info "Using printui.dll connection fallback for IPP printer install."
    $proc = Start-Process -FilePath "rundll32.exe" -ArgumentList $argument -Wait -PassThru -WindowStyle Hidden
    if ($proc.ExitCode -ne 0) {
        throw "printui.dll connection install exited with code $($proc.ExitCode)"
    }
}

function Add-PrintDogPrinter {
    if ($SkipPrinter) {
        Write-Info "Skipping Windows printer creation."
        return
    }

    $existing = Get-WindowsPrinterByName $PrinterName
    if ($existing -and -not $ReinstallPrinter) {
        Write-Info "Printer already exists: $PrinterName"
        return
    }
    if ($existing -and $ReinstallPrinter) {
        Remove-WindowsPrinterByName $PrinterName
        $State.RemovedExistingPrinter = $true
        Start-Sleep -Seconds 2
    }

    $urls = New-Object System.Collections.Generic.List[string]
    foreach ($hostValue in Get-IppCandidateHosts) {
        if ($Port -eq 631) {
            $urls.Add("ipp://$hostValue$UriPath")
        }
        $urls.Add("ipp://$hostValue`:$Port$UriPath")
        $urls.Add("http://$hostValue`:$Port$UriPath")
    }

    $errors = New-Object System.Collections.Generic.List[string]
    $supportsIppUrl = Test-AddPrinterIppUrlSupported
    $supportsConnectionName = Test-AddPrinterConnectionNameSupported
    $supportsPortName = Test-AddPrinterPortNameSupported
    foreach ($url in $urls) {
        $methods = New-Object System.Collections.Generic.List[string]
        if ($PrinterInstallMethod -eq "auto") {
            if ($supportsIppUrl) {
                $methods.Add("AddPrinterIppUrl")
            }
            if ($supportsConnectionName -and $supportsPortName) {
                $methods.Add("InternetPort")
            }
            $methods.Add("PrintUiClassDriver")
        } elseif ($PrinterInstallMethod -eq "ipp-url") {
            $methods.Add("AddPrinterIppUrl")
        } elseif ($PrinterInstallMethod -eq "internet-port") {
            $methods.Add("InternetPort")
        } elseif ($PrinterInstallMethod -eq "printui-class") {
            $methods.Add("PrintUiClassDriver")
        } elseif ($PrinterInstallMethod -eq "connection-name") {
            $methods.Add("AddPrinterConnectionName")
        } elseif ($PrinterInstallMethod -eq "printui-connection") {
            $methods.Add("PrintUiConnection")
        }

        foreach ($method in $methods) {
            try {
                if ($method -eq "AddPrinterIppUrl") {
                    Write-Info "Trying Add-Printer -IppURL $url"
                    Add-PrinterUsingIppUrl $url
                } elseif ($method -eq "InternetPort") {
                    Write-Info "Trying Internet Port install $url"
                    Add-PrinterUsingInternetPort $url
                } elseif ($method -eq "PrintUiClassDriver") {
                    Write-Info "Trying printui.dll IPP class driver install $url"
                    Add-PrinterUsingPrintUiClassDriver $url
                } elseif ($method -eq "AddPrinterConnectionName") {
                    Write-Info "Trying Add-Printer -ConnectionName $url"
                    Add-PrinterUsingConnectionName $url
                } else {
                    Write-Info "Trying printui.dll connection install $url"
                    Add-PrinterUsingPrintUiConnection $url
                }

                $printer = Wait-WindowsPrinterByName $PrinterName 15
                if ($printer) {
                    $State.AddedPrinter = $true
                    $driver = Get-PrinterDriverProperty $printer "DriverName"
                    $portName = Get-PrinterDriverProperty $printer "PortName"
                    Write-Info "Printer ready: $($printer.Name), driver=$driver, port=$portName"
                    return
                }
                $errors.Add("$method $url :: command returned but printer '$PrinterName' was not visible")
            } catch {
                $errors.Add("$method $url :: $($_.Exception.Message)")
            }
        }
    }

    throw "Failed to add Windows IPP printer. Attempts:`n$($errors -join "`n")"
}

function Write-InstallInfo([string]$Path) {
    $installedAt = (Get-Date).ToString("o")
    $json = @"
{
  "install_dir": "$($InstallDir.Replace("\", "\\"))",
  "printer_name": "$($PrinterName.Replace("\", "\\").Replace('"', '\"'))",
  "port": $Port,
  "health_url": "http://127.0.0.1:$Port/health",
  "ipp_path": "$UriPath",
  "service_name": "$ServiceName",
  "installed_at": "$installedAt"
}
"@
    Write-Utf8NoBomFile $Path $json
}

function Invoke-Rollback {
    if (-not $InstallStarted) {
        return
    }

    Write-Step "Rolling back failed installation"
    try {
        if ($State.AddedPrinter) {
            Remove-WindowsPrinterByName $PrinterName
            Write-Info "Removed printer created by installer."
        }
    } catch {
        Write-Info "Printer rollback failed: $($_.Exception.Message)"
    }

    try {
        if ($State.CreatedService) {
            $rollbackExe = Join-Path $InstallDir "printdog.exe"
            if (Test-Path $rollbackExe) {
                & $rollbackExe service uninstall 2>&1 | Out-Null
            } else {
                & sc.exe stop $ServiceName > $null 2>&1
                & sc.exe delete $ServiceName > $null 2>&1
            }
            Write-Info "Removed PrintDog service created by installer."
        }
        if ($State.LegacyTaskXml) {
            Restore-LegacyTask $State.LegacyTaskXml
            Write-Info "Restored the previous '$LegacyTaskName' scheduled task."
        }
    } catch {
        Write-Info "Service rollback failed: $($_.Exception.Message)"
    }

    foreach ($ruleName in $State.CreatedFirewallRuleNames) {
        try {
            if (Test-CommandExists "Remove-NetFirewallRule") {
                Remove-NetFirewallRule -DisplayName $ruleName -ErrorAction SilentlyContinue
            } else {
                & netsh.exe advfirewall firewall delete rule name="$ruleName" > $null 2>&1
            }
            Write-Info "Removed firewall rule: $ruleName"
        } catch {
            Write-Info "Firewall rollback failed for ${ruleName}: $($_.Exception.Message)"
        }
    }

    foreach ($portName in $State.CreatedPrinterPortNames) {
        try {
            Remove-WindowsPrinterPortByName $portName
            Start-Sleep -Seconds 1
            if (Get-WindowsPrinterPortByName $portName) {
                Write-Info "Printer port remains after rollback attempt: $portName"
            } else {
                Write-Info "Removed printer port: $portName"
            }
        } catch {
            Write-Info "Printer port rollback failed for ${portName}: $($_.Exception.Message)"
        }
    }

    try {
        Restore-FileBackup $State.ExeBackup (Join-Path $InstallDir "printdog.exe")
        Restore-FileBackup $State.ConfigBackup (Join-Path $InstallDir "printdog.toml")
    } catch {
        Write-Info "File rollback failed: $($_.Exception.Message)"
    }
}

Restart-ElevatedIfNeeded

try {
    Start-InstallLog

    if (-not (Test-IsAdmin)) {
        throw "Administrator privileges are required."
    }

    $sourceExe = Join-Path $PackageRoot "printdog.exe"
    if (-not (Test-Path $sourceExe)) {
        throw "Package is missing printdog.exe: $sourceExe"
    }

    if ($ApiToken.Trim().Length -eq 0) {
        $ApiToken = New-SecretToken
    }
    if ($PrinterUuid.Trim().Length -eq 0) {
        $PrinterUuid = "urn:uuid:$([guid]::NewGuid().ToString())"
    }

    $configPath = Join-Path $InstallDir "printdog.toml"
    $installExe = Join-Path $InstallDir "printdog.exe"
    $backupDir = Join-Path $InstallDir "backups"

    if ((Test-Path $configPath) -and -not $ForceConfig) {
        Apply-ExistingConfigValues $configPath
    }

    Assert-Preflight

    Write-Step "Preparing install directory"
    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    New-Item -ItemType Directory -Force -Path (Join-Path $InstallDir "data") | Out-Null
    New-Item -ItemType Directory -Force -Path (Join-Path $InstallDir "files") | Out-Null
    New-Item -ItemType Directory -Force -Path (Join-Path $InstallDir "logs") | Out-Null

    $InstallStarted = $true

    Write-Step "Stopping existing PrintDog instance"
    Stop-ExistingPrintDog
    Test-PortAvailable $Port

    Write-Step "Backing up existing files"
    $State.ExeBackup = Backup-FileIfExists $installExe $backupDir
    $State.ConfigBackup = Backup-FileIfExists $configPath $backupDir

    Write-Step "Installing binary"
    Copy-Item -LiteralPath $sourceExe -Destination $installExe -Force

    Write-Step "Writing configuration"
    if ((Test-Path $configPath) -and -not $ForceConfig) {
        Write-Info "Keeping existing config: $configPath"
        Apply-ExistingConfigValues $configPath
    } else {
        Write-PrintDogConfig $configPath $ApiToken $PrinterUuid
        $State.CreatedConfig = $true
    }

    Test-PrintDogForegroundStartup $installExe $configPath

    Write-Step "Installing Windows service"
    Remove-LegacyTaskForMigration
    Install-PrintDogService $installExe $configPath

    Write-Step "Configuring firewall"
    Ensure-FirewallRule

    Write-Step "Starting PrintDog"
    Start-PrintDogService $installExe
    Wait-Health
    Write-Info "Health check passed."

    Write-Step "Adding Windows IPP printer"
    try {
        Add-PrintDogPrinter
    } catch {
        if ($KeepServiceOnPrinterFailure) {
            Write-Info "Printer install failed but service will be kept because -KeepServiceOnPrinterFailure was set."
            Write-Info $_.Exception.Message
        } else {
            throw
        }
    }

    Write-Step "Writing install info"
    Write-InstallInfo (Join-Path $InstallDir "install-info.json")

    Write-Step "Install complete"
    Write-Host "InstallDir: $InstallDir"
    Write-Host "Config:     $configPath"
    Write-Host "Logs:       $(Join-Path $InstallDir "logs")\printdog.log.<date>"
    Write-Host "Health:     http://127.0.0.1:$Port/health"
    Write-Host "Admin:      http://127.0.0.1:$Port/admin/"
    Write-Host "Printer:    $PrinterName"
    Open-AdminPage
    Write-Host ""
    Write-Host "Run a print test:"
    Write-Host "  powershell -ExecutionPolicy Bypass -File `"$PackageRoot\print-test.ps1`" -PrinterName `"$PrinterName`" -InstallDir `"$InstallDir`""
    exit 0
} catch {
    Write-Host ""
    Write-Host "INSTALL FAILED: $($_.Exception.Message)" -ForegroundColor Red
    Invoke-Rollback
    exit 1
} finally {
    if ($TranscriptStarted) {
        Stop-Transcript | Out-Null
    }
}
