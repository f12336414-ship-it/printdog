<#
.SYNOPSIS
Builds an isolated v4 driver demo that puts Microsoft's PDFRenderFilter.dll
in front of printdog_filter.dll.

.DESCRIPTION
This is a feasibility spike, not the production package. It stages a separate
driver named "PrintDog PDFRender Demo Driver" under target\experiments, signs
it, and optionally installs a separate printer queue named
"PrintDog PDFRender Demo".

Success signal:
  - A print to the demo queue reaches printdog_filter.dll as bytes beginning
    with %PDF-
  - filter logs show backend_name=pdf-passthrough

The demo relies on Windows' in-box PDFRenderFilter.dll. It does not copy or
redistribute that Microsoft binary.
#>
param(
    [string]$Configuration = "release",
    [string]$PrinterName = "PrintDog PDFRender Demo",
    [string]$DriverName = "PrintDog PDFRender Demo Driver",
    [string]$PortName = "",
    [switch]$SkipBuild,
    [switch]$Install,
    [switch]$PrintSmokeText
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$Repo = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$ExperimentRoot = Join-Path $Repo "target\experiments\ms-pdf-render-filter-demo"
$Stage = Join-Path $ExperimentRoot "stage"
if ([string]::IsNullOrWhiteSpace($PortName)) {
    $PortName = Join-Path $ExperimentRoot "port-output.pdf"
}
$DriverGuid = "{C7A3E0C8-68F4-49D2-9E7F-74DE4F67A217}"
$FilterGuid = "{B9B9C5D3-7E2A-4F1D-8C6B-2A1D8E3F4C5B}"
$PdfRenderGuid = "{CD087E95-A362-4A50-B233-20DC89DED268}"
$CatName = "PrintDogPdfRenderDemo.cat"

function Assert-Admin {
    $current = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = [Security.Principal.WindowsPrincipal]::new($current)
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw "Run elevated when using -Install or -PrintSmokeText."
    }
}

function Find-Tool([string]$Name) {
    $cmd = Get-Command $Name -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }

    $kit = "C:\Program Files (x86)\Windows Kits\10\bin"
    if (Test-Path $kit) {
        $hits = @(Get-ChildItem $kit -Recurse -Filter "$Name.exe" -ErrorAction SilentlyContinue)
        $hit = $hits |
            Where-Object { $_.FullName -match "\\x64\\" } |
            Sort-Object FullName -Descending |
            Select-Object -First 1
        if ($hit) { return $hit.FullName }

        $hit = $hits | Sort-Object FullName -Descending | Select-Object -First 1
        if ($hit) { return $hit.FullName }
    }
    throw "Required tool not found: $Name"
}

function New-DriverVerLine {
    $now = Get-Date
    $utc = (Get-Date).ToUniversalTime()
    $date = $utc.ToString("MM/dd/yyyy", [Globalization.CultureInfo]::InvariantCulture)
    $ver = "1.{0}.{1}.{2}" -f $now.ToString("yy"), $now.ToString("MMdd"), $now.ToString("HHmm")
    return "DriverVer   = $date,$ver"
}

function Get-OrCreate-TestCert {
    $subject = "CN=PrintDog Test Signing Cert"
    $cert = Get-ChildItem Cert:\CurrentUser\My |
        Where-Object { $_.Subject -eq $subject } |
        Sort-Object NotAfter -Descending |
        Select-Object -First 1
    if ($cert) { return $cert }

    return New-SelfSignedCertificate `
        -Subject $subject `
        -CertStoreLocation "Cert:\CurrentUser\My" `
        -Type CodeSigningCert `
        -KeyUsage DigitalSignature `
        -NotAfter (Get-Date).AddYears(2)
}

function Add-CertToMachineStore([string]$StoreName, $Cert) {
    $store = [Security.Cryptography.X509Certificates.X509Store]::new(
        $StoreName,
        [Security.Cryptography.X509Certificates.StoreLocation]::LocalMachine
    )
    $store.Open([Security.Cryptography.X509Certificates.OpenFlags]::ReadWrite)
    try {
        $exists = $store.Certificates | Where-Object { $_.Thumbprint -eq $Cert.Thumbprint }
        if (-not $exists) {
            $store.Add($Cert)
        }
    } finally {
        $store.Close()
    }
}

function Invoke-CodeSign([string]$Label, [string]$Path, [string]$SignTool, $Cert) {
    Write-Host "==> Signing $Label"
    & $SignTool sign /sha1 $Cert.Thumbprint /fd SHA256 /td SHA256 /tr "http://timestamp.digicert.com" $Path
    if ($LASTEXITCODE -eq 0) { return }

    Write-Warning "$Label timestamp signing failed; retrying without timestamp."
    & $SignTool sign /sha1 $Cert.Thumbprint /fd SHA256 $Path
    if ($LASTEXITCODE -ne 0) { throw "signtool failed for $Label" }
}

function Write-Utf8NoBom([string]$Path, [string]$Text) {
    $utf8 = [Text.UTF8Encoding]::new($false)
    [IO.File]::WriteAllText($Path, (($Text -replace "`r`n", "`n") -replace "`n", "`r`n"), $utf8)
}

if ($Install -or $PrintSmokeText) {
    Assert-Admin
}

Write-Host "==> Building Microsoft PDFRenderFilter demo package"
Write-Host "    Repo:  $Repo"
Write-Host "    Stage: $Stage"

if (-not $SkipBuild) {
    Write-Host "==> cargo build --$Configuration -p printdog-filter"
    if ($Configuration -eq "release") {
        cargo build --release -p printdog-filter
    } else {
        cargo build -p printdog-filter
    }
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
}

$SignTool = Find-Tool "signtool"
$Inf2Cat = Find-Tool "inf2cat"
$BuildOut = Join-Path $Repo "target\$Configuration"
$FilterDll = Join-Path $BuildOut "printdog_filter.dll"
$PdfiumDll = Join-Path $BuildOut "pdfium.dll"
if (-not (Test-Path $FilterDll)) { throw "Missing $FilterDll" }
if (-not (Test-Path $PdfiumDll)) { throw "Missing $PdfiumDll" }

if (Test-Path $Stage) {
    Remove-Item -LiteralPath $Stage -Recurse -Force
}
New-Item -ItemType Directory -Force -Path $Stage | Out-Null
Copy-Item -LiteralPath $FilterDll -Destination (Join-Path $Stage "printdog_filter.dll") -Force
Copy-Item -LiteralPath $PdfiumDll -Destination (Join-Path $Stage "pdfium.dll") -Force
Copy-Item -LiteralPath (Join-Path $Repo "driver\inf\PrintDog-PDC.xml") -Destination (Join-Path $Stage "PrintDog-PDC.xml") -Force

$driverVer = New-DriverVerLine
$inf = @"
; Isolated feasibility package for chaining Microsoft PDFRenderFilter.dll
; before printdog_filter.dll. Do not ship this INF as production.

[Version]
Signature   = "`$Windows NT`$"
Class       = Printer
ClassGuid   = {4D36E979-E325-11CE-BFC1-08002BE10318}
ClassVer    = 4.0
Provider    = %ProviderName%
CatalogFile = $CatName
$driverVer

[Manufacturer]
%ManufacturerName% = PrintDog,NTamd64.10.0

[PrintDog.NTamd64.10.0]
%PrintDog.DeviceName% = PrintDog_Inst, $DriverGuid

[PrintDog_Inst]
CopyFiles = PrintDog.CopyFiles

[PrintDog.CopyFiles]
printdog_filter.dll
pdfium.dll
PrintDog-PDC.xml
PrintDog-manifest.ini
PrintDog-pipelineconfig.xml

[DestinationDirs]
DefaultDestDir = 66000

[SourceDisksNames]
1 = %DiskName%,,,

[SourceDisksFiles]
printdog_filter.dll          = 1
pdfium.dll                   = 1
PrintDog-PDC.xml             = 1
PrintDog-manifest.ini        = 1
PrintDog-pipelineconfig.xml  = 1

[ControlFlags]
AlwaysExcludeFromSelect = *

[Strings]
ProviderName         = "PrintDog"
ManufacturerName     = "PrintDog"
PrintDog.DeviceName  = "$DriverName"
DiskName             = "PrintDog PDFRender Demo Package"
"@

$manifest = @"
[DriverConfig]
DataFile=PrintDog-PDC.xml
DataFileType=application/vnd.ms-PrintDeviceCapabilities+xml
RequiredFiles=PDFRenderFilter.dll
PrinterDriverID=$DriverGuid
Flags=NotShareable
DriverCategory=PrintFax.Printer.Virtual

[DriverRender]
OutputFormat=application/pdf
XpsFormat=OpenXPS
"@

$pipeline = @"
<Filters>
  <Filter dll="PDFRenderFilter.dll" clsid="$PdfRenderGuid" name="Microsoft XPS to PDF">
    <Input guid="{b8cf8530-5562-47c4-ab67-b1f69ecf961e}" comment="IID_IXpsDocumentProvider" />
    <Output guid="{65bb7f1b-371e-4571-8ac7-912f510c1a38}" comment="IID_IPrintWriteStream" />
  </Filter>
  <Filter dll="printdog_filter.dll" clsid="$FilterGuid" name="PrintDog PDF Capture Filter">
    <Input guid="{4d47a67c-66cc-4430-850e-daf466fe5bc4}" comment="IID_IPrintReadStream" />
    <Output guid="{65bb7f1b-371e-4571-8ac7-912f510c1a38}" comment="IID_IPrintWriteStream" />
  </Filter>
  <FilterServiceProvider dll="XpsRasterService.dll" />
</Filters>
"@

$infPath = Join-Path $Stage "PrintDogPdfRenderDemo.inf"
Write-Utf8NoBom $infPath $inf
Write-Utf8NoBom (Join-Path $Stage "PrintDog-manifest.ini") $manifest
Write-Utf8NoBom (Join-Path $Stage "PrintDog-pipelineconfig.xml") $pipeline

$cert = Get-OrCreate-TestCert
Invoke-CodeSign "printdog_filter.dll" (Join-Path $Stage "printdog_filter.dll") $SignTool $cert

Write-Host "==> inf2cat"
& $Inf2Cat /driver:$Stage /os:10_X64,Server10_X64
if ($LASTEXITCODE -ne 0) { throw "inf2cat failed" }
$catPath = Join-Path $Stage $CatName
if (-not (Test-Path $catPath)) { throw "Expected catalog was not generated: $catPath" }
Invoke-CodeSign $CatName $catPath $SignTool $cert

Write-Host "==> Demo package staged successfully"
Write-Host "    INF: $infPath"
Write-Host "    CAT: $catPath"

if ($Install) {
    Write-Host "==> Trusting test certificate in LocalMachine stores"
    Add-CertToMachineStore "Root" $cert
    Add-CertToMachineStore "TrustedPublisher" $cert

    $existingPrinter = Get-Printer -Name $PrinterName -ErrorAction SilentlyContinue
    if ($existingPrinter) {
        Write-Host "==> Removing existing demo printer $PrinterName"
        Remove-Printer -Name $PrinterName
    }

    $existingDriver = Get-PrinterDriver -Name $DriverName -ErrorAction SilentlyContinue
    if ($existingDriver) {
        Write-Host "==> Removing existing demo driver $DriverName"
        Remove-PrinterDriver -Name $DriverName -ErrorAction SilentlyContinue
    }

    if (-not (Get-PrinterPort -Name $PortName -ErrorAction SilentlyContinue)) {
        Write-Host "==> Add-PrinterPort $PortName"
        Add-PrinterPort -Name $PortName
    }

    Write-Host "==> pnputil /add-driver $infPath /install"
    $pnpOutput = & pnputil.exe /add-driver $infPath /install 2>&1
    $pnpOutput | Out-Host
    if ($LASTEXITCODE -ne 0 -and $LASTEXITCODE -ne 3010) {
        throw "pnputil failed with exit code $LASTEXITCODE"
    }

    Write-Host "==> Add-PrinterDriver $DriverName"
    Add-PrinterDriver -Name $DriverName -ErrorAction Stop

    Write-Host "==> Add-Printer $PrinterName"
    Add-Printer -Name $PrinterName -DriverName $DriverName -PortName $PortName
    Write-Host "==> Installed demo printer: $PrinterName"
}

if ($PrintSmokeText) {
    if (-not (Get-Printer -Name $PrinterName -ErrorAction SilentlyContinue)) {
        throw "Printer not installed: $PrinterName"
    }
    Write-Host "==> Sending smoke text through $PrinterName"
    "PrintDog PDFRender demo smoke $(Get-Date -Format o)" | Out-Printer -Name $PrinterName
}
