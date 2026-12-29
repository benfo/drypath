param(
    [ValidateSet("debug", "release")]
    [string]$Profile = "release",
    [string]$DllPath = ""
)

$ErrorActionPreference = "Stop"

if (-not $DllPath) {
    $LocalDll = Join-Path $PSScriptRoot "DryPath.dll"
    if (Test-Path $LocalDll) {
        $DllPath = $LocalDll
    } else {
        $RepoRoot = Split-Path -Parent $PSScriptRoot
        $DllPath = Join-Path $RepoRoot "target\$Profile\DryPath.dll"
    }
}

if (-not (Test-Path $DllPath)) {
    Write-Error "DLL not found at $DllPath."
}

$isAdmin = ([Security.Principal.WindowsPrincipal] [Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator
)

Write-Host "Unregistering $DllPath..."
$startParams = @{
    FilePath     = "regsvr32.exe"
    ArgumentList = @("/u", "/s", "`"$DllPath`"")
    Wait         = $true
    PassThru     = $true
}
if (-not $isAdmin) {
    $startParams.Verb = "RunAs"
}

$proc = Start-Process @startParams
if ($proc.ExitCode -ne 0) {
    Write-Error "regsvr32 /u failed with exit code $($proc.ExitCode)."
}

Write-Host "Successfully unregistered DryPath Audio."
