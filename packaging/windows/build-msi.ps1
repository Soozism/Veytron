<#
.SYNOPSIS
  Builds the Veytron MSI (WiX v4/v5). Signing is optional and requires
  a code-signing certificate owned by the release owner.

.DESCRIPTION
  Steps:
    1. cargo build --release --locked (unless -SkipBuild).
    2. If -CertThumbprint is given, sign veytron.exe with signtool
       (SHA-256, RFC 3161 timestamp) BEFORE packaging, so the binary
       inside the MSI is signed.
    3. wix build packaging/windows/veytron.wxs -> dist/veytron-<version>-x64.msi
    4. If -CertThumbprint is given, sign the MSI and verify both
       signatures with signtool verify /pa.
    5. Print SHA-256 of the MSI for the release page / update metadata.

  Without -CertThumbprint the output is UNSIGNED. The script says so
  loudly; an unsigned MSI must not be published as a signed release.
  No certificate is bundled with this repository and none is claimed.

.EXAMPLE
  pwsh packaging/windows/build-msi.ps1 -Version 0.1.0
  pwsh packaging/windows/build-msi.ps1 -Version 0.1.0 -CertThumbprint <thumbprint>
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$Version,
    [string]$CertThumbprint = "",
    [string]$TimestampUrl = "http://timestamp.digicert.com",
    [switch]$SkipBuild
)

$ErrorActionPreference = "Stop"
$repoRoot = Resolve-Path (Join-Path $PSScriptRoot "..\..")
$binary = Join-Path $repoRoot "target\release\veytron.exe"
$dist = Join-Path $repoRoot "dist"
$msi = Join-Path $dist "veytron-$Version-x64.msi"

if (-not $SkipBuild) {
    Push-Location $repoRoot
    try { cargo build --release --locked -p veytron-cli } finally { Pop-Location }
}
if (-not (Test-Path $binary)) { throw "binary not found: $binary" }

function Sign-File([string]$Path) {
    signtool sign /sha1 $CertThumbprint /fd SHA256 /tr $TimestampUrl /td SHA256 $Path
    if ($LASTEXITCODE -ne 0) { throw "signtool sign failed for $Path" }
    signtool verify /pa /v $Path
    if ($LASTEXITCODE -ne 0) { throw "signtool verify failed for $Path" }
}

if ($CertThumbprint) {
    Sign-File $binary
} else {
    Write-Warning "No -CertThumbprint given: building an UNSIGNED MSI. Do not publish it as a signed release."
}

New-Item -ItemType Directory -Force $dist | Out-Null
wix build (Join-Path $PSScriptRoot "veytron.wxs") `
    -d "ProductVersion=$Version" `
    -d "BinaryPath=$binary" `
    -arch x64 `
    -out $msi
if ($LASTEXITCODE -ne 0) { throw "wix build failed" }

if ($CertThumbprint) { Sign-File $msi }

$hash = (Get-FileHash $msi -Algorithm SHA256).Hash.ToLower()
Write-Host "MSI: $msi"
Write-Host "SHA256: $hash"
if (-not $CertThumbprint) { Write-Warning "This MSI is UNSIGNED." }
