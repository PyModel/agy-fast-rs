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

function Download-ReleaseFile {
    param(
        [Parameter(Mandatory = $true)][string]$Uri,
        [Parameter(Mandatory = $true)][string]$OutFile
    )
    $maxAttempts = 3
    for ($attempt = 1; $attempt -le $maxAttempts; $attempt++) {
        if (Test-Path -LiteralPath $OutFile) {
            Remove-Item -LiteralPath $OutFile -Force -ErrorAction SilentlyContinue
        }
        try {
            Invoke-WebRequest -Uri $Uri -OutFile $OutFile -UseBasicParsing -Headers @{ "User-Agent" = "agy-fast-installer" }
            return 200
        } catch {
            $statusCode = 0
            if ($_.Exception -and $_.Exception.PSObject.Properties['Response'] -and $_.Exception.Response) {
                try {
                    $statusCode = [int]$_.Exception.Response.StatusCode
                } catch {
                    $statusCode = 0
                }
            }
            if (Test-Path -LiteralPath $OutFile) {
                Remove-Item -LiteralPath $OutFile -Force -ErrorAction SilentlyContinue
            }
            if ($statusCode -eq 404) {
                return 404
            }
            if ($attempt -lt $maxAttempts) {
                Start-Sleep -Seconds 2
                continue
            }
            if ($statusCode -gt 0) {
                return $statusCode
            }
            throw "Failed to download ${Uri}: $($_.Exception.Message)"
        }
    }
    return 0
}

function Find-LatestTagWithAssets {
    param(
        [Parameter(Mandatory = $true)][string]$RepoName,
        [Parameter(Mandatory = $true)][string]$ArchiveName,
        [Parameter(Mandatory = $true)][string]$ChecksumName
    )
    $apiUrl = "https://api.github.com/repos/$RepoName/releases?per_page=10"
    try {
        $releases = Invoke-RestMethod -Uri $apiUrl -UseBasicParsing -Headers @{
            "Accept"     = "application/vnd.github+json"
            "User-Agent" = "agy-fast-installer"
        }
    } catch {
        return ""
    }
    if (-not $releases) {
        return ""
    }
    foreach ($rel in @($releases)) {
        if (-not $rel) { continue }
        $isDraft = $false
        $isPre = $false
        if ($rel.PSObject.Properties['draft']) { $isDraft = [bool]$rel.draft }
        if ($rel.PSObject.Properties['prerelease']) { $isPre = [bool]$rel.prerelease }
        if ($isDraft -or $isPre) { continue }
        $assetNames = @()
        if ($rel.PSObject.Properties['assets'] -and $rel.assets) {
            $assetNames = @($rel.assets | ForEach-Object { if ($_.PSObject.Properties['name']) { $_.name } })
        }
        if (($assetNames -contains $ArchiveName) -and ($assetNames -contains $ChecksumName)) {
            if ($rel.PSObject.Properties['tag_name'] -and $rel.tag_name) {
                return [string]$rel.tag_name
            }
        }
    }
    return ""
}

function Get-WindowsTargetTriple {
    $arch = ""
    try {
        $arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
    } catch {
        if ($env:PROCESSOR_ARCHITEW6432) {
            $arch = $env:PROCESSOR_ARCHITEW6432
        } elseif ($env:PROCESSOR_ARCHITECTURE) {
            $arch = $env:PROCESSOR_ARCHITECTURE
        }
    }
    if ($arch -match '^(?i)arm64$') {
        return "aarch64-pc-windows-msvc"
    }
    return "x86_64-pc-windows-msvc"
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
$useEmbeddedBundle = $false
$pushedRunCwd = $false
$hadPrevPluginSource = Test-Path env:AGY_FAST_PLUGIN_SOURCE
$prevPluginSource = if ($hadPrevPluginSource) { $env:AGY_FAST_PLUGIN_SOURCE } else { $null }
$hadPrevPluginRoot = Test-Path env:PLUGIN_ROOT
$prevPluginRoot = if ($hadPrevPluginRoot) { $env:PLUGIN_ROOT } else { $null }
$hadPrevAgyPluginRoot = Test-Path env:AGY_PLUGIN_ROOT
$prevAgyPluginRoot = if ($hadPrevAgyPluginRoot) { $env:AGY_PLUGIN_ROOT } else { $null }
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
        $useEmbeddedBundle = $true
    } else {
        $triple = Get-WindowsTargetTriple
        $archiveName = "agy-fast-rs-$triple.zip"
        $checksumName = "$archiveName.sha256"
        $tag = ""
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
        $httpCode = Download-ReleaseFile -Uri $archiveUrl -OutFile $archivePath
        if ($httpCode -eq 404 -and $triple -eq "aarch64-pc-windows-msvc") {
            Write-Info "Windows ARM64 archive not published for $Version; falling back to x86_64-pc-windows-msvc (Prism-compatible)..."
            $triple = "x86_64-pc-windows-msvc"
            $archiveName = "agy-fast-rs-$triple.zip"
            $checksumName = "$archiveName.sha256"
            $archiveUrl = "$baseUrl/$archiveName"
            $checksumUrl = "$baseUrl/$checksumName"
            $archivePath = Join-Path $workDir $archiveName
            $checksumPath = Join-Path $workDir $checksumName
            $httpCode = Download-ReleaseFile -Uri $archiveUrl -OutFile $archivePath
        }
        if ($httpCode -eq 404 -and $Version -eq "latest") {
            $fallbackTag = Find-LatestTagWithAssets -RepoName $Repo -ArchiveName $archiveName -ChecksumName $checksumName
            if ($fallbackTag) {
                Write-Info "Latest release is missing $archiveName; falling back to $fallbackTag..."
                $baseUrl = "https://github.com/$Repo/releases/download/$fallbackTag"
                $archiveUrl = "$baseUrl/$archiveName"
                $checksumUrl = "$baseUrl/$checksumName"
                $httpCode = Download-ReleaseFile -Uri $archiveUrl -OutFile $archivePath
            }
        }
        if ($httpCode -lt 200 -or $httpCode -ge 300) {
            if ($httpCode -eq 404) {
                if ($Version -eq "latest") {
                    throw "Release asset not found (HTTP 404): $archiveUrl`n  No published release in $Repo currently contains $archiveName.`n  Check https://github.com/$Repo/releases (a release build may still be in progress) or pass -Version <tag>."
                } else {
                    throw "Release asset not found (HTTP 404): $archiveUrl`n  Verify tag $tag and available assets at https://github.com/$Repo/releases/tag/$tag"
                }
            }
            throw "Failed to download $archiveUrl (HTTP $httpCode)"
        }

        $checksumCode = Download-ReleaseFile -Uri $checksumUrl -OutFile $checksumPath
        if ($checksumCode -lt 200 -or $checksumCode -ge 300) {
            throw "Failed to download SHA-256 checksum $checksumUrl (HTTP $checksumCode)"
        }
        Verify-Sha256 -FilePath $archivePath -ChecksumPath $checksumPath

        Expand-Archive -LiteralPath $archivePath -DestinationPath $workDir -Force
        $found = Get-ChildItem -Path $workDir -Filter "agy-fast-mcp.exe" -Recurse -File | Select-Object -First 1
        if (-not $found) {
            throw "Downloaded archive did not contain agy-fast-mcp.exe"
        }
        $resolvedBin = $found.FullName
        $useEmbeddedBundle = $true
    }

    Write-Info "Running agy-fast-mcp.exe install --bin-shim..."
    if ($useEmbeddedBundle) {
        $env:AGY_FAST_PLUGIN_SOURCE = "embedded"
        Remove-Item env:PLUGIN_ROOT -ErrorAction SilentlyContinue
        Remove-Item env:AGY_PLUGIN_ROOT -ErrorAction SilentlyContinue
        if (-not $Project -and -not $Target -and -not $BinShimDir -and $workDir) {
            $runCwd = Join-Path $workDir "run-cwd"
            New-Item -ItemType Directory -Path $runCwd -Force | Out-Null
            Push-Location -LiteralPath $runCwd
            $pushedRunCwd = $true
        }
    }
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
    if ($pushedRunCwd) {
        Pop-Location
    }
    if ($useEmbeddedBundle) {
        if ($hadPrevPluginSource) {
            $env:AGY_FAST_PLUGIN_SOURCE = $prevPluginSource
        } else {
            Remove-Item env:AGY_FAST_PLUGIN_SOURCE -ErrorAction SilentlyContinue
        }
        if ($hadPrevPluginRoot) {
            $env:PLUGIN_ROOT = $prevPluginRoot
        }
        if ($hadPrevAgyPluginRoot) {
            $env:AGY_PLUGIN_ROOT = $prevAgyPluginRoot
        }
    }
    if ($workDir -and (Test-Path -LiteralPath $workDir)) {
        Remove-Item -LiteralPath $workDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
