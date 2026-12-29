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
    Write-Error "DLL not found at $DllPath. Build it first with: cargo build $(if ($Profile -eq 'release') { '--release' }) -p drypath-driver"
}

$isAdmin = ([Security.Principal.WindowsPrincipal] [Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator
)

Write-Host "Registering $DllPath..."
$startParams = @{
    FilePath     = "regsvr32.exe"
    ArgumentList = @("/s", "`"$DllPath`"")
    Wait         = $true
    PassThru     = $true
}
if (-not $isAdmin) {
    $startParams.Verb = "RunAs"
}

$proc = Start-Process @startParams
if ($proc.ExitCode -ne 0) {
    Write-Error "regsvr32 failed with exit code $($proc.ExitCode)."
}

Write-Host "Successfully registered DryPath Audio."
Get-ItemProperty "HKLM:\SOFTWARE\ASIO\DryPath Audio" | Format-List CLSID, Description
Get-ItemProperty "HKLM:\SOFTWARE\Classes\CLSID\{B739A8BE-E19B-41D2-8935-8644125B2209}\InprocServer32" | Format-List "(default)", ThreadingModel
