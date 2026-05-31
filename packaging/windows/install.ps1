<#
.SYNOPSIS
Install PrintDog on Windows through the v4 driver path.

.DESCRIPTION
This is the product-facing Windows installer entry point. The old IPP
network-printer branch has been removed; Windows system printing now uses the
PrintDog v4 driver, which writes to the daemon over the local named pipe.

The heavy driver work still lives in scripts\v4_dev_install.ps1 so release and
repo installs share one implementation.
#>
param(
    [string]$InstallDir = "C:\printdog",
    [string]$PrinterName = "PrintDog V4",
    [string]$DriverName = "PrintDog Virtual Printer",
    [string]$PortName = "PRINTDOGV4PORT",
    [int]$Port = 631,
    [ValidateSet("dry-run", "system")]
    [string]$PrintMode = "dry-run",
    [string]$ApiToken = "",
    [string]$Configuration = "release",
    [switch]$SkipBuild,
    [switch]$SkipTestSigning,
    [switch]$SkipDaemonAutoStart,
    [switch]$ForceConfig,
    [switch]$PreSigned,
    [switch]$NoOpenAdmin,
    [switch]$NoSelfElevate,

    # Legacy IPP installer compatibility. These options are accepted so old
    # automation gets a clear migration warning instead of an argument parse
    # failure, but they no longer affect installation.
    [string]$IppHost = "",
    [string]$PrinterUuid = "",
    [switch]$ReinstallPrinter,
    [switch]$SkipPrinter,
    [switch]$SkipFirewall,
    [switch]$SkipWindowsFeature,
    [switch]$KeepServiceOnPrinterFailure,
    [switch]$SkipStartupCheck,
    [ValidateSet("auto", "ipp-url", "internet-port", "printui-class", "connection-name", "printui-connection")]
    [string]$PrinterInstallMethod = "auto"
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$ScriptPath = $MyInvocation.MyCommand.Path
$PackageRoot = Split-Path -Parent $ScriptPath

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

function Resolve-V4Installer {
    $candidates = @(
        (Join-Path $PackageRoot "scripts\v4_dev_install.ps1"),
        (Join-Path $PackageRoot "..\..\scripts\v4_dev_install.ps1"),
        (Join-Path $PackageRoot "..\scripts\v4_dev_install.ps1")
    )

    foreach ($candidate in $candidates) {
        if (Test-Path $candidate) {
            return (Resolve-Path $candidate).Path
        }
    }

    throw "Could not find scripts\v4_dev_install.ps1 next to the package or in the repo layout."
}

function Add-Arg([System.Collections.Generic.List[string]]$Args, [string]$Name, [object]$Value) {
    if ($null -eq $Value) { return }
    $Args.Add("-$Name")
    $Args.Add([string]$Value)
}

function Add-SwitchArg([System.Collections.Generic.List[string]]$Args, [string]$Name, [bool]$Enabled) {
    if ($Enabled) {
        $Args.Add("-$Name")
    }
}

function Get-PowerShellHost {
    $pwsh = Get-Command pwsh -ErrorAction SilentlyContinue
    if ($pwsh) { return $pwsh.Source }
    return "powershell.exe"
}

function Warn-LegacyOptions {
    $legacy = New-Object System.Collections.Generic.List[string]
    foreach ($name in @(
        "IppHost",
        "PrinterUuid",
        "ReinstallPrinter",
        "SkipPrinter",
        "SkipFirewall",
        "SkipWindowsFeature",
        "KeepServiceOnPrinterFailure",
        "SkipStartupCheck",
        "PrinterInstallMethod"
    )) {
        if ($PSBoundParameters.ContainsKey($name)) {
            $legacy.Add("-$name") | Out-Null
        }
    }

    if ($legacy.Count -gt 0) {
        Write-Warning "Ignored legacy IPP installer options: $($legacy -join ', '). PrintDog now installs a v4 driver printer instead of an IPP network printer."
    }
    if ($SkipPrinter) {
        Write-Warning "-SkipPrinter is no longer a daemon-only shortcut. For daemon-only installs, use printdog.exe service install directly."
    }
}

Restart-ElevatedIfNeeded
Warn-LegacyOptions

$installer = Resolve-V4Installer
$ps = Get-PowerShellHost
$v4Args = New-Object System.Collections.Generic.List[string]
$v4Args.Add("-NoProfile")
$v4Args.Add("-ExecutionPolicy")
$v4Args.Add("Bypass")
$v4Args.Add("-File")
$v4Args.Add($installer)

Add-Arg $v4Args "InstallDir" $InstallDir
Add-Arg $v4Args "PrinterName" $PrinterName
Add-Arg $v4Args "DriverName" $DriverName
Add-Arg $v4Args "PortName" $PortName
Add-Arg $v4Args "Port" $Port
Add-Arg $v4Args "PrintMode" $PrintMode
if (-not [string]::IsNullOrWhiteSpace($ApiToken)) {
    Add-Arg $v4Args "ApiToken" $ApiToken
}
Add-Arg $v4Args "Configuration" $Configuration
Add-SwitchArg $v4Args "SkipBuild" $SkipBuild.IsPresent
Add-SwitchArg $v4Args "SkipTestSigning" $SkipTestSigning.IsPresent
Add-SwitchArg $v4Args "SkipDaemonAutoStart" $SkipDaemonAutoStart.IsPresent
Add-SwitchArg $v4Args "ForceConfig" $ForceConfig.IsPresent
Add-SwitchArg $v4Args "PreSigned" $PreSigned.IsPresent
Add-SwitchArg $v4Args "NoOpenAdmin" $NoOpenAdmin.IsPresent

Write-Host "==> Installing PrintDog v4 driver path"
Write-Host "    Installer: $installer"
Write-Host "    Printer:   $PrinterName"
Write-Host "    Driver:    $DriverName"
Write-Host "    Pipe:      \\.\pipe\printdog\spool\v1"
Write-Host ""

& $ps @v4Args
if ($LASTEXITCODE -ne 0) {
    exit $LASTEXITCODE
}
