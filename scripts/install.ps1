<#
.SYNOPSIS
  Windows PowerShell auto-installer for agy-fast-rs.
.DESCRIPTION
  Downloads a SHA-256-verified GitHub Release archive (or uses a local binary/archive),
  installs the Antigravity plugin (%USERPROFILE%\.gemini\config\plugins\agy-fast),
  creates managed PATH .cmd shims, enables via `agy` CLI when present, and runs
  post-install `doctor` verification.
.EXAMPLE
  powershell -ExecutionPolicy ByPass -c "irm https://raw.githubusercontent.com/PyModel/agy-fast-rs/main/scripts/install.ps1 | iex"
.EXAMPLE
  .\scripts\install.ps1 -Version v0.1.0 -ToolProfile readonly -RulesProfile compact -AddToPath
#>
[CmdletBinding()]
param(
    [string]$Version = $(if ($env:AGY_FAST_VERSION) { $env:AGY_FAST_VERSION } else { "latest" }),
    [string]$Repo = $(if ($env:AGY_FAST_REPO) { $env:AGY_FAST_REPO } else { "PyModel/agy-fast-rs" }),
    [string]$Bin = "",
    [string]$Archive = "",
    [string]$Checksum = "",
    [string]$Project = "",
    [string]$Target = "",
    [string]$ToolLoading = "",
    [string]$ToolProfile = "",
    [string]$RulesProfile = "",
    [string]$BinShimDir = "",
    [switch]$AddToPath,
    [switch]$NoEnable,
    [switch]$NoAcp,
    [switch]$DryRun,
    [switch]$Force,
    [switch]$Quiet,
    [switch]$Uninstall
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

function Write-Info {
    param([string]$Message)
    if (-not $Quiet) {
        Write-Host $Message
    }
}

function Verify-Sha256 {
    param(
        [Parameter(Mandatory = $true)][string]$FilePath,
        [Parameter(Mandatory = $true)][string]$ChecksumPath
    )
    if (-not (Test-Path -LiteralPath $FilePath -PathType Leaf)) {
        throw "Archive not found: $FilePath"
    }
    if (-not (Test-Path -LiteralPath $ChecksumPath -PathType Leaf)) {
        throw "Checksum file not found: $ChecksumPath"
    }
    $raw = (Get-Content -LiteralPath $ChecksumPath -Raw).Trim()
    $expected = ($raw -split '\s+')[0].ToLowerInvariant()
    if ($expected -notmatch '^[0-9a-f]{64}$') {
        throw "Invalid SHA-256 checksum format in $ChecksumPath"
    }
    $actual = (Get-FileHash -LiteralPath $FilePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actual -ne $expected) {
        throw "SHA-256 mismatch for $FilePath (expected $expected, got $actual)"
    }
    Write-Info ("Verified SHA-256 checksum: " + $actual.Substring(0, 16) + "...")
}

function Resolve-ShimDir {
    param([string]$InputDir)
    $trimmed = if ($InputDir) { $InputDir.Trim() } else { "" }
    if ($trimmed) {
        if ($trimmed -eq "~") {
            $trimmed = $env:USERPROFILE
        } elseif ($trimmed.StartsWith("~/") -or $trimmed.StartsWith("~\")) {
            $trimmed = Join-Path $env:USERPROFILE $trimmed.Substring(2)
        }
        return [System.IO.Path]::GetFullPath($trimmed)
    }
    if ($env:LOCALAPPDATA) {
        return [System.IO.Path]::GetFullPath((Join-Path $env:LOCALAPPDATA "Programs\agy-fast\bin"))
    }
    return [System.IO.Path]::GetFullPath((Join-Path $env:USERPROFILE ".local\bin"))
}

$geminiHome = if ($env:GEMINI_HOME) { $env:GEMINI_HOME } else { Join-Path $env:USERPROFILE ".gemini" }
$pathMarkerFile = Join-Path $geminiHome "cache\agy-fast\windows-added-path.txt"
$resolvedBinShimDir = if ($BinShimDir) { Resolve-ShimDir -InputDir $BinShimDir } else { "" }

$forwardArgs = New-Object System.Collections.Generic.List[string]
if ($Project) { $forwardArgs.Add("--project"); $forwardArgs.Add($Project) }
if ($Target) { $forwardArgs.Add("--target"); $forwardArgs.Add($Target) }
if ($ToolLoading) { $forwardArgs.Add("--tool-loading"); $forwardArgs.Add($ToolLoading) }
if ($ToolProfile) { $forwardArgs.Add("--profile"); $forwardArgs.Add($ToolProfile) }
if ($RulesProfile) { $forwardArgs.Add("--rules-profile"); $forwardArgs.Add($RulesProfile) }
if ($resolvedBinShimDir) { $forwardArgs.Add("--bin-shim-dir"); $forwardArgs.Add($resolvedBinShimDir) }
if ($NoEnable) { $forwardArgs.Add("--no-enable") }
if ($NoAcp) { $forwardArgs.Add("--no-acp") }
if ($DryRun) { $forwardArgs.Add("--dry-run") }
if ($Force) { $forwardArgs.Add("--force") }
if ($Quiet) { $forwardArgs.Add("--quiet") }

if ($Uninstall) {
    $liveBin = Join-Path $geminiHome "config\plugins\agy-fast\bin\agy-fast-mcp.exe"
    $exe = if ($Bin -and (Test-Path -LiteralPath $Bin)) {
        $Bin
    } elseif (Test-Path -LiteralPath $liveBin) {
        $liveBin
    } else {
        $cmd = Get-Command agy-fast-mcp.exe -ErrorAction SilentlyContinue
        if ($cmd) { $cmd.Source } else { "" }
    }
    if (-not $exe) {
        throw "agy-fast-mcp.exe not found; remove $geminiHome\config\plugins\agy-fast manually if present."
    }
    & $exe uninstall --bin-shim @forwardArgs
    $exitCode = $LASTEXITCODE
    if ($exitCode -eq 0 -and -not $DryRun -and (Test-Path -LiteralPath $pathMarkerFile -PathType Leaf)) {
        $trackedDir = (Get-Content -LiteralPath $pathMarkerFile -Raw).Trim()
        $uninstalledShimDir = Resolve-ShimDir -InputDir $BinShimDir
        if ($trackedDir -and $trackedDir.TrimEnd('\').Equals($uninstalledShimDir.TrimEnd('\'), [System.StringComparison]::OrdinalIgnoreCase)) {
            $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
            if ($userPath) {
                $remaining = ($userPath -split ';') | Where-Object {
                    $_ -and $_.Trim() -ne "" -and -not $_.TrimEnd('\').Equals($trackedDir.TrimEnd('\'), [System.StringComparison]::OrdinalIgnoreCase)
                }
                [Environment]::SetEnvironmentVariable("Path", ($remaining -join ';'), "User")
                Write-Info "Removed installer-added PATH entry: $trackedDir"
            }
            Remove-Item -LiteralPath $pathMarkerFile -Force -ErrorAction SilentlyContinue
        }
    }
    exit $exitCode
}

$workDir = $null
try {
    $resolvedBin = ""
    if ($Bin) {
        if (-not (Test-Path -LiteralPath $Bin -PathType Leaf)) {
            throw "Local binary not found: $Bin"
        }
        $resolvedBin = (Resolve-Path -LiteralPath $Bin).Path
    } elseif ($Archive) {
        if (-not $Checksum) {
            throw "-Archive requires -Checksum for fail-closed SHA-256 verification."
        }
        Verify-Sha256 -FilePath $Archive -ChecksumPath $Checksum
        $workDir = Join-Path ([System.IO.Path]::GetTempPath()) ("agy-fast-install-" + [System.Guid]::NewGuid().ToString("N"))
        New-Item -ItemType Directory -Path $workDir -Force | Out-Null
        Expand-Archive -LiteralPath $Archive -DestinationPath $workDir -Force
        $found = Get-ChildItem -Path $workDir -Filter "agy-fast-mcp.exe" -Recurse -File | Select-Object -First 1
        if (-not $found) {
            throw "Archive did not contain agy-fast-mcp.exe"
        }
        $resolvedBin = $found.FullName
    } else {
        $triple = "x86_64-pc-windows-msvc"
        $archiveName = "agy-fast-rs-$triple.zip"
        $checksumName = "$archiveName.sha256"
        if ($Version -eq "latest") {
            $baseUrl = "https://github.com/$Repo/releases/latest/download"
        } else {
            $tag = if ($Version.StartsWith("v")) { $Version } else { "v$Version" }
            $baseUrl = "https://github.com/$Repo/releases/download/$tag"
        }
        $archiveUrl = "$baseUrl/$archiveName"
        $checksumUrl = "$baseUrl/$checksumName"

        if ($DryRun) {
            Write-Info "[dry-run] Would download $archiveUrl"
            Write-Info "[dry-run] Would verify SHA-256 against $checksumUrl"
            Write-Info ("[dry-run] Would run: agy-fast-mcp.exe install --bin-shim " + ($forwardArgs -join " "))
            exit 0
        }

        $workDir = Join-Path ([System.IO.Path]::GetTempPath()) ("agy-fast-install-" + [System.Guid]::NewGuid().ToString("N"))
        New-Item -ItemType Directory -Path $workDir -Force | Out-Null
        $archivePath = Join-Path $workDir $archiveName
        $checksumPath = Join-Path $workDir $checksumName

        Write-Info "Downloading $archiveName ($Version) from $Repo..."
        Invoke-WebRequest -Uri $archiveUrl -OutFile $archivePath -UseBasicParsing
        Invoke-WebRequest -Uri $checksumUrl -OutFile $checksumPath -UseBasicParsing
        Verify-Sha256 -FilePath $archivePath -ChecksumPath $checksumPath

        Expand-Archive -LiteralPath $archivePath -DestinationPath $workDir -Force
        $found = Get-ChildItem -Path $workDir -Filter "agy-fast-mcp.exe" -Recurse -File | Select-Object -First 1
        if (-not $found) {
            throw "Downloaded archive did not contain agy-fast-mcp.exe"
        }
        $resolvedBin = $found.FullName
    }

    Write-Info "Running agy-fast-mcp.exe install --bin-shim..."
    & $resolvedBin install --bin-shim @forwardArgs
    if ($LASTEXITCODE -ne 0) {
        exit $LASTEXITCODE
    }

    if ($AddToPath -and -not $DryRun) {
        $shimDir = if ($resolvedBinShimDir) { $resolvedBinShimDir } else { Resolve-ShimDir -InputDir "" }
        $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
        $entries = @()
        if ($userPath) {
            $entries = $userPath -split ';' | Where-Object { $_ -and $_.Trim() -ne "" }
        }
        $already = $entries | Where-Object { $_.TrimEnd('\').Equals($shimDir.TrimEnd('\'), [System.StringComparison]::OrdinalIgnoreCase) }
        if (-not $already) {
            $newPath = if ($userPath) { "$userPath;$shimDir" } else { $shimDir }
            [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
            $markerParent = Split-Path -Parent $pathMarkerFile
            if ($markerParent) { New-Item -ItemType Directory -Path $markerParent -Force | Out-Null }
            Set-Content -LiteralPath $pathMarkerFile -Value $shimDir -Encoding UTF8
            Write-Info "Added $shimDir to User PATH. Open a new terminal to use 'agy-fast' directly."
        }
    }
} finally {
    if ($workDir -and (Test-Path -LiteralPath $workDir)) {
        Remove-Item -LiteralPath $workDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
