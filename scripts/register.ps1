param(
    [ValidateSet("debug", "release")]
    [string]$Profile = "release"
)

$ErrorActionPreference = "Stop"

$isAdmin = ([Security.Principal.WindowsPrincipal] [Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator
)
if (-not $isAdmin) {
    Write-Error "Administrator privileges are required to write to HKLM. Please run from an elevated PowerShell (Run as Administrator)."
}

$RepoRoot = Split-Path -Parent $PSScriptRoot
$DllPath = Join-Path $RepoRoot "target\$Profile\ferric_audio.dll"

if (-not (Test-Path $DllPath)) {
    Write-Error "DLL not found at $DllPath. Build it first with: cargo build $(if ($Profile -eq 'release') { '--release' }) -p ferric-driver"
}

Write-Host "Registering $DllPath..."
$proc = Start-Process -FilePath "regsvr32.exe" -ArgumentList "/s", "`"$DllPath`"" -Wait -PassThru
if ($proc.ExitCode -ne 0) {
    Write-Error "regsvr32 failed with exit code $($proc.ExitCode)."
}

Write-Host "Successfully registered Ferric Audio."
Get-ItemProperty "HKLM:\SOFTWARE\ASIO\Ferric Audio" | Format-List CLSID, Description
Get-ItemProperty "HKLM:\SOFTWARE\Classes\CLSID\{A97689F8-E57F-4313-88F2-257C9E27D8E9}\InprocServer32" | Format-List "(default)", ThreadingModel
