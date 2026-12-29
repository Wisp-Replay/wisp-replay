<#
.SYNOPSIS
    Packages closed-source Wisp Windows x64 release artifacts using 100% native Rust tooling
    (zero Inno Setup or third-party installer dependencies):
      - Portable zip bundle (`Wisp-v<Version>-win64.zip`)
      - Native Rust Windows Installer (`Wisp-Setup-v<Version>-win64.exe` via `wisp-setup`)
      - Matching MSVC debug symbols (`Wisp-v<Version>-win64-pdb.zip`, kept strictly private)
      - Combined public checksum manifest (`SHA256SUMS.txt`, exact 2 entries: installer + portable ZIP)
      - Closed-source release manifest (`release-manifest.v1.json`) with optional Ed25519 attestation JWS

    Production releases (`-ProductionRelease`) enforce:
      - Compile-time fail-closed `WISP_PRODUCTION_RELEASE=1`, `WISP_REQUIRE_AUTHENTICODE=1`,
        `WISP_EXPECTED_PUBLISHER`, and valid 32-byte `WISP_RELEASE_ED25519_PUBLIC_KEY_B64`.
      - Authenticode + RFC 3161 timestamp signing of staged `wisp.exe` & `wisp-maintenance.exe`
        PRIOR to ZIP assembly, followed by signing of `Wisp-Setup-v<Version>-win64.exe`.
      - Ed25519 `attestation_jws` signing covering final `installer_sha256`, `portable_sha256`,
        `channel`, `wave`, and `version` for BOTH `stable` and `beta` channels.
      - Non-signed / non-production preview builds default to `state: "draft"` (explicitly non-promotable).

.EXAMPLE
    pwsh -File scripts/package-release.ps1
    pwsh -File scripts/package-release.ps1 -Version 0.1.0 -Channel stable
    pwsh -File scripts/package-release.ps1 -Version 0.1.0-beta.1 -Channel beta -Wave wave-1
#>
param(
    [switch]$ProductionRelease,
    [switch]$SkipBuild,
    [switch]$SkipTests,
    [switch]$SkipInstaller,
    [switch]$RequireInstaller,
    [string]$Version = "",
    [ValidateSet("", "stable", "beta")]
    [string]$Channel = "",
    [string]$Wave = "",
    [ValidateSet("", "published", "withdrawn", "draft")]
    [string]$State = "",
    [string]$PublishedAt = "",
    [string]$SourceRevision = "",
    [string]$ReleaseNotesFile = "",
    [string]$ReleaseNotes = "",
    [string]$RollbackTo = "",
    [string]$AttestationJws = "",
    [switch]$SignAttestation,
    [string]$AttestationToolPath = "",
    [string]$AttestationKid = "",
    [string]$DistRoot = "",
    [string]$ExePathOverride = "",
    [string]$MaintenanceExePathOverride = "",
    [string]$InstallerPathOverride = "",
    [string]$TargetTriple = "x86_64-pc-windows-msvc",
    [scriptblock]$SignBinaryHook = $null,
    [string]$SignCommand = "",
    [switch]$RequireSigned,
    [string]$ExpectedPublisher = "",
    [switch]$SkipPayloadParity
)

$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $true
. (Join-Path $PSScriptRoot "authenticode-helpers.ps1")
$RepoRoot = Split-Path -Parent $PSScriptRoot
Push-Location $RepoRoot

function Get-WorkspaceVersion {
    param([string]$CargoTomlPath)
    $content = Get-Content -Path $CargoTomlPath -Raw
    if ($content -match '(?ms)\[workspace\.package\].*?^\s*version\s*=\s*"([^"]+)"') {
        return $Matches[1]
    }
    throw "Unable to read [workspace.package].version from $CargoTomlPath"
}

function ConvertTo-NumericQuadVersion {
    param([string]$SemVer)
    $core = ($SemVer -split '[-+]')[0]
    $parts = @($core.Split('.') | ForEach-Object {
        $n = 0
        if ([int]::TryParse($_, [ref]$n)) { $n } else { 0 }
    })
    while ($parts.Count -lt 4) { $parts += 0 }
    return "$($parts[0]).$($parts[1]).$($parts[2]).$($parts[3])"
}

function Strip-SingleVersionPrefix {
    param([string]$Raw, [string]$Label)
    $trimmed = $Raw.Trim()
    if ($trimmed -cmatch '^[vV]{2,}') {
        throw "${Label} must not have repeated leading 'v' prefixes: '$Raw'"
    }
    return ($trimmed -replace '^[vV]', '')
}

function Assert-ValidBareSemVer {
    param([string]$Candidate, [string]$Label)
    if ($Candidate -cnotmatch '^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-((?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*)(?:\.(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*))*))?$') {
        throw "Invalid SemVer for ${Label}: '$Candidate'"
    }
    foreach ($part in @([int]$Matches[1], [int]$Matches[2], [int]$Matches[3])) {
        if ($part -gt 65535) { throw "${Label} component exceeds Win32 PE limit (65535): '$Candidate'" }
    }
}

function Assert-ValidReleaseNotes {
    param([string]$Notes)
    if ($Notes -match '(?i)(https?://|ftp://|mailto:)') {
        throw "release_notes must be plain text / markdown bullets without URLs."
    }
    if ($Notes -match '<[A-Za-z/!][^>]*>') {
        throw "release_notes must not contain HTML tags."
    }
    if ($Notes -match '(?i)(cloudflarestorage|amazonaws\.com|s3\.)') {
        throw "release_notes must not reference internal object-storage URLs."
    }
}

function Resolve-GitHeadSha {
    $sha = (& git rev-parse HEAD 2>$null | Out-String).Trim().ToLowerInvariant()
    if ($LASTEXITCODE -ne 0 -or $sha -cnotmatch '^[0-9a-f]{40}$') {
        throw "Could not resolve 40-hex git HEAD SHA; pass -SourceRevision explicitly."
    }
    return $sha
}

function Invoke-CargoBuildBinary {
    param(
        [Parameter(Mandatory = $true)][string]$Package,
        [Parameter(Mandatory = $true)][string]$Bin,
        [Parameter(Mandatory = $true)][string]$TargetTriple
    )
    $cargoArgs = @("build", "--release", "--locked", "--target", $TargetTriple, "--message-format=json-render-diagnostics", "-p", $Package, "--bin", $Bin)
    $lines = & cargo @cargoArgs
    if ($LASTEXITCODE -ne 0) {
        throw "cargo $($cargoArgs -join ' ') failed with exit code $LASTEXITCODE"
    }
    $resolvedExe = $null
    foreach ($line in $lines) {
        if ([string]::IsNullOrWhiteSpace($line) -or -not $line.TrimStart().StartsWith('{')) {
            continue
        }
        try {
            $msg = $line | ConvertFrom-Json
            if ($msg.reason -eq "compiler-artifact" -and $msg.target.name -eq $Bin -and -not [string]::IsNullOrWhiteSpace($msg.executable)) {
                $resolvedExe = [string]$msg.executable
            }
        } catch {
            # Ignore non-JSON diagnostic text lines.
        }
    }
    if ([string]::IsNullOrWhiteSpace($resolvedExe) -or -not (Test-Path -LiteralPath $resolvedExe -PathType Leaf)) {
        throw "Unable to locate compiled binary '$Bin' from Cargo compiler-artifact JSON output."
    }
    return [System.IO.Path]::GetFullPath($resolvedExe)
}

function Invoke-CargoBuildExample {
    param(
        [Parameter(Mandatory = $true)][string]$Package,
        [Parameter(Mandatory = $true)][string]$Example,
        [Parameter(Mandatory = $true)][string]$TargetTriple
    )
    $cargoArgs = @("build", "--release", "--locked", "--target", $TargetTriple, "--message-format=json-render-diagnostics", "-p", $Package, "--example", $Example)
    $lines = & cargo @cargoArgs
    if ($LASTEXITCODE -ne 0) {
        throw "cargo $($cargoArgs -join ' ') failed with exit code $LASTEXITCODE"
    }
    $resolvedExe = $null
    foreach ($line in $lines) {
        if ([string]::IsNullOrWhiteSpace($line) -or -not $line.TrimStart().StartsWith('{')) {
            continue
        }
        try {
            $msg = $line | ConvertFrom-Json
            if ($msg.reason -eq "compiler-artifact" -and $msg.target.name -eq $Example -and -not [string]::IsNullOrWhiteSpace($msg.executable)) {
                $resolvedExe = [string]$msg.executable
            }
        } catch {
            # Ignore non-JSON diagnostic text lines.
        }
    }
    if ([string]::IsNullOrWhiteSpace($resolvedExe) -or -not (Test-Path -LiteralPath $resolvedExe -PathType Leaf)) {
        throw "Unable to locate compiled example '$Example' from Cargo compiler-artifact JSON output."
    }
    return [System.IO.Path]::GetFullPath($resolvedExe)
}

function Assert-EmbeddedSetupPayloadParity {
    param(
        [Parameter(Mandatory = $true)][string]$SetupExePath,
        [Parameter(Mandatory = $true)][string]$ExpectedVersion,
        [Parameter(Mandatory = $true)][string]$ExpectedZipSha256
    )
    $out = (& $SetupExePath --verify-payload-sha256 | Out-String)
    if ($LASTEXITCODE -ne 0) {
        throw "wisp-setup --verify-payload-sha256 failed (exit $LASTEXITCODE): $out"
    }
    $map = @{}
    foreach ($line in ($out -split "`r?`n")) {
        if ($line -match '^([a-z0-9_]+)=(.+)$') {
            $map[$Matches[1]] = $Matches[2].Trim()
        }
    }
    if ($map["version"] -cne $ExpectedVersion) {
        throw "wisp-setup embedded version mismatch: expected '$ExpectedVersion', got '$($map["version"])'"
    }
    if ($map["has_payload"] -cne "1") {
        throw "wisp-setup was built without an embedded release payload (has_payload=$($map["has_payload"]))"
    }
    if ($map["payload_sha256"] -cne $ExpectedZipSha256) {
        throw "wisp-setup embedded payload SHA-256 ($($map["payload_sha256"])) does not match actual release ZIP ($ExpectedZipSha256)"
    }
}

function Invoke-CheckedSignBinary {
    param(
        [Parameter(Mandatory = $true)][string]$BinaryPath,
        [scriptblock]$Hook = $null,
        [string]$Cmd = "",
        [bool]$VerifySigned = $false,
        [string]$ExpectedPub = ""
    )
    $global:LASTEXITCODE = 0
    if ($null -ne $Hook) {
        & $Hook $BinaryPath
    } elseif (-not [string]::IsNullOrWhiteSpace($Cmd)) {
        Assert-ValidSigningCommandConfig -SignCommand $Cmd
        # Invoke external signing command via pwsh/process without interpolating path into source code.
        $prevTarget = $env:WISP_SIGN_TARGET_PATH
        try {
            $env:WISP_SIGN_TARGET_PATH = [System.IO.Path]::GetFullPath($BinaryPath)
            & pwsh -NoProfile -Command $Cmd
        } finally {
            $env:WISP_SIGN_TARGET_PATH = $prevTarget
        }
    } else {
        throw "No signing hook or SignCommand supplied for '$BinaryPath'."
    }
    if ($LASTEXITCODE -ne 0) {
        throw "Signing step exited with code $LASTEXITCODE for '$BinaryPath'"
    }
    if ($VerifySigned) {
        Assert-AuthenticodeRfc3161File -Path $BinaryPath -ExpectedPublisher $ExpectedPub
    }
}

try {
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        $CargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
        if (Test-Path $CargoBin) {
            $env:PATH = "$CargoBin;$env:PATH"
        }
    }

    if ([string]::IsNullOrWhiteSpace($Version)) {
        $Version = Get-WorkspaceVersion (Join-Path $RepoRoot "Cargo.toml")
    }
    $Version = Strip-SingleVersionPrefix -Raw $Version -Label "Version"
    Assert-ValidBareSemVer -Candidate $Version -Label "Version"
    $NumericVersion = ConvertTo-NumericQuadVersion $Version

    if ([string]::IsNullOrWhiteSpace($Channel)) {
        $Channel = if ($Version.Contains('-')) { "beta" } else { "stable" }
    }
    if ($Channel -eq "stable") {
        if ($Version.Contains('-')) {
            throw "Stable channel version must not contain a prerelease suffix: '$Version'"
        }
        if (-not [string]::IsNullOrWhiteSpace($Wave)) {
            throw "Stable channel releases must not specify -Wave (got '$Wave')."
        }
    } else {
        if ([string]::IsNullOrWhiteSpace($Wave)) {
            $Wave = "wave-1"
        }
        if ($Wave -cmatch '[\r\n]' -or $Wave.Length -gt 32 -or $Wave -cnotmatch '^wave-[a-z0-9][a-z0-9-]*$') {
            throw "Invalid beta wave identifier '$Wave' (expected single-line <=32-char slug e.g. 'wave-1')."
        }
    }

    if ([string]::IsNullOrWhiteSpace($SourceRevision)) {
        $SourceRevision = Resolve-GitHeadSha
    } else {
        $SourceRevision = $SourceRevision.Trim().ToLowerInvariant()
        if ($SourceRevision -cnotmatch '^[0-9a-f]{40}$') {
            throw "SourceRevision must be a 40-character lowercase hex SHA: '$SourceRevision'"
        }
    }

    if ([string]::IsNullOrWhiteSpace($PublishedAt)) {
        $PublishedAt = [DateTime]::UtcNow.ToString("yyyy-MM-ddTHH:mm:ssZ", [Globalization.CultureInfo]::InvariantCulture)
    } else {
        Assert-ValidUtcIso8601 -Timestamp $PublishedAt -Label "PublishedAt"
    }

    if (-not [string]::IsNullOrWhiteSpace($RollbackTo)) {
        $RollbackTo = Strip-SingleVersionPrefix -Raw $RollbackTo -Label "RollbackTo"
        Assert-ValidBareSemVer -Candidate $RollbackTo -Label "RollbackTo"
    }

    if (-not [string]::IsNullOrWhiteSpace($AttestationJws)) {
        $AttestationJws = $AttestationJws.Trim()
        if ($AttestationJws -cnotmatch '^[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+$') {
            throw "AttestationJws must be a valid 3-segment compact JWS."
        }
    }

    if (-not [string]::IsNullOrWhiteSpace($ReleaseNotesFile) -and -not [string]::IsNullOrWhiteSpace($ReleaseNotes)) {
        throw "Pass either -ReleaseNotesFile or -ReleaseNotes, not both."
    }
    $ResolvedNotes = ""
    if (-not [string]::IsNullOrWhiteSpace($ReleaseNotesFile)) {
        if (-not (Test-Path -LiteralPath $ReleaseNotesFile -PathType Leaf)) {
            throw "ReleaseNotesFile not found: $ReleaseNotesFile"
        }
        $ResolvedNotes = (Get-Content -LiteralPath $ReleaseNotesFile -Raw -Encoding UTF8).Replace("`r`n", "`n").Trim()
    } elseif (-not [string]::IsNullOrWhiteSpace($ReleaseNotes)) {
        $ResolvedNotes = $ReleaseNotes.Replace("`r`n", "`n").Trim()
    } else {
        $ResolvedNotes = "- Wisp v$Version Windows x64 release."
    }
    Assert-ValidReleaseNotes -Notes $ResolvedNotes

    $HasSigner = ($null -ne $SignBinaryHook) -or (-not [string]::IsNullOrWhiteSpace($SignCommand))
    if (-not [string]::IsNullOrWhiteSpace($SignCommand)) {
        Assert-ValidSigningCommandConfig -SignCommand $SignCommand
    }
    if ($ProductionRelease) {
        $RequireSigned = $true
        $RequireInstaller = $true
        if ([string]::IsNullOrWhiteSpace($ExpectedPublisher)) {
            $ExpectedPublisher = if ($null -ne $env:WISP_EXPECTED_PUBLISHER) { $env:WISP_EXPECTED_PUBLISHER.Trim() } else { "" }
        }
        if ([string]::IsNullOrWhiteSpace($ExpectedPublisher)) {
            throw "-ProductionRelease requires a non-empty -ExpectedPublisher (or WISP_EXPECTED_PUBLISHER)."
        }
        if ([string]::IsNullOrWhiteSpace($env:WISP_RELEASE_ED25519_PUBLIC_KEY_B64)) {
            throw "-ProductionRelease requires WISP_RELEASE_ED25519_PUBLIC_KEY_B64 to be set."
        }
        if ([string]::IsNullOrWhiteSpace($AttestationJws) -and -not $SignAttestation) {
            $SignAttestation = $true
        }
        if ($SignAttestation -and [string]::IsNullOrWhiteSpace($env:WISP_RELEASE_ED25519_PRIVATE_KEY_B64)) {
            throw "-ProductionRelease requires WISP_RELEASE_ED25519_PRIVATE_KEY_B64 to sign release-manifest.v1.json attestation_jws."
        }
    }
    if ($RequireSigned -and -not $HasSigner) {
        throw "-RequireSigned requires -SignBinaryHook or -SignCommand to be provided."
    }

    # Unsigned local/preview builds default to explicit non-promotable `"draft"` state (`Finding 3`).
    if ([string]::IsNullOrWhiteSpace($State)) {
        $State = if ($RequireSigned -or $ProductionRelease) { "published" } else { "draft" }
    }

    # H8 / Round-6 #13: Standalone `-State published` MUST NEVER emit an unsigned or unattested
    # manifest! Require full Authenticode signing, publisher identity, pinned Ed25519 verifying
    # key, AND Ed25519 attestation (`-SignAttestation` or `-AttestationJws`).
    if ($State -ceq "published") {
        $RequireSigned = $true
        $RequireInstaller = $true
        if ([string]::IsNullOrWhiteSpace($ExpectedPublisher)) {
            $ExpectedPublisher = if ($null -ne $env:WISP_EXPECTED_PUBLISHER) { $env:WISP_EXPECTED_PUBLISHER.Trim() } else { "" }
        }
        if (-not $HasSigner) {
            throw "Refusing to emit a manifest with -State published without Authenticode signing (-SignBinaryHook or -SignCommand). Use -State draft for unsigned local previews."
        }
        if ([string]::IsNullOrWhiteSpace($ExpectedPublisher)) {
            throw "Refusing to emit a manifest with -State published without -ExpectedPublisher (or WISP_EXPECTED_PUBLISHER)."
        }
        if ([string]::IsNullOrWhiteSpace($env:WISP_RELEASE_ED25519_PUBLIC_KEY_B64)) {
            throw "Refusing to emit a manifest with -State published without WISP_RELEASE_ED25519_PUBLIC_KEY_B64."
        }
        if (-not $SignAttestation -and [string]::IsNullOrWhiteSpace($AttestationJws)) {
            throw "Refusing to emit a manifest with -State published without Ed25519 attestation (-SignAttestation or -AttestationJws). Use -State draft for unattested local previews."
        }
        if ($SignAttestation -and [string]::IsNullOrWhiteSpace($env:WISP_RELEASE_ED25519_PRIVATE_KEY_B64)) {
            throw "Refusing to emit a manifest with -State published and -SignAttestation without WISP_RELEASE_ED25519_PRIVATE_KEY_B64."
        }
    }

    # H8: Production & promotable modes MUST compile fresh verified binaries under the enforced
    # build-script policy — never allow -SkipBuild, binary overrides, installer skips, or parity skips!
    $IsPromotable = $ProductionRelease -or $RequireSigned -or ($State -ceq "published")
    if ($IsPromotable) {
        if ($SkipBuild) {
            throw "Promotable / production packaging (-ProductionRelease, -RequireSigned, or -State published) forbids -SkipBuild."
        }
        if ($SkipInstaller -or $SkipPayloadParity) {
            throw "Promotable / production packaging forbids -SkipInstaller and -SkipPayloadParity."
        }
        if (-not [string]::IsNullOrWhiteSpace($ExePathOverride) -or
            -not [string]::IsNullOrWhiteSpace($MaintenanceExePathOverride) -or
            -not [string]::IsNullOrWhiteSpace($InstallerPathOverride)) {
            throw "Promotable / production packaging forbids -ExePathOverride, -MaintenanceExePathOverride, and -InstallerPathOverride."
        }
    }

    Write-Host "==> Packaging Wisp v$Version (channel=$Channel, state=$State, production=$ProductionRelease, numeric=$NumericVersion)" -ForegroundColor Cyan

    if (-not $SkipTests) {
        Write-Host "==> Running workspace tests..." -ForegroundColor Cyan
        cargo test --workspace --locked
        if ($LASTEXITCODE -ne 0) { throw "cargo test failed" }
    }

    $BuiltWispExe = $null
    $BuiltMaintExe = $null
    $prevProdEnv = $env:WISP_PRODUCTION_RELEASE
    $prevReqAuth = $env:WISP_REQUIRE_AUTHENTICODE
    $prevExpPub = $env:WISP_EXPECTED_PUBLISHER
    try {
        if ($ProductionRelease) {
            $env:WISP_PRODUCTION_RELEASE = "1"
        }
        if ($RequireSigned) {
            $env:WISP_REQUIRE_AUTHENTICODE = "1"
            if (-not [string]::IsNullOrWhiteSpace($ExpectedPublisher)) {
                $env:WISP_EXPECTED_PUBLISHER = $ExpectedPublisher.Trim()
            }
        }
        if (-not $SkipBuild) {
            Write-Host "==> Building release binary (wisp.exe) for $TargetTriple..." -ForegroundColor Cyan
            $BuiltWispExe = Invoke-CargoBuildBinary -Package "replay-app" -Bin "wisp" -TargetTriple $TargetTriple

            Write-Host "==> Building native maintenance helper (wisp-maintenance.exe) for $TargetTriple..." -ForegroundColor Cyan
            $prevMaintVer = $env:WISP_SETUP_VERSION
            try {
                $env:WISP_SETUP_VERSION = $Version
                $BuiltMaintExe = Invoke-CargoBuildBinary -Package "wisp-maintenance" -Bin "wisp-maintenance" -TargetTriple $TargetTriple
            } finally {
                $env:WISP_SETUP_VERSION = $prevMaintVer
            }
        }
    } finally {
        $env:WISP_PRODUCTION_RELEASE = $prevProdEnv
        $env:WISP_REQUIRE_AUTHENTICODE = $prevReqAuth
        $env:WISP_EXPECTED_PUBLISHER = $prevExpPub
    }

    $ExePath = if (-not [string]::IsNullOrWhiteSpace($ExePathOverride)) {
        $ExePathOverride
    } elseif (-not [string]::IsNullOrWhiteSpace($BuiltWispExe)) {
        $BuiltWispExe
    } else {
        Join-Path $RepoRoot "target\$TargetTriple\release\wisp.exe"
    }
    $MaintExePath = if (-not [string]::IsNullOrWhiteSpace($MaintenanceExePathOverride)) {
        $MaintenanceExePathOverride
    } elseif (-not [string]::IsNullOrWhiteSpace($BuiltMaintExe)) {
        $BuiltMaintExe
    } else {
        Join-Path (Split-Path -Parent $ExePath) "wisp-maintenance.exe"
    }
    $PdbPath = Join-Path (Split-Path -Parent $ExePath) "wisp.pdb"
    $MaintPdbPath = Join-Path (Split-Path -Parent $MaintExePath) "wisp_maintenance.pdb"
    if (-not (Test-Path -LiteralPath $ExePath -PathType Leaf)) {
        throw "Release binary not found at $ExePath"
    }
    if (-not (Test-Path -LiteralPath $MaintExePath -PathType Leaf)) {
        throw "Native maintenance helper binary not found at $MaintExePath"
    }

    if ([string]::IsNullOrWhiteSpace($ExePathOverride)) {
        $CliVersion = (& $ExePath --version | Out-String).Trim()
        if ($LASTEXITCODE -ne 0 -or $CliVersion -cne "wisp $Version") {
            throw "wisp.exe --version ('$CliVersion', exit $LASTEXITCODE) did not match expected exact 'wisp $Version'"
        }
        Write-Host "    Binary reports: $CliVersion" -ForegroundColor DarkGray
    }
    if ([string]::IsNullOrWhiteSpace($MaintenanceExePathOverride)) {
        $MaintCliVer = (& $MaintExePath --version | Out-String).Trim()
        if ($LASTEXITCODE -ne 0 -or $MaintCliVer -cne "wisp-maintenance $Version") {
            throw "wisp-maintenance.exe --version ('$MaintCliVer', exit $LASTEXITCODE) did not match expected 'wisp-maintenance $Version'"
        }
    }

    if ([string]::IsNullOrWhiteSpace($DistRoot)) {
        $DistRoot = Join-Path $RepoRoot "dist"
    }
    $BundleName = "Wisp-v$Version-win64"
    $StageDir = Join-Path $DistRoot $BundleName
    $ZipPath = Join-Path $DistRoot "$BundleName.zip"
    $PdbZipPath = Join-Path $DistRoot "$BundleName-pdb.zip"
    $InstallerName = "Wisp-Setup-v$Version-win64.exe"
    $InstallerPath = Join-Path $DistRoot $InstallerName
    $SumsPath = Join-Path $DistRoot "SHA256SUMS.txt"
    $ManifestPath = Join-Path $DistRoot "release-manifest.v1.json"

    New-Item -ItemType Directory -Force -Path $DistRoot | Out-Null
    foreach ($old in @($StageDir, $ZipPath, $PdbZipPath, $InstallerPath, $ManifestPath)) {
        if (Test-Path $old) { Remove-Item -Recurse -Force $old }
    }
    New-Item -ItemType Directory -Force -Path $StageDir | Out-Null

    $StagedWispExe = Join-Path $StageDir "wisp.exe"
    $StagedMaintExe = Join-Path $StageDir "wisp-maintenance.exe"
    Copy-Item -LiteralPath $ExePath -Destination $StagedWispExe -ErrorAction Stop
    Copy-Item -LiteralPath $MaintExePath -Destination $StagedMaintExe -ErrorAction Stop
    if ($HasSigner) {
        Write-Host "==> Signing staged wisp.exe and wisp-maintenance.exe prior to ZIP assembly..." -ForegroundColor Cyan
        Invoke-CheckedSignBinary -BinaryPath $StagedWispExe -Hook $SignBinaryHook -Cmd $SignCommand -VerifySigned:$RequireSigned -ExpectedPub $ExpectedPublisher
        Invoke-CheckedSignBinary -BinaryPath $StagedMaintExe -Hook $SignBinaryHook -Cmd $SignCommand -VerifySigned:$RequireSigned -ExpectedPub $ExpectedPublisher
    }
    $LicenseSrc = Join-Path $RepoRoot "LICENSE"
    if (-not (Test-Path -LiteralPath $LicenseSrc -PathType Leaf)) {
        throw "Required LICENSE file missing at $LicenseSrc"
    }
    Copy-Item -LiteralPath $LicenseSrc -Destination (Join-Path $StageDir "LICENSE") -ErrorAction Stop

    $Readme = (@'
Wisp (v__VERSION__) — Zero-Bloat Windows 10/11 Instant Replay Recorder
====================================================================

Quick Start
-----------
1. Portable zip: extract this folder anywhere (no installer or admin rights required).
   Installer: run Wisp-Setup-v__VERSION__-win64.exe (native per-user installer, no admin required; Windows 10 22H2+ / Windows 11).
2. Launch `wisp.exe` to start Wisp Instant Replay in the system tray.
3. Press `Alt+X` in-game or on desktop to toggle the zero-injection Minimal HUD.
4. Click `Settings` (or right-click the tray icon -> Settings / Library) to open
   the native Direct3D 11 Wisp Settings & Library window. Closing that window
   reclaims 100% of UI memory immediately while recording continues.

Default Keybinds (all customizable or disabled in Settings -> Keybinds)
-----------------------------------------------------------------------
- Save Long Clip:       Ctrl+Shift+F10
- Save Short Clip:      Ctrl+Shift+F9
- Continuous Recording: Ctrl+Shift+F8
- Toggle HUD:           Alt+X
- Live MALD Overlay:    Alt+C (Alt+Shift+C to lock/unlock click-through)
- Screenshot:           Ctrl+Shift+F11
- Bookmark Moment:      Ctrl+Shift+B

Highlights
----------
- Direct NVIDIA NVENC + automatic AMD AMF / Intel QSV hardware encoding (H.264, HEVC, AV1)
- 10-bit HDR capture & hardware recording
- Built-in dual-source audio (System + Mic, Push-to-Talk, RNNoise noise suppression, separate tracks)
- Low-overhead ring buffer (RAM-only default with 0 B/s idle SSD writes for <=60s buffers; optional disk-spooled low-RAM mode for 3–20 min buffers)
- Native Direct3D 11 Settings & Library UI (zero Electron, 0 MB idle UI memory when closed)
- Built-in Clip Video Player, Lossless Trimmer, Favourites, Custom Folders & Auto-Cleanup
- Verified instant in-app updates & patch notes (Settings -> App Settings)
- VALORANT: Offline `.vrf` MALD analysis, Live Replay Overlay, Auto-Clipping, Aim Trace, 2D Tactical Map & Trends
- Counter-Strike 2 (Beta): Official Valve GSI auto-clipping & `.dem` MALD analysis

Changelog & Community
---------------------
- Website & Downloads: https://wispreplay.com/download
- Changelog: https://wispreplay.com/changelog
- Account & Beta Dashboard: https://app.wispreplay.com/dashboard
- Discord Community: https://discord.gg/mf5Be7eR25

Hardware Encoder Check (NVIDIA / AMD / Intel)
---------------------------------------------
Double-click `run-encoder-check.bat` to run a 1-second hardware encoder capability check.

Reporting Issues / Feedback
---------------------------
Open Settings -> Diagnostics & Logs -> click "EXPORT DIAGNOSTICS .ZIP".
The bundle automatically scrubs your username, emails, and tokens before zipping.
Share it in Discord (https://discord.gg/mf5Be7eR25).
'@).Replace('__VERSION__', $Version)
    Set-Content -Path (Join-Path $StageDir "README.txt") -Value $Readme -Encoding UTF8

    $CheckBat = @"
@echo off
title Wisp Hardware Encoder Parity Check
echo Running Wisp hardware encoder parity probe...
echo.
"%~dp0wisp.exe" encoder-probe
echo.
pause
"@
    Set-Content -Path (Join-Path $StageDir "run-encoder-check.bat") -Value $CheckBat -Encoding ASCII

    Write-Host "==> Creating portable archive ($BundleName.zip)..." -ForegroundColor Cyan
    Compress-Archive -Path (Join-Path $StageDir "*") -DestinationPath $ZipPath -CompressionLevel Optimal
    $ZipHash = (Get-FileHash -Algorithm SHA256 -LiteralPath $ZipPath).Hash.ToLowerInvariant()

    $HasInstaller = $false
    $SetupPdbPath = $null
    if (-not [string]::IsNullOrWhiteSpace($InstallerPathOverride)) {
        if (-not (Test-Path -LiteralPath $InstallerPathOverride -PathType Leaf)) {
            throw "InstallerPathOverride not found: $InstallerPathOverride"
        }
        Copy-Item -LiteralPath $InstallerPathOverride -Destination $InstallerPath -Force -ErrorAction Stop
        if ($HasSigner) {
            Invoke-CheckedSignBinary -BinaryPath $InstallerPath -Hook $SignBinaryHook -Cmd $SignCommand -VerifySigned:$RequireSigned -ExpectedPub $ExpectedPublisher
        }
        if (-not $SkipPayloadParity) {
            Assert-EmbeddedSetupPayloadParity -SetupExePath $InstallerPath -ExpectedVersion $Version -ExpectedZipSha256 $ZipHash
        }
        $HasInstaller = $true
    } elseif (-not $SkipInstaller) {
        Write-Host "==> Building native Rust Windows installer ($InstallerName) via wisp-setup for $TargetTriple..." -ForegroundColor Cyan
        $prevZipEnv = $env:WISP_SETUP_PAYLOAD_ZIP
        $prevVerEnv = $env:WISP_SETUP_VERSION
        $prevProd2 = $env:WISP_PRODUCTION_RELEASE
        $prevReqAuth2 = $env:WISP_REQUIRE_AUTHENTICODE
        $prevExpPub2 = $env:WISP_EXPECTED_PUBLISHER
        $BuiltSetup = $null
        try {
            $env:WISP_SETUP_PAYLOAD_ZIP = [System.IO.Path]::GetFullPath($ZipPath)
            $env:WISP_SETUP_VERSION = $Version
            if ($ProductionRelease) {
                $env:WISP_PRODUCTION_RELEASE = "1"
            }
            if ($RequireSigned) {
                $env:WISP_REQUIRE_AUTHENTICODE = "1"
                if (-not [string]::IsNullOrWhiteSpace($ExpectedPublisher)) {
                    $env:WISP_EXPECTED_PUBLISHER = $ExpectedPublisher.Trim()
                }
            }
            $BuiltSetup = Invoke-CargoBuildBinary -Package "wisp-setup" -Bin "wisp-setup" -TargetTriple $TargetTriple
        } finally {
            $env:WISP_SETUP_PAYLOAD_ZIP = $prevZipEnv
            $env:WISP_SETUP_VERSION = $prevVerEnv
            $env:WISP_PRODUCTION_RELEASE = $prevProd2
            $env:WISP_REQUIRE_AUTHENTICODE = $prevReqAuth2
            $env:WISP_EXPECTED_PUBLISHER = $prevExpPub2
        }
        Copy-Item -LiteralPath $BuiltSetup -Destination $InstallerPath -Force -ErrorAction Stop
        if ($HasSigner) {
            Write-Host "==> Signing native installer ($InstallerName)..." -ForegroundColor Cyan
            Invoke-CheckedSignBinary -BinaryPath $InstallerPath -Hook $SignBinaryHook -Cmd $SignCommand -VerifySigned:$RequireSigned -ExpectedPub $ExpectedPublisher
        }
        # Independent embedded-payload parity gate (`M10`, `M22`) run AFTER signing.
        if (-not $SkipPayloadParity) {
            Assert-EmbeddedSetupPayloadParity -SetupExePath $InstallerPath -ExpectedVersion $Version -ExpectedZipSha256 $ZipHash
        }
        $HasInstaller = $true
        $CandidateSetupPdb = Join-Path (Split-Path -Parent $BuiltSetup) "wisp_setup.pdb"
        if (Test-Path -LiteralPath $CandidateSetupPdb -PathType Leaf) {
            $SetupPdbPath = $CandidateSetupPdb
        }
    } elseif ($RequireInstaller) {
        throw "-RequireInstaller cannot be combined with -SkipInstaller."
    }

    $PdbFiles = New-Object System.Collections.Generic.List[string]
    if (Test-Path -LiteralPath $PdbPath -PathType Leaf) { $PdbFiles.Add($PdbPath) }
    if (Test-Path -LiteralPath $MaintPdbPath -PathType Leaf) { $PdbFiles.Add($MaintPdbPath) }
    if ($SetupPdbPath) { $PdbFiles.Add($SetupPdbPath) }
    $HasPdb = $PdbFiles.Count -gt 0
    if ($HasPdb) {
        Write-Host "==> Archiving private debug symbols ($BundleName-pdb.zip)..." -ForegroundColor Cyan
        Compress-Archive -Path $PdbFiles.ToArray() -DestinationPath $PdbZipPath -CompressionLevel Optimal
    }

    # Closed-source public SHA256SUMS.txt: exact 2 ordered entries (installer + portable ZIP).
    $HashLines = New-Object System.Collections.Generic.List[string]
    $InstHash = $null
    if ($HasInstaller) {
        $InstHash = (Get-FileHash -Algorithm SHA256 -LiteralPath $InstallerPath).Hash.ToLowerInvariant()
        $HashLines.Add("$InstHash  $InstallerName")
    }
    $HashLines.Add("$ZipHash  $BundleName.zip")

    $Utf8NoBom = [System.Text.UTF8Encoding]::new($false)
    [System.IO.File]::WriteAllText($SumsPath, (($HashLines -join "`n") + "`n"), $Utf8NoBom)
    $SumsHash = (Get-FileHash -Algorithm SHA256 -LiteralPath $SumsPath).Hash.ToLowerInvariant()

    if ($HasInstaller) {
        $ManifestObj = [ordered]@{
            schema_version  = 1
            channel         = $Channel
            wave            = if ($Channel -eq "beta") { $Wave } else { $null }
            state           = $State
            version         = $Version
            published_at    = $PublishedAt
            source_revision = $SourceRevision
            installer       = [ordered]@{
                name   = $InstallerName
                sha256 = $InstHash
            }
            portable_zip    = [ordered]@{
                name   = "$BundleName.zip"
                sha256 = $ZipHash
            }
            checksums       = [ordered]@{
                name   = "SHA256SUMS.txt"
                sha256 = $SumsHash
            }
            release_notes   = $ResolvedNotes
            rollback_to     = if ([string]::IsNullOrWhiteSpace($RollbackTo)) { $null } else { $RollbackTo }
            attestation_jws = if ([string]::IsNullOrWhiteSpace($AttestationJws)) { $null } else { $AttestationJws }
        }
        $ManifestJson = ($ManifestObj | ConvertTo-Json -Depth 6).Replace("`r`n", "`n") + "`n"
        $TempManifestPath = "$ManifestPath.tmp-$PID-$([Guid]::NewGuid().ToString('N').Substring(0, 8))"
        $NeedsAttestationVerify = ($State -ceq "published") -or $SignAttestation -or (-not [string]::IsNullOrWhiteSpace($AttestationJws))
        try {
            [System.IO.File]::WriteAllText($TempManifestPath, $ManifestJson, $Utf8NoBom)

            $attExe = $null
            if ($SignAttestation -or $NeedsAttestationVerify) {
                $attExe = if (-not [string]::IsNullOrWhiteSpace($AttestationToolPath)) {
                    $AttestationToolPath
                } else {
                    Invoke-CargoBuildExample -Package "wisp-install-common" -Example "release_attestation" -TargetTriple $TargetTriple
                }
            }

            if ($SignAttestation) {
                Write-Host "==> Signing Ed25519 release attestation JWS for final $Channel hashes..." -ForegroundColor Cyan
                $attArgs = @("sign", "--manifest", $TempManifestPath, "--in-place")
                if (-not [string]::IsNullOrWhiteSpace($AttestationKid)) {
                    $attArgs += @("--kid", $AttestationKid.Trim())
                }
                & $attExe @attArgs | Out-Null
                if ($LASTEXITCODE -ne 0) {
                    throw "Failed signing Ed25519 release attestation for '$TempManifestPath' (exit $LASTEXITCODE)."
                }
            }

            # Round-7 Medium #3 / H8: Cryptographically verify ANY signed, published, or externally
            # supplied attestation JWS against final artifact digests + channel/wave/version claims
            # at the temporary path BEFORE exposing `release-manifest.v1.json`!
            if ($NeedsAttestationVerify) {
                $VerifyPubKey = if ($null -ne $env:WISP_RELEASE_ED25519_PUBLIC_KEY_B64) {
                    $env:WISP_RELEASE_ED25519_PUBLIC_KEY_B64.Trim()
                } else {
                    ""
                }
                if ([string]::IsNullOrWhiteSpace($VerifyPubKey)) {
                    throw "Refusing to emit an attested or published manifest without WISP_RELEASE_ED25519_PUBLIC_KEY_B64 for cryptographic verification."
                }
                Write-Host "==> Cryptographically verifying Ed25519 release attestation before publishing manifest..." -ForegroundColor Cyan
                $verArgs = @(
                    "verify",
                    "--manifest", $TempManifestPath,
                    "--public-key-b64", $VerifyPubKey,
                    "--expected-channel", $Channel,
                    "--expected-version", $Version,
                    "--expected-installer-sha256", $InstHash,
                    "--expected-portable-sha256", $ZipHash
                )
                if ($Channel -ceq "beta") {
                    $verArgs += @("--expected-wave", $Wave)
                }
                if (-not [string]::IsNullOrWhiteSpace($AttestationKid)) {
                    $verArgs += @("--kid", $AttestationKid.Trim())
                }
                if ($State -cne "published") {
                    $verArgs += @("--allow-non-published")
                }
                & $attExe @verArgs | Out-Null
                if ($LASTEXITCODE -ne 0) {
                    throw "Cryptographic Ed25519 attestation verification failed for '$TempManifestPath' (exit $LASTEXITCODE); refusing to publish release-manifest.v1.json."
                }
            }

            Move-Item -LiteralPath $TempManifestPath -Destination $ManifestPath -Force -ErrorAction Stop
        } finally {
            if (Test-Path -LiteralPath $TempManifestPath -PathType Leaf) {
                Remove-Item -LiteralPath $TempManifestPath -Force -ErrorAction SilentlyContinue
            }
        }
    } else {
        Write-Warning "Skipped release-manifest.v1.json emission because installer was skipped."
    }

    # Keep private symbols and loose staged EXE digests strictly out of public SHA256SUMS.txt.
    $PrivateSumsPath = Join-Path $DistRoot "SHA256SUMS.private.txt"
    $PrivateLines = New-Object System.Collections.Generic.List[string]
    $ExeHash = (Get-FileHash -Algorithm SHA256 -LiteralPath (Join-Path $StageDir "wisp.exe")).Hash.ToLowerInvariant()
    $PrivateLines.Add("$ExeHash  $BundleName/wisp.exe")
    if ($HasPdb) {
        $PdbHash = (Get-FileHash -Algorithm SHA256 -LiteralPath $PdbZipPath).Hash.ToLowerInvariant()
        $PrivateLines.Add("$PdbHash  $BundleName-pdb.zip")
    }
    [System.IO.File]::WriteAllText($PrivateSumsPath, (($PrivateLines -join "`n") + "`n"), $Utf8NoBom)

    $ExeMb = [math]::Round((Get-Item $ExePath).Length / 1MB, 2)
    $ZipMb = [math]::Round((Get-Item $ZipPath).Length / 1MB, 2)
    Write-Host ""
    Write-Host "Packaged closed-source Wisp v$Version release artifacts successfully!" -ForegroundColor Green
    Write-Host "  Binary:    $ExePath ($ExeMb MB)"
    Write-Host "  Portable:  $ZipPath ($ZipMb MB)"
    if ($HasInstaller) {
        $InstMb = [math]::Round((Get-Item $InstallerPath).Length / 1MB, 2)
        Write-Host "  Installer: $InstallerPath ($InstMb MB — native Rust wisp-setup)"
        Write-Host "  Manifest:  $ManifestPath (channel=$Channel, state=$State)"
    }
    if ($HasPdb) {
        $PdbMb = [math]::Round((Get-Item $PdbZipPath).Length / 1MB, 2)
        Write-Host "  Symbols:   $PdbZipPath ($PdbMb MB — private only)"
    }
    Write-Host "  SHA256:    $SumsPath"
}
finally {
    Pop-Location
}
