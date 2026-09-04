[CmdletBinding()]
param(
    [switch]$Upgrade,
    [switch]$Uninstall,
    [string]$InstallDir = "$env:LOCALAPPDATA\Programs\OpenSniper",
    [string]$Version
)

$ErrorActionPreference = "Stop"
$Repository = "0xsyncroot/open-sniper"
$Target = Join-Path $InstallDir "open-sniper.exe"

if ($Uninstall) {
    if (Test-Path -LiteralPath $Target) {
        Remove-Item -LiteralPath $Target -Force
        Write-Host "UNINSTALLED: $Target"
    } else {
        Write-Host "NOT INSTALLED: $Target"
    }
    Write-Host "Configuration, secrets and telemetry were preserved."
    exit 0
}

if ([Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() -ne "X64") {
    throw "Unsupported Windows architecture; this release currently requires Windows x64."
}
$Asset = "open-sniper-x86_64-pc-windows-msvc.exe"
if ($Version) {
    $Version = $Version.TrimStart("v")
    $ReleaseBase = "https://github.com/$Repository/releases/download/v$Version"
} else {
    $ReleaseBase = "https://github.com/$Repository/releases/latest/download"
    $Version = (Invoke-RestMethod "$ReleaseBase/open-sniper-version.txt").Trim().TrimStart("v")
}
if ($Version -notmatch "^[0-9]+\.[0-9]+\.[0-9]+([+-][0-9A-Za-z.-]+)?$") {
    throw "Invalid release version metadata."
}

$Temporary = Join-Path ([IO.Path]::GetTempPath()) ("open-sniper-" + [guid]::NewGuid())
New-Item -ItemType Directory -Path $Temporary | Out-Null
try {
    $Binary = Join-Path $Temporary $Asset
    $ChecksumFile = "$Binary.sha256"
    Write-Host "Downloading Open Sniper v$Version for Windows x64..."
    Invoke-WebRequest "$ReleaseBase/$Asset" -OutFile $Binary
    Invoke-WebRequest "$ReleaseBase/$Asset.sha256" -OutFile $ChecksumFile
    $ChecksumFields = ((Get-Content -LiteralPath $ChecksumFile -Raw).Trim() -split "\s+")
    if ($ChecksumFields.Count -ne 2 -or $ChecksumFields[1].TrimStart("*") -ne $Asset) {
        throw "Checksum file does not describe $Asset."
    }
    $Actual = (Get-FileHash -LiteralPath $Binary -Algorithm SHA256).Hash
    if ($Actual -ne $ChecksumFields[0]) {
        throw "SHA-256 checksum mismatch."
    }
    $ReportedVersion = (& $Binary --version | Out-String)
    if ($LASTEXITCODE -ne 0 -or $ReportedVersion -notmatch [regex]::Escape(" $Version")) {
        throw "Downloaded binary version does not match v$Version."
    }

    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    $NewTarget = "$Target.new"
    Copy-Item -LiteralPath $Binary -Destination $NewTarget -Force
    Move-Item -LiteralPath $NewTarget -Destination $Target -Force

    $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $PathParts = @($UserPath -split ";" | Where-Object { $_ })
    if ($PathParts -notcontains $InstallDir) {
        [Environment]::SetEnvironmentVariable(
            "Path",
            (($PathParts + $InstallDir) -join ";"),
            "User"
        )
        Write-Host "Added $InstallDir to the user PATH. Open a new terminal before first use."
    }
    if ($Upgrade) {
        Write-Host "UPGRADED: $Target"
    } else {
        Write-Host "INSTALLED: $Target"
    }
    & $Target --version
    Write-Host "Configuration, secrets and telemetry were not modified."
} finally {
    Remove-Item -LiteralPath $Temporary -Recurse -Force -ErrorAction SilentlyContinue
}
