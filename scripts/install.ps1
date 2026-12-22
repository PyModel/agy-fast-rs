<#
.SYNOPSIS
  Windows PowerShell bootstrap installer for agy-fast-rs (SHA-256 verified -> `agy-fast-mcp.exe install`).
#>
[CmdletBinding()]
param(
    [string]$Version = $(if ($env:AGY_FAST_VERSION) { $env:AGY_FAST_VERSION } else { "latest" }),
    [string]$Repo = $(if ($env:AGY_FAST_REPO) { $env:AGY_FAST_REPO } else { "PyModel/agy-fast-rs" }),
    [string]$Bin = "", [string]$Archive = "", [string]$Checksum = "", [string]$Project = "",
    [string]$Target = "", [string]$ToolLoading = "", [string]$ToolProfile = "", [string]$RulesProfile = "",
    [string]$BinShimDir = "", [switch]$AddToPath, [switch]$NoEnable, [switch]$NoAcp,
    [switch]$DryRun, [switch]$Force, [switch]$Quiet, [switch]$Uninstall
)
Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
function Write-Info([string]$Message) { if (-not $Quiet) { Write-Host $Message } }
function Verify-Sha256([string]$FilePath, [string]$ChecksumPath) {
    if (-not (Test-Path -LiteralPath $FilePath -PathType Leaf)) { throw "Archive not found: $FilePath" }
    if (-not (Test-Path -LiteralPath $ChecksumPath -PathType Leaf)) { throw "Checksum file not found: $ChecksumPath" }
    $expected = ((Get-Content -LiteralPath $ChecksumPath -Raw).Trim() -split '\s+')[0].ToLowerInvariant()
    if ($expected -notmatch '^[0-9a-f]{64}$') { throw "Invalid SHA-256 checksum format in $ChecksumPath" }
    $actual = (Get-FileHash -LiteralPath $FilePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actual -ne $expected) { throw "SHA-256 mismatch for $FilePath (expected $expected, got $actual)" }
    Write-Info ("Verified SHA-256 checksum: " + $actual.Substring(0, 16) + "...")
}
function Expand-Release([string]$ZipPath, [string]$Destination) {
    try { Expand-Archive -LiteralPath $ZipPath -DestinationPath $Destination -Force | Out-Null }
    catch { throw "Cannot unpack the archive ${ZipPath}: $($_.Exception.Message) Download it again." }
}
function Download-ReleaseFile([string]$Uri, [string]$OutFile) {
    for ($attempt = 1; $attempt -le 3; $attempt++) {
        if (Test-Path -LiteralPath $OutFile) { Remove-Item -LiteralPath $OutFile -Force -ErrorAction SilentlyContinue }
        try { Invoke-WebRequest -Uri $Uri -OutFile $OutFile -UseBasicParsing -Headers @{ "User-Agent" = "agy-fast-installer" }; return 200 }
        catch {
            $code = 0; try { if ($_.Exception.Response) { $code = [int]$_.Exception.Response.StatusCode } } catch { $code = 0 }
            if (Test-Path -LiteralPath $OutFile) { Remove-Item -LiteralPath $OutFile -Force -ErrorAction SilentlyContinue }
            if ($code -eq 404) { return 404 }
            if ($attempt -lt 3) { Start-Sleep -Seconds 2; continue }
            if ($code -gt 0) { return $code }
            throw "Cannot reach ${Uri}: $($_.Exception.Message) Check the network and proxy settings, or install offline with -Archive <zip> -Checksum <sha256 file>."
        }
    }
    return 0
}
function Find-LatestTagWithAssets([string]$RepoName, [string]$ArchiveName, [string]$ChecksumName) {
    try { $releases = Invoke-RestMethod -Uri "https://api.github.com/repos/$RepoName/releases?per_page=10" -UseBasicParsing -Headers @{ "Accept" = "application/vnd.github+json"; "User-Agent" = "agy-fast-installer" } } catch { return "" }
    foreach ($rel in @($releases)) {
        if (-not $rel -or ($rel.PSObject.Properties['draft'] -and [bool]$rel.draft) -or ($rel.PSObject.Properties['prerelease'] -and [bool]$rel.prerelease)) { continue }
        $names = if ($rel.PSObject.Properties['assets'] -and $rel.assets) { @($rel.assets | ForEach-Object { $_.name }) } else { @() }
        if (($names -contains $ArchiveName) -and ($names -contains $ChecksumName) -and $rel.tag_name) { return [string]$rel.tag_name }
    }
    return ""
}
function Get-WindowsTargetTriple {
    $arch = ""
    try { $arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() }
    catch { $arch = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE } }
    if ($arch -match '^(?i)arm64$') { return "aarch64-pc-windows-msvc" }
    return "x86_64-pc-windows-msvc"
}
function Resolve-ShimDir([string]$InputDir) {
    $t = if ($InputDir) { $InputDir.Trim() } else { "" }
    if ($t) {
        if ($t -eq "~") { $t = $env:USERPROFILE } elseif ($t.StartsWith("~/") -or $t.StartsWith("~\")) { $t = Join-Path $env:USERPROFILE $t.Substring(2) }
        return [System.IO.Path]::GetFullPath($t)
    }
    if ($env:LOCALAPPDATA) { return [System.IO.Path]::GetFullPath((Join-Path $env:LOCALAPPDATA "Programs\agy-fast\bin")) }
    return [System.IO.Path]::GetFullPath((Join-Path $env:USERPROFILE ".local\bin"))
}
$geminiHome = if ($env:GEMINI_HOME) { $env:GEMINI_HOME } else { Join-Path $env:USERPROFILE ".gemini" }
$pathMarkerFile = Join-Path $geminiHome "cache\agy-fast\windows-added-path.txt"
$resolvedBinShimDir = if ($BinShimDir) { Resolve-ShimDir $BinShimDir } else { "" }
$forwardArgs = New-Object System.Collections.Generic.List[string]
foreach ($kv in @(@("--project",$Project),@("--target",$Target),@("--tool-loading",$ToolLoading),@("--profile",$ToolProfile),@("--rules-profile",$RulesProfile),@("--bin-shim-dir",$resolvedBinShimDir))) {
    if ($kv[1]) { $forwardArgs.Add($kv[0]); $forwardArgs.Add($kv[1]) }
}
foreach ($sw in @(@("--no-enable",$NoEnable),@("--no-acp",$NoAcp),@("--dry-run",$DryRun),@("--force",$Force),@("--quiet",$Quiet))) {
    if ($sw[1]) { $forwardArgs.Add($sw[0]) }
}
if ($Uninstall) {
    # The CLI installs in ~/.gemini and copies the plugin into the profile that GEMINI_HOME names.
    $globalDirs = @((Join-Path $env:USERPROFILE ".gemini"), $geminiHome) | ForEach-Object { Join-Path $_ "config\plugins\agy-fast" }
    $globalDir = @($globalDirs | Where-Object { Test-Path -LiteralPath $_ }) + $globalDirs | Select-Object -First 1
    $liveBin = @($globalDirs | ForEach-Object { Join-Path $_ "bin\agy-fast-mcp.exe" } | Where-Object { Test-Path -LiteralPath $_ }) | Select-Object -First 1
    $cmd = Get-Command agy-fast-mcp.exe -ErrorAction SilentlyContinue
    $pluginDir = if ($Project) { Join-Path $Project ".agents\plugins\agy-fast" } elseif ($Target) { $Target } else { $globalDir }
    $targetBin = if ($Target) { Join-Path $Target "bin\agy-fast-mcp.exe" } else { "" }
    $exe = if ($Bin -and (Test-Path -LiteralPath $Bin)) { $Bin } elseif ($liveBin) { $liveBin } elseif ($cmd) { $cmd.Source } elseif ($targetBin -and (Test-Path -LiteralPath $targetBin)) { $targetBin } else { "" }
    if (-not $exe -and -not (Test-Path -LiteralPath $pluginDir)) { Write-Info "Nothing to remove (agy-fast is not installed in $pluginDir)."; exit 0 }
    if (-not $exe -and $Project) { throw "No agy-fast-mcp.exe outside the project, and the one in $pluginDir is not started, because a project can bring its own. Pass a program that you trust with -Bin, or delete $pluginDir." }
    if (-not $exe) { throw "agy-fast-mcp.exe not found; run the installer again and then -Uninstall, or remove $pluginDir manually." }
    & $exe uninstall --bin-shim @forwardArgs; $exitCode = $LASTEXITCODE
    # Windows cannot delete a program that runs, so the uninstall moved it to the temporary directory.
    if (-not $DryRun) { Get-ChildItem -LiteralPath ([System.IO.Path]::GetTempPath()) -Filter "agy-fast-removed-*.exe" -File -ErrorAction SilentlyContinue | Remove-Item -Force -ErrorAction SilentlyContinue }
    if ($exitCode -eq 0 -and -not $DryRun -and (Test-Path -LiteralPath $pathMarkerFile -PathType Leaf)) {
        $trackedDir = (Get-Content -LiteralPath $pathMarkerFile -Raw).Trim()
        # The commands of another installation can still be there, and need the entry.
        $isInUse = $trackedDir -and (Test-Path -LiteralPath (Join-Path $trackedDir "agy-fast.cmd"))
        if ($trackedDir -and -not $isInUse -and $trackedDir.TrimEnd('\').Equals((Resolve-ShimDir $BinShimDir).TrimEnd('\'), [System.StringComparison]::OrdinalIgnoreCase)) {
            $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
            if ($userPath) {
                $remaining = ($userPath -split ';') | Where-Object { $_ -and $_.Trim() -ne "" -and -not $_.TrimEnd('\').Equals($trackedDir.TrimEnd('\'), [System.StringComparison]::OrdinalIgnoreCase) }
                [Environment]::SetEnvironmentVariable("Path", ($remaining -join ';'), "User")
                Write-Info "Removed installer-added PATH entry: $trackedDir"
            }
            Remove-Item -LiteralPath $pathMarkerFile -Force -ErrorAction SilentlyContinue
        }
    }
    exit $exitCode
}
$workDir = $null; $useEmbeddedBundle = $false; $pushedRunCwd = $false
$hadPrevSource = Test-Path env:AGY_FAST_PLUGIN_SOURCE; $prevSource = if ($hadPrevSource) { $env:AGY_FAST_PLUGIN_SOURCE } else { $null }
$hadPrevRoot = Test-Path env:PLUGIN_ROOT; $prevRoot = if ($hadPrevRoot) { $env:PLUGIN_ROOT } else { $null }
$hadPrevAgyRoot = Test-Path env:AGY_PLUGIN_ROOT; $prevAgyRoot = if ($hadPrevAgyRoot) { $env:AGY_PLUGIN_ROOT } else { $null }
try {
    $resolvedBin = ""
    if ($Bin) {
        if (-not (Test-Path -LiteralPath $Bin -PathType Leaf)) { throw "Local binary not found: $Bin" }
        $resolvedBin = (Resolve-Path -LiteralPath $Bin).Path
    } elseif ($Archive) {
        if (-not $Checksum) { throw "-Archive requires -Checksum for fail-closed SHA-256 verification." }
        Verify-Sha256 $Archive $Checksum
        $workDir = Join-Path ([System.IO.Path]::GetTempPath()) ("agy-fast-install-" + [System.Guid]::NewGuid().ToString("N"))
        New-Item -ItemType Directory -Path $workDir -Force | Out-Null; Expand-Release $Archive $workDir
        $found = Get-ChildItem -Path $workDir -Filter "agy-fast-mcp.exe" -Recurse -File | Select-Object -First 1
        if (-not $found) { throw "Archive did not contain agy-fast-mcp.exe" }
        $resolvedBin = $found.FullName; $useEmbeddedBundle = $true
    } else {
        $triple = Get-WindowsTargetTriple; $archiveName = "agy-fast-rs-$triple.zip"; $checksumName = "$archiveName.sha256"; $tag = ""
        if ($Version -eq "latest") { $baseUrl = "https://github.com/$Repo/releases/latest/download" }
        else { $tag = if ($Version.StartsWith("v")) { $Version } else { "v$Version" }; $baseUrl = "https://github.com/$Repo/releases/download/$tag" }
        $archiveUrl = "$baseUrl/$archiveName"; $checksumUrl = "$baseUrl/$checksumName"
        if ($DryRun) { Write-Info "[dry-run] Would download $archiveUrl"; Write-Info "[dry-run] Would verify SHA-256 against $checksumUrl"; Write-Info ("[dry-run] Would run: agy-fast-mcp.exe install --bin-shim " + ($forwardArgs -join " ")); exit 0 }
        $workDir = Join-Path ([System.IO.Path]::GetTempPath()) ("agy-fast-install-" + [System.Guid]::NewGuid().ToString("N"))
        New-Item -ItemType Directory -Path $workDir -Force | Out-Null
        $archivePath = Join-Path $workDir $archiveName; $checksumPath = Join-Path $workDir $checksumName
        Write-Info "Downloading $archiveName ($Version) from $Repo..."; $httpCode = Download-ReleaseFile $archiveUrl $archivePath
        if ($httpCode -eq 404 -and $triple -eq "aarch64-pc-windows-msvc") {
            Write-Info "Windows ARM64 archive not published for $Version; falling back to x86_64-pc-windows-msvc..."
            $triple = "x86_64-pc-windows-msvc"; $archiveName = "agy-fast-rs-$triple.zip"; $checksumName = "$archiveName.sha256"
            $archiveUrl = "$baseUrl/$archiveName"; $checksumUrl = "$baseUrl/$checksumName"
            $archivePath = Join-Path $workDir $archiveName; $checksumPath = Join-Path $workDir $checksumName
            $httpCode = Download-ReleaseFile $archiveUrl $archivePath
        }
        if ($httpCode -eq 404 -and $Version -eq "latest") {
            $fallbackTag = Find-LatestTagWithAssets $Repo $archiveName $checksumName
            if ($fallbackTag) {
                Write-Info "Latest release is missing $archiveName; falling back to $fallbackTag..."
                $baseUrl = "https://github.com/$Repo/releases/download/$fallbackTag"; $archiveUrl = "$baseUrl/$archiveName"; $checksumUrl = "$baseUrl/$checksumName"
                $httpCode = Download-ReleaseFile $archiveUrl $archivePath
            }
        }
        if ($httpCode -lt 200 -or $httpCode -ge 300) {
            if ($httpCode -eq 404) { $hint = if ($Version -eq "latest") { "https://github.com/$Repo/releases" } else { "https://github.com/$Repo/releases/tag/$tag" }; throw "Release asset not found (HTTP 404): $archiveUrl - check $hint" }
            throw "Failed to download $archiveUrl (HTTP $httpCode)"
        }
        $checksumCode = Download-ReleaseFile $checksumUrl $checksumPath
        if ($checksumCode -lt 200 -or $checksumCode -ge 300) { throw "Failed to download SHA-256 checksum $checksumUrl (HTTP $checksumCode)" }
        Verify-Sha256 $archivePath $checksumPath; Expand-Release $archivePath $workDir
        $found = Get-ChildItem -Path $workDir -Filter "agy-fast-mcp.exe" -Recurse -File | Select-Object -First 1
        if (-not $found) { throw "Downloaded archive did not contain agy-fast-mcp.exe" }
        $resolvedBin = $found.FullName; $useEmbeddedBundle = $true
    }
    Write-Info "Running agy-fast-mcp.exe install --bin-shim..."
    if ($useEmbeddedBundle) {
        $env:AGY_FAST_PLUGIN_SOURCE = "embedded"
        Remove-Item env:PLUGIN_ROOT -ErrorAction SilentlyContinue; Remove-Item env:AGY_PLUGIN_ROOT -ErrorAction SilentlyContinue
        if (-not $Project -and -not $Target -and -not $BinShimDir -and $workDir) {
            $runCwd = Join-Path $workDir "run-cwd"; New-Item -ItemType Directory -Path $runCwd -Force | Out-Null; Push-Location -LiteralPath $runCwd; $pushedRunCwd = $true
        }
    }
    & $resolvedBin install --bin-shim @forwardArgs; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    if ($AddToPath -and -not $DryRun) {
        $shimDir = if ($resolvedBinShimDir) { $resolvedBinShimDir } else { Resolve-ShimDir "" }
        $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
        $entries = if ($userPath) { $userPath -split ';' | Where-Object { $_ -and $_.Trim() -ne "" } } else { @() }
        if (-not ($entries | Where-Object { $_.TrimEnd('\').Equals($shimDir.TrimEnd('\'), [System.StringComparison]::OrdinalIgnoreCase) })) {
            [Environment]::SetEnvironmentVariable("Path", $(if ($userPath) { "$userPath;$shimDir" } else { $shimDir }), "User")
            $parent = Split-Path -Parent $pathMarkerFile; if ($parent) { New-Item -ItemType Directory -Path $parent -Force | Out-Null }
            Set-Content -LiteralPath $pathMarkerFile -Value $shimDir -Encoding UTF8
            Write-Info "Added $shimDir to User PATH. Open a new terminal to use 'agy-fast' directly."
        }
    }
} finally {
    if ($pushedRunCwd) { Pop-Location }
    if ($useEmbeddedBundle) {
        if ($hadPrevSource) { $env:AGY_FAST_PLUGIN_SOURCE = $prevSource } else { Remove-Item env:AGY_FAST_PLUGIN_SOURCE -ErrorAction SilentlyContinue }
        if ($hadPrevRoot) { $env:PLUGIN_ROOT = $prevRoot }
        if ($hadPrevAgyRoot) { $env:AGY_PLUGIN_ROOT = $prevAgyRoot }
    }
    if ($workDir -and (Test-Path -LiteralPath $workDir)) { Remove-Item -LiteralPath $workDir -Recurse -Force -ErrorAction SilentlyContinue }
}
