# Pyroclast one-command installer for Windows (draft, Windows PowerShell 5.1+).
#
# Usage:
#   irm https://raw.githubusercontent.com/PaulichP/Pyroclast/main/install.ps1 | iex
#
# Environment overrides:
#   PYROCLAST_REPO        GitHub owner/repo (default below)
#   PYROCLAST_VERSION     exact release tag, e.g. v0.7.6-test.1
#   PYROCLAST_PRERELEASE  1 to include prereleases when picking the newest release
#   PYROCLAST_FEED        base URL with SHA256SUMS.txt and .zip archives (overrides repo/version;
#                         https:// everywhere, or http://127.0.0.1 / http://localhost for tests)
#   PYROCLAST_DATA_DIR    default: %LOCALAPPDATA%\Pyroclast
#   PYROCLAST_BIN_DIR     default: %LOCALAPPDATA%\Pyroclast\bin
#   PYROCLAST_CHIP        manual target override, e.g. gfx1100, gfx110x, all
#   PYROCLAST_NO_MODIFY_PATH  1 to skip updating the user PATH

$DEFAULT_REPO = 'PaulichP/Pyroclast'

function Install-Pyroclast {
    [CmdletBinding()]
    param()

    $ErrorActionPreference = 'Stop'

    function Fail([string]$Message) { throw "Pyroclast installer: $Message" }
    function Write-Info([string]$Message) { Write-Host $Message }
    function Write-Warn([string]$Message) { Write-Warning $Message }

    function Test-SafeName([string]$Name) {
        if ([string]::IsNullOrEmpty($Name)) { return $false }
        if ($Name -notmatch '^[A-Za-z0-9._+-]+$') { return $false }
        if ($Name -match '\.\.') { return $false }
        return $true
    }

    function Get-Family([string]$Chip) {
        switch -Regex ($Chip) {
            '^gfx103[0-2]$' { return 'gfx103x' }
            '^gfx110[0-3]$' { return 'gfx110x' }
            '^gfx115[0-3]$' { return 'gfx115x' }
            '^gfx120[01]$' { return 'gfx120x' }
            default { return 'all' }
        }
    }

    function Get-GpuChip {
        try {
            $cmd = Get-Command amdgpu-arch -ErrorAction SilentlyContinue
            if ($cmd) {
                $raw = @(& $cmd.Source 2>$null) -join "`n"
                $found = @([regex]::Matches($raw, 'gfx[0-9a-f]+') | ForEach-Object { $_.Value })
                foreach ($c in $found) {
                    if ($c -match '^gfx(103[0-2]|110[0-3]|115[0-3]|120[01])$') { return $c }
                }
                if ($found.Count -gt 0) { return $found[0] }
            }
        } catch { }

        $names = @()
        try {
            $names = @(Get-CimInstance Win32_VideoController -ErrorAction Stop | ForEach-Object { [string]$_.Name })
        } catch {
            try {
                $names = @(Get-WmiObject Win32_VideoController -ErrorAction Stop | ForEach-Object { [string]$_.Name })
            } catch { }
        }
        foreach ($n in $names) {
            if ($n -match '(?i)\bRX\s*9\d{3}\b' -or $n -match '(?i)PRO\s+R9') { return 'gfx120x' }
            if ($n -match '(?i)\bRX\s*7\d{3}\b' -or $n -match '(?i)PRO\s+W7\d{3}') { return 'gfx110x' }
            if ($n -match '(?i)\bRX\s*6\d{3}\b' -or $n -match '(?i)PRO\s+W6\d{3}') { return 'gfx103x' }
        }
        return ''
    }

    function Invoke-Download([string]$Uri, [string]$OutFile) {
        if ($Uri -notmatch '^https://') {
            if ($Uri -notmatch '^http://(127\.0\.0\.1|localhost)(:\d+)?(/|$)') {
                Fail "Refusing non-HTTPS URL '${Uri}' (plain http is allowed only for 127.0.0.1 or localhost)."
            }
        }
        try {
            Invoke-WebRequest -UseBasicParsing -Uri $Uri -OutFile $OutFile -Headers @{ 'User-Agent' = 'pyroclast-installer' }
        } catch {
            Fail "Could not download ${Uri}: $($_.Exception.Message)"
        }
    }

    $Repo = if ($env:PYROCLAST_REPO) { $env:PYROCLAST_REPO } else { $DEFAULT_REPO }
    $VersionOverride = if ($env:PYROCLAST_VERSION) { $env:PYROCLAST_VERSION } else { '' }
    $Prerelease = if ($env:PYROCLAST_PRERELEASE) { $env:PYROCLAST_PRERELEASE } else { '0' }
    $FeedEnv = if ($env:PYROCLAST_FEED) { $env:PYROCLAST_FEED } else { '' }
    $ChipOverride = if ($env:PYROCLAST_CHIP) { $env:PYROCLAST_CHIP } else { '' }
    $NoModifyPath = ($env:PYROCLAST_NO_MODIFY_PATH -eq '1')

    $LocalAppData = if ($env:LOCALAPPDATA) { $env:LOCALAPPDATA } else { Join-Path $HOME 'AppData\Local' }
    $DataDir = if ($env:PYROCLAST_DATA_DIR) { $env:PYROCLAST_DATA_DIR } else { Join-Path $LocalAppData 'Pyroclast' }
    $BinDir = if ($env:PYROCLAST_BIN_DIR) { $env:PYROCLAST_BIN_DIR } else { Join-Path $LocalAppData 'Pyroclast\bin' }
    $DataDir = [System.IO.Path]::GetFullPath($DataDir).TrimEnd('\')
    $BinDir = [System.IO.Path]::GetFullPath($BinDir).TrimEnd('\')

    if ($ChipOverride) {
        if (-not (Test-SafeName $ChipOverride)) { Fail "Invalid PYROCLAST_CHIP value: $ChipOverride" }
        $Chip = $ChipOverride
        $ChipSource = 'PYROCLAST_CHIP'
    } else {
        $Chip = Get-GpuChip
        if ($Chip -and (-not (Test-SafeName $Chip))) { $Chip = '' }
        $ChipSource = 'detected'
    }

    # ------------------------------------------------------------------
    # Resolve the release feed
    # ------------------------------------------------------------------
    $Feed = ''
    $ResolvedTag = ''
    if ($FeedEnv) {
        # PYROCLAST_FEED overrides PYROCLAST_REPO / PYROCLAST_VERSION.
        if ($FeedEnv -match '\s') { Fail 'PYROCLAST_FEED contains whitespace.' }
        if ($FeedEnv -match '^https://.+') {
            # fine
        } elseif ($FeedEnv -match '^http://(127\.0\.0\.1|localhost)(:\d+)?(/.*)?$') {
            # local loopback test feed
        } elseif ($FeedEnv -match '^http://') {
            Fail 'PYROCLAST_FEED must use https:// for remote URLs (plain http is allowed only for 127.0.0.1 or localhost).'
        } else {
            Fail 'PYROCLAST_FEED must start with https:// (or http://127.0.0.1 / http://localhost for local testing).'
        }
        $Feed = $FeedEnv.TrimEnd('/')
    } else {
        if ($Repo -notmatch '^[^/\s]+/[^/\s]+$') { Fail "Invalid PYROCLAST_REPO value: $Repo (expected owner/name)." }
        if ($VersionOverride) {
            $ResolvedTag = $VersionOverride
        } else {
            if ($Prerelease -eq '1') {
                $apiUrl = "https://api.github.com/repos/$Repo/releases?per_page=1"
            } else {
                $apiUrl = "https://api.github.com/repos/$Repo/releases/latest"
            }
            $headers = @{
                'Accept'     = 'application/vnd.github+json'
                'User-Agent' = 'pyroclast-installer'
            }
            try {
                $release = Invoke-RestMethod -UseBasicParsing -Uri $apiUrl -Headers $headers
            } catch {
                Fail "Could not resolve the newest release of $Repo. Set PYROCLAST_VERSION (or PYROCLAST_FEED) and try again. $($_.Exception.Message)"
            }
            $first = @($release)[0]
            if ($first -and $first.tag_name) { $ResolvedTag = [string]$first.tag_name }
            if (-not $ResolvedTag) { Fail "Could not read tag_name from GitHub release metadata for $Repo. Set PYROCLAST_VERSION and try again." }
        }
        if (-not (Test-SafeName $ResolvedTag)) { Fail "Invalid release tag: $ResolvedTag" }
        $Feed = "https://github.com/$Repo/releases/download/$ResolvedTag"
    }

    $TempDir = $null
    try {
        $TempDir = Join-Path ([System.IO.Path]::GetTempPath()) ('pyroclast-install-' + [Guid]::NewGuid().ToString('N'))
        New-Item -ItemType Directory -Force -Path $TempDir | Out-Null

        # ------------------------------------------------------------------
        # Fetch and parse SHA256SUMS.txt
        # ------------------------------------------------------------------
        $SumFile = Join-Path $TempDir 'SHA256SUMS.txt'
        Write-Info "Fetching $Feed/SHA256SUMS.txt"
        Invoke-Download "$Feed/SHA256SUMS.txt" $SumFile
        if (-not (Test-Path -LiteralPath $SumFile) -or ((Get-Item -LiteralPath $SumFile).Length -eq 0)) {
            Fail "SHA256SUMS.txt from $Feed is empty."
        }

        $Entries = @()
        foreach ($line in [System.IO.File]::ReadAllLines($SumFile)) {
            $l = $line.TrimEnd("`r")
            if ($l -match '^([0-9a-fA-F]{64})\s+(.+)$') {
                $Entries += [pscustomobject]@{ Sha = $Matches[1]; Name = $Matches[2] }
            }
        }

        $AvailableTargets = @()
        foreach ($e in $Entries) {
            if ($e.Name -match '^pyroclast-.+-windows-x64-([A-Za-z0-9._+-]+)\.zip$') {
                $t = $Matches[1]
                if ($AvailableTargets -notcontains $t) { $AvailableTargets += $t }
            }
        }
        $AvailableText = if ($AvailableTargets.Count -gt 0) { $AvailableTargets -join ', ' } else { 'none' }

        $Candidates = @()
        if ($Chip) {
            foreach ($c in @($Chip, (Get-Family $Chip), 'all')) {
                if ($c -and ($Candidates -notcontains $c)) { $Candidates += $c }
            }
        } else {
            $Candidates = @('all')
        }

        $SelectedAsset = $null
        $SelectedTarget = $null
        foreach ($t in $Candidates) {
            $pattern = '^pyroclast-.+-windows-x64-' + [regex]::Escape($t) + '\.zip$'
            $hits = @($Entries | Where-Object { $_.Name -match $pattern })
            if ($hits.Count -eq 1) {
                $SelectedAsset = $hits[0].Name
                $SelectedTarget = $t
                break
            }
            if ($hits.Count -gt 1) {
                Fail "SHA256SUMS.txt lists more than one Windows archive for target '$t'."
            }
        }

        if (-not $SelectedAsset) {
            if ($Chip) {
                Fail "No Windows archive/checksum entry for $ChipSource '$Chip' (tried targets: $($Candidates -join ', ')). Available targets: $AvailableText. Set PYROCLAST_CHIP or choose a release with a matching build."
            } else {
                # Even if only one GPU-specific archive exists, never guess: it could be the wrong GPU family.
                Fail "No pyroclast-*-windows-x64-all.zip archive/checksum entry found in SHA256SUMS.txt and no GPU chip was detected. Available targets: $AvailableText. Set PYROCLAST_CHIP (for example gfx1100) to choose one."
            }
        }

        if (-not (Test-SafeName $SelectedAsset)) { Fail "Refusing unsafe archive filename from SHA256SUMS.txt: $SelectedAsset" }
        if ($SelectedAsset -match '^pyroclast-(.+)-windows-x64-([A-Za-z0-9._+-]+)\.zip$') {
            $AssetTag = $Matches[1]
            $AssetTarget = $Matches[2]
        } else {
            Fail "Unexpected Windows archive name in SHA256SUMS.txt: $SelectedAsset"
        }
        if ($AssetTarget -ne $SelectedTarget) { Fail "Unexpected Windows archive name in SHA256SUMS.txt: $SelectedAsset" }
        if (-not (Test-SafeName $AssetTag)) { Fail "Refusing unsafe release tag in archive filename: $SelectedAsset" }
        if ((-not $FeedEnv) -and $ResolvedTag -and ($AssetTag -ne $ResolvedTag)) {
            Fail "Release archive '$SelectedAsset' does not match resolved tag '$ResolvedTag'."
        }
        $Version = $AssetTag

        # ------------------------------------------------------------------
        # Look up and validate the checksum before downloading the archive
        # ------------------------------------------------------------------
        $shaEntries = @($Entries | Where-Object { $_.Name -ceq $SelectedAsset })
        if ($shaEntries.Count -eq 0) {
            Fail "No SHA-256 checksum found for $SelectedAsset in SHA256SUMS.txt; refusing to install unverified files."
        }
        if ($shaEntries.Count -gt 1) {
            Fail "More than one SHA-256 checksum found for $SelectedAsset in SHA256SUMS.txt."
        }
        $ExpectedSha = ([string]$shaEntries[0].Sha).ToLowerInvariant()
        if ($ExpectedSha -notmatch '^[0-9a-f]{64}$') {
            Fail "Malformed SHA-256 checksum for $SelectedAsset in SHA256SUMS.txt."
        }

        # ------------------------------------------------------------------
        # Download, verify, extract
        # ------------------------------------------------------------------
        $Archive = Join-Path $TempDir 'archive.zip'
        Write-Info "Downloading $SelectedAsset"
        Invoke-Download "$Feed/$SelectedAsset" $Archive

        $ActualSha = (Get-FileHash -Algorithm SHA256 -LiteralPath $Archive).Hash.ToLowerInvariant()
        if ($ActualSha -ne $ExpectedSha) {
            Fail "SHA-256 mismatch for $SelectedAsset: expected $ExpectedSha, got $ActualSha. Refusing to install."
        }
        Write-Info "Verified SHA-256 for $SelectedAsset"

        Add-Type -AssemblyName System.IO.Compression.FileSystem
        $zip = [System.IO.Compression.ZipFile]::OpenRead($Archive)
        try {
            foreach ($entry in $zip.Entries) {
                $n = $entry.FullName
                if ($n -eq '' -or $n -eq '.' -or $n -eq './') { continue }
                if ($n.StartsWith('/') -or $n.StartsWith('\') -or $n -match '^[A-Za-z]:' -or $n -match '(^|[\\/])\.\.([\\/]|$)') {
                    Fail "Refusing archive with unsafe path: $n"
                }
            }
        } finally {
            $zip.Dispose()
        }

        $ExtractDir = Join-Path $TempDir 'extract'
        New-Item -ItemType Directory -Force -Path $ExtractDir | Out-Null
        Expand-Archive -LiteralPath $Archive -DestinationPath $ExtractDir -Force
        $StagedExe = Join-Path $ExtractDir 'pyroclast.exe'
        if (-not (Test-Path -LiteralPath $StagedExe -PathType Leaf)) {
            Fail "Archive $SelectedAsset does not contain pyroclast.exe at its root."
        }

        # ------------------------------------------------------------------
        # Atomic install: binary, optional shim, install.json
        # ------------------------------------------------------------------
        $DestBinDir = Join-Path $DataDir 'bin'
        New-Item -ItemType Directory -Force -Path $DestBinDir, $BinDir | Out-Null
        $Exe = Join-Path $DestBinDir 'pyroclast.exe'
        $TempExe = Join-Path $DestBinDir ('.pyroclast.exe.tmp.' + [Guid]::NewGuid().ToString('N'))
        try {
            Copy-Item -LiteralPath $StagedExe -Destination $TempExe -Force
            Move-Item -LiteralPath $TempExe -Destination $Exe -Force
        } catch {
            if (Test-Path -LiteralPath $TempExe) { Remove-Item -LiteralPath $TempExe -Force -ErrorAction SilentlyContinue }
            Fail "Could not install pyroclast.exe to $Exe`: $($_.Exception.Message)"
        }

        $DestBinNorm = [System.IO.Path]::GetFullPath($DestBinDir).TrimEnd('\')
        if (-not [string]::Equals($BinDir, $DestBinNorm, [System.StringComparison]::OrdinalIgnoreCase)) {
            # Different BIN_DIR: add a small cmd shim that points at the real exe.
            $Shim = Join-Path $BinDir 'pyroclast.cmd'
            $ShimText = "@echo off`r`n`"$Exe`" %*`r`n"
            [System.IO.File]::WriteAllText($Shim, $ShimText, [System.Text.Encoding]::ASCII)
        }

        $InstallInfo = [ordered]@{
            version = $Version
            repo    = $Repo
            feed    = $Feed
            target  = $SelectedTarget
            asset   = $SelectedAsset
            managed = $true
        }
        $Json = ($InstallInfo | ConvertTo-Json)
        $JsonTmp = Join-Path $DataDir ('.install.json.tmp.' + [Guid]::NewGuid().ToString('N'))
        $Utf8NoBom = New-Object System.Text.UTF8Encoding -ArgumentList $false
        [System.IO.File]::WriteAllText($JsonTmp, $Json + [Environment]::NewLine, $Utf8NoBom)
        Move-Item -LiteralPath $JsonTmp -Destination (Join-Path $DataDir 'install.json') -Force

        # ------------------------------------------------------------------
        # Verify the installed binary can report its version (non-fatal)
        # ------------------------------------------------------------------
        try {
            $versionOutput = & $Exe --version 2>$null
            if ($LASTEXITCODE -eq 0) {
                $text = (@($versionOutput) -join ' ').Trim()
                Write-Info "Verified: $text"
            } else {
                Write-Warn "Could not run '$Exe --version' (non-fatal)."
            }
        } catch {
            Write-Warn "Could not run '$Exe --version' (non-fatal): $($_.Exception.Message)"
        }

        # ------------------------------------------------------------------
        # Friendly HIP runtime note
        # ------------------------------------------------------------------
        $runtime = @()
        foreach ($candidate in @(
            (Join-Path $DataDir 'rocm\bin\amdhip64_7.dll'),
            (Join-Path $DataDir 'rocm-10.2\bin\amdhip64_7.dll'),
            (Join-Path $env:SystemRoot 'System32\amdhip64_7.dll')
        )) {
            if ($candidate -and (Test-Path -LiteralPath $candidate)) { $runtime += $candidate }
        }
        if ($runtime.Count -eq 0) {
            Write-Info 'Note: No system HIP runtime was found; Pyroclast will download the minimal HIP runtime on first run.'
        }

        # ------------------------------------------------------------------
        # PATH: add BIN_DIR to the user PATH unless disabled
        # ------------------------------------------------------------------
        $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
        if (-not $userPath) { $userPath = '' }
        $pathParts = @($userPath -split ';' | Where-Object { $_ -ne '' })
        $onPath = $false
        foreach ($p in $pathParts) {
            if ([string]::Equals($p.TrimEnd('\'), $BinDir, [System.StringComparison]::OrdinalIgnoreCase)) {
                $onPath = $true
                break
            }
        }
        if ($NoModifyPath) {
            if (-not $onPath) {
                Write-Info "Note: $BinDir is not on your PATH. Add it, or run: $Exe"
            }
        } elseif (-not $onPath) {
            $newPath = if ($userPath.TrimEnd(';')) { $userPath.TrimEnd(';') + ';' + $BinDir } else { $BinDir }
            [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
            Write-Info "Added $BinDir to your user PATH (open a new terminal to use it)."
        }

        Write-Host 'Installed. Run: pyroclast'
    } finally {
        if ($TempDir -and (Test-Path -LiteralPath $TempDir)) {
            Remove-Item -LiteralPath $TempDir -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
}

Install-Pyroclast
