param(
    [ValidateSet("debug", "release")]
    [string]$Profile = "release"
)

$ErrorActionPreference = "Stop"

$isAdmin = ([Security.Principal.WindowsPrincipal] [Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator
)
if (-not $isAdmin) {
    Write-Error "Administrator privileges are required to remove HKLM keys. Please run from an elevated PowerShell (Run as Administrator)."
}

$RepoRoot = Split-Path -Parent $PSScriptRoot
$DllPath = Join-Path $RepoRoot "target\$Profile\ferric_audio.dll"

if (-not (Test-Path $DllPath)) {
    Write-Error "DLL not found at $DllPath."
}

Write-Host "Unregistering $DllPath..."
$proc = Start-Process -FilePath "regsvr32.exe" -ArgumentList "/u", "/s", "`"$DllPath`"" -Wait -PassThru
if ($proc.ExitCode -ne 0) {
    Write-Error "regsvr32 /u failed with exit code $($proc.ExitCode)."
}

Write-Host "Successfully unregistered Ferric Audio."
