<##
.SYNOPSIS
    Verifies a staged closed-source Wisp Windows package without signing, publishing, or installing it.

    Enforces the closed-source release contract:
      - Strict UTF-8 (no BOM), LF-only SHA256SUMS.txt with lowercase hex and exact 2 ordered entries
        (Wisp-Setup-v{version}-win64.exe, Wisp-v{version}-win64.zip), rejecting source archives,
        missing, extra, duplicate, PDB, or loose-EXE lines.
      - Strict validation of release-manifest.v1.json (automatic when present; mandatory with
        -RequireManifest): schema_version=1, channel/wave/state/version/published_at/source_revision,
        exact artifact names & SHA-256 parity with files & SHA256SUMS.txt, forbidden source_archive
        rejection, and plain-text release_notes guardrails (no URLs, HTML, or internal storage paths).
      - Strict portable ZIP allowlist (no backslashes, no normalized duplicates, no traversal, no PDBs).
      - Byte-for-byte SHA-256 parity between staged wisp.exe and wisp.exe inside the portable ZIP
        (when staged executables are present).
      - PE x64 header & VersionInfo validation (unless -SkipPeCheck is used for inert synthetic fixtures).
      - Authenticode + RFC 3161 timestamp + publisher verification AND Ed25519 cryptographic release
        attestation verification ALWAYS run BEFORE executing any artifact (`Finding 3`).
      - `-NoExecute` performs strictly static read-only verification with ZERO execution of any
        release binary, suitable for credential-bearing publish jobs (`Findings 3 & 16`).
##>
param(
    [Parameter(Mandatory = $true)]
    [string]$DistRoot,
    [Parameter(Mandatory = $true)]
    [string]$Version,
    [string]$ExpectedInstallerSha256 = "",
    [string]$ExpectedPortableSha256 = "",
    [string]$ExpectedSumsSha256 = "",
    [string]$ExpectedManifestSha256 = "",
    [switch]$RequireManifest,
    [switch]$RequirePublishedState,
    [ValidateSet("", "stable", "beta")]
    [string]$ExpectedChannel = "",
    [string]$ExpectedWave = "",
    [switch]$RequireAuthenticode,
    [string]$ExpectedPublisher = "",
    [string]$ExpectedPublisherThumbprint = "",
    [string]$ExpectedPublisherSubject = "",
    [switch]$RequireAttestation,
    [string]$ExpectedAttestationPublicKeyB64 = "",
    [string]$ExpectedAttestationKid = "",
    [string]$AttestationVerifierPath = "",
    [switch]$SkipExternalVerifier,
    [switch]$SkipPeCheck,
    [switch]$SkipPayloadParity,
    [switch]$VerifyCliVersion,
    [switch]$NoExecute
)

$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $true
. (Join-Path $PSScriptRoot "authenticode-helpers.ps1")

if (($RequireAuthenticode -or $RequireAttestation -or $RequirePublishedState) -and ($SkipPeCheck -or $SkipPayloadParity)) {
    throw "-SkipPeCheck and -SkipPayloadParity are forbidden when -RequireAuthenticode, -RequireAttestation, or -RequirePublishedState is set."
}
if ($NoExecute -and $VerifyCliVersion) {
    throw "-VerifyCliVersion cannot be combined with -NoExecute."
}
# M6: Every manifest-dependent requirement implies `-RequireManifest = $true` so a missing manifest
# can NEVER silently bypass published-state, channel, wave, or attestation gates!
if ($RequireAttestation -or $RequirePublishedState -or
    -not [string]::IsNullOrWhiteSpace($ExpectedChannel) -or
    -not [string]::IsNullOrWhiteSpace($ExpectedWave) -or
    -not [string]::IsNullOrWhiteSpace($ExpectedManifestSha256)) {
    $RequireManifest = $true
}
# H7: `-SkipExternalVerifier` allows a credential-bearing publish job to perform 100% in-process
# static/Authenticode/SHA-256 verification (ZERO child .exe execution), strictly conditioned on
# `-NoExecute` AND pinned SHA-256 digests produced by an independent credential-free verification job.
if ($SkipExternalVerifier) {
    if (-not $NoExecute) {
        throw "-SkipExternalVerifier requires -NoExecute."
    }
    foreach ($pinSpec in @(
        @{ Name = "ExpectedInstallerSha256"; Val = $ExpectedInstallerSha256 },
        @{ Name = "ExpectedPortableSha256";  Val = $ExpectedPortableSha256 },
        @{ Name = "ExpectedSumsSha256";      Val = $ExpectedSumsSha256 }
    )) {
        if ([string]::IsNullOrWhiteSpace($pinSpec.Val) -or $pinSpec.Val.Trim().ToLowerInvariant() -cnotmatch '^[0-9a-f]{64}$') {
            throw "-SkipExternalVerifier requires valid 64-hex -$($pinSpec.Name) from an independent credential-free verification job."
        }
    }
}

$trimmedVersion = $Version.Trim()
if ($trimmedVersion -cmatch '^[vV]{2,}') {
    throw "Version must not have repeated leading 'v' prefixes: '$Version'"
}
$version = $trimmedVersion -replace '^[vV]', ''
$semverRegex = '^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-((?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*)(?:\.(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*))*))?$'
if ($version -cnotmatch $semverRegex) {
    throw "Invalid SemVer release version: '$Version'"
}
foreach ($part in @([int]$Matches[1], [int]$Matches[2], [int]$Matches[3])) {
    if ($part -gt 65535) { throw "Version component exceeds Win32 PE limit (65535): '$Version'" }
}
if (-not [string]::IsNullOrWhiteSpace($ExpectedWave)) {
    if ($ExpectedWave -cmatch '[\r\n]' -or $ExpectedWave.Length -gt 32 -or $ExpectedWave -cnotmatch '^wave-[a-z0-9][a-z0-9-]*$') {
        throw "Invalid ExpectedWave slug: '$ExpectedWave'"
    }
}

$root = [System.IO.Path]::GetFullPath($DistRoot)
$rootPrefix = if ($root.EndsWith([IO.Path]::DirectorySeparatorChar)) { $root } else { $root + [IO.Path]::DirectorySeparatorChar }
$bundle = "Wisp-v$version-win64"
$installerName = "Wisp-Setup-v$version-win64.exe"
$portableName = "$bundle.zip"
$installer = Join-Path $root $installerName
$portable = Join-Path $root $portableName
$sumsFile = Join-Path $root "SHA256SUMS.txt"
$manifestFile = Join-Path $root "release-manifest.v1.json"
$stage = Join-Path $root $bundle
$stageExe = Join-Path $stage "wisp.exe"
$stageMaintExe = Join-Path $stage "wisp-maintenance.exe"

function Resolve-ContainedPath([string]$relative) {
    if ([string]::IsNullOrWhiteSpace($relative) -or [IO.Path]::IsPathRooted($relative) -or $relative.Contains('\')) {
        throw "Checksum path must be a forward-slash relative file path: '$relative'"
    }
    $candidate = [IO.Path]::GetFullPath((Join-Path $root $relative))
    if (-not $candidate.StartsWith($rootPrefix, [StringComparison]::OrdinalIgnoreCase)) {
        throw "Checksum path escapes the package root: '$relative'"
    }
    return $candidate
}

function Assert-PeX64([string]$pePath, [string]$expectedVer) {
    $fs = [IO.File]::OpenRead($pePath)
    try {
        $br = [IO.BinaryReader]::new($fs)
        if ($fs.Length -lt 64) { throw "File too small to be a PE binary: $pePath" }
        $mz = $br.ReadUInt16()
        if ($mz -ne 0x5A4D) { throw "Missing MZ DOS header in PE binary: $pePath" }
        $fs.Seek(60, [IO.SeekOrigin]::Begin) | Out-Null
        $peOffset = $br.ReadInt32()
        if ($peOffset -lt 64 -or ($peOffset + 6) -gt $fs.Length) {
            throw "Invalid PE header offset ($peOffset) in: $pePath"
        }
        $fs.Seek($peOffset, [IO.SeekOrigin]::Begin) | Out-Null
        $sig = $br.ReadUInt32()
        if ($sig -ne 0x00004550) { throw "Missing PE\0\0 signature in: $pePath" }
        $machine = $br.ReadUInt16()
        if ($machine -ne 0x8664) { throw ("Expected x64 PE machine (0x8664) in {0}, got 0x{1:X4}" -f $pePath, $machine) }
    } finally {
        $fs.Dispose()
    }
    $vi = [Diagnostics.FileVersionInfo]::GetVersionInfo($pePath)
    $prodVer = if ($null -ne $vi.ProductVersion) { $vi.ProductVersion.Trim() } else { "" }
    if ($prodVer -cne $expectedVer) {
        throw "PE ProductVersion mismatch in ${pePath}: expected exact '$expectedVer', got '$prodVer'"
    }
}

function Assert-NoVcRedistImports([string]$pePath) {
    $bytes = [IO.File]::ReadAllBytes($pePath)
    if ($bytes.Length -lt 64) { throw "PE too small for import inspection: $pePath" }
    $peOffset = [BitConverter]::ToInt32($bytes, 60)
    $numSections = [BitConverter]::ToUInt16($bytes, $peOffset + 6)
    $optSize = [BitConverter]::ToUInt16($bytes, $peOffset + 20)
    $optOff = $peOffset + 24
    $magic = [BitConverter]::ToUInt16($bytes, $optOff)
    if ($magic -ne 0x20B) {
        throw ("Expected PE32+ (0x20B) in {0}, got 0x{1:X4}" -f $pePath, $magic)
    }
    # PE32+ DataDirectory[1] (Import Table) starts at optOff + 112 + 8.
    $importRva = [BitConverter]::ToUInt32($bytes, $optOff + 120)
    $importSize = [BitConverter]::ToUInt32($bytes, $optOff + 124)
    if ($importRva -eq 0 -or $importSize -eq 0) { return }

    $secOff = $optOff + $optSize
    $sections = New-Object System.Collections.Generic.List[object]
    for ($i = 0; $i -lt $numSections; $i++) {
        $o = $secOff + ($i * 40)
        $vsize = [BitConverter]::ToUInt32($bytes, $o + 8)
        $va = [BitConverter]::ToUInt32($bytes, $o + 12)
        $rsize = [BitConverter]::ToUInt32($bytes, $o + 16)
        $roff = [BitConverter]::ToUInt32($bytes, $o + 20)
        $sections.Add([PSCustomObject]@{ VA = $va; Size = [Math]::Max($vsize, $rsize); RawOff = $roff })
    }
    $rvaToOff = {
        param([uint32]$rva)
        foreach ($s in $sections) {
            if ($rva -ge $s.VA -and $rva -lt ($s.VA + $s.Size)) {
                return [int]($s.RawOff + ($rva - $s.VA))
            }
        }
        return -1
    }

    $descOff = & $rvaToOff $importRva
    if ($descOff -lt 0) { throw "Failed to map PE import table RVA in: $pePath" }
    $forbidden = New-Object System.Collections.Generic.List[string]
    while (($descOff + 20) -le $bytes.Length) {
        $ilt = [BitConverter]::ToUInt32($bytes, $descOff)
        $nameRva = [BitConverter]::ToUInt32($bytes, $descOff + 12)
        $ft = [BitConverter]::ToUInt32($bytes, $descOff + 16)
        if ($ilt -eq 0 -and $nameRva -eq 0 -and $ft -eq 0) { break }
        $nameOff = & $rvaToOff $nameRva
        if ($nameOff -ge 0) {
            $end = $nameOff
            while ($end -lt $bytes.Length -and $bytes[$end] -ne 0) { $end++ }
            $dllName = [Text.Encoding]::ASCII.GetString($bytes, $nameOff, $end - $nameOff)
            if ($dllName -imatch '^(vcruntime|msvcp|msvcr|concrt|vcomp)\d+') {
                $forbidden.Add($dllName)
            }
        }
        $descOff += 20
    }
    if ($forbidden.Count -gt 0) {
        throw "Portable binary $pePath has forbidden non-inbox MSVC runtime DLL imports (enable +crt-static): $($forbidden -join ', ')"
    }
}

function Assert-AuthenticodeFile([string]$path) {
    Assert-AuthenticodeRfc3161File `
        -Path $path `
        -ExpectedPublisher $ExpectedPublisher `
        -ExpectedPublisherThumbprint $ExpectedPublisherThumbprint `
        -ExpectedPublisherSubject $ExpectedPublisherSubject `
        -SkipSigntool:$NoExecute
}

function ConvertFrom-Base64UrlUtf8([string]$segment) {
    $s = $segment.Replace('-', '+').Replace('_', '/')
    switch ($s.Length % 4) {
        2 { $s += '==' }
        3 { $s += '=' }
        0 { }
        default { throw "Invalid base64url segment length in attestation_jws." }
    }
    return [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($s))
}

function Assert-JwsClaimsMatchManifestStatic {
    param(
        [Parameter(Mandatory = $true)][string]$Jws,
        [Parameter(Mandatory = $true)][string]$ExpectedChannel,
        [string]$ExpectedWave,
        [Parameter(Mandatory = $true)][string]$ExpectedVersion,
        [Parameter(Mandatory = $true)][string]$ExpectedPublishedAt,
        [Parameter(Mandatory = $true)][string]$ExpectedInstSha,
        [Parameter(Mandatory = $true)][string]$ExpectedPortSha,
        [string]$ExpectedKid = ""
    )
    $parts = $Jws.Split('.')
    if ($parts.Length -ne 3) {
        throw "attestation_jws must have 3 dot-separated segments."
    }
    $hdrDoc = [System.Text.Json.JsonDocument]::Parse((ConvertFrom-Base64UrlUtf8 $parts[0]))
    $payDoc = [System.Text.Json.JsonDocument]::Parse((ConvertFrom-Base64UrlUtf8 $parts[1]))
    try {
        $hdr = $hdrDoc.RootElement
        $el = [System.Text.Json.JsonElement]::new()
        if (-not $hdr.TryGetProperty('alg', [ref]$el) -or $el.GetString() -cne 'EdDSA') {
            throw "attestation_jws header alg must be 'EdDSA'."
        }
        if (-not [string]::IsNullOrWhiteSpace($ExpectedKid)) {
            if (-not $hdr.TryGetProperty('kid', [ref]$el) -or $el.GetString() -cne $ExpectedKid.Trim()) {
                throw "attestation_jws header kid does not match expected '$($ExpectedKid.Trim())'."
            }
        }
        $pay = $payDoc.RootElement
        foreach ($pair in @(
            @{ Key = 'channel';          Want = $ExpectedChannel },
            @{ Key = 'version';          Want = $ExpectedVersion },
            @{ Key = 'published_at';     Want = $ExpectedPublishedAt },
            @{ Key = 'installer_sha256'; Want = $ExpectedInstSha },
            @{ Key = 'portable_sha256';  Want = $ExpectedPortSha }
        )) {
            if (-not $pay.TryGetProperty($pair.Key, [ref]$el) -or $el.ValueKind -ne [System.Text.Json.JsonValueKind]::String -or $el.GetString() -cne $pair.Want) {
                throw "attestation_jws payload '$($pair.Key)' disagrees with verified manifest."
            }
        }
        if ($ExpectedChannel -ceq 'beta') {
            if (-not $pay.TryGetProperty('wave', [ref]$el) -or $el.ValueKind -ne [System.Text.Json.JsonValueKind]::String -or $el.GetString() -cne $ExpectedWave) {
                throw "attestation_jws payload 'wave' disagrees with beta manifest wave '$ExpectedWave'."
            }
        } else {
            if ($pay.TryGetProperty('wave', [ref]$el) -and $el.ValueKind -ne [System.Text.Json.JsonValueKind]::Null) {
                throw "Stable attestation_jws payload must not specify a non-null wave."
            }
        }
    } finally {
        $hdrDoc.Dispose()
        $payDoc.Dispose()
    }
}

$hasStageExes = (Test-Path -LiteralPath $stageExe -PathType Leaf) -and (Test-Path -LiteralPath $stageMaintExe -PathType Leaf)
$requiredFiles = @($installer, $portable, $sumsFile)
if (-not $NoExecute) {
    $requiredFiles += @($stageExe, $stageMaintExe)
}
if ($RequireManifest) {
    $requiredFiles += $manifestFile
}
foreach ($path in $requiredFiles) {
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { throw "Missing package file: $path" }
}

$rawSumsBytes = [IO.File]::ReadAllBytes($sumsFile)
if ($rawSumsBytes.Length -eq 0) { throw "SHA256SUMS.txt is empty" }
if ($rawSumsBytes.Length -ge 3 -and $rawSumsBytes[0] -eq 0xEF -and $rawSumsBytes[1] -eq 0xBB -and $rawSumsBytes[2] -eq 0xBF) {
    throw "SHA256SUMS.txt must be UTF-8 without BOM"
}
$actualSumsHash = (Get-FileHash -Algorithm SHA256 -LiteralPath $sumsFile).Hash.ToLowerInvariant()
if (-not [string]::IsNullOrWhiteSpace($ExpectedSumsSha256)) {
    $wantSumsHash = $ExpectedSumsSha256.Trim().ToLowerInvariant()
    if ($actualSumsHash -cne $wantSumsHash) {
        throw "SHA256SUMS.txt digest mismatch: expected $wantSumsHash, got $actualSumsHash"
    }
}

$rawSumsText = [Text.Encoding]::UTF8.GetString($rawSumsBytes)
if ($rawSumsText.Contains("`r")) { throw "SHA256SUMS.txt must use LF line endings" }
if (-not $rawSumsText.EndsWith("`n")) { throw "SHA256SUMS.txt must end with a single LF newline" }
if ($rawSumsText.EndsWith("`n`n")) { throw "SHA256SUMS.txt must not contain trailing blank lines" }

$actualOrder = New-Object System.Collections.Generic.List[string]
$verifiedHashes = @{}
$seen = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
$sumLines = $rawSumsText.Substring(0, $rawSumsText.Length - 1).Split("`n")
foreach ($line in $sumLines) {
    if ($line -cnotmatch '^([0-9a-f]{64})  (\S+)$') {
        throw "Malformed or non-lowercase checksum line: '$line'"
    }
    $expectedHash = $Matches[1]
    $relative = $Matches[2]
    if ($relative -match '(-pdb\.zip|\.pdb|-source\.zip)$|(^|/)wisp\.exe$|^SHA256SUMS') {
        throw "Forbidden private/source/loose/self entry in public SHA256SUMS.txt: '$relative'"
    }
    $path = Resolve-ContainedPath $relative
    if (-not $seen.Add($relative)) { throw "Duplicate checksum path: $relative" }
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { throw "Checksum target missing: $relative" }
    $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $path).Hash.ToLowerInvariant()
    if ($actual -cne $expectedHash) { throw "Checksum mismatch: $relative" }
    $actualOrder.Add($relative)
    $verifiedHashes[$relative] = $actual
}

$expectedOrder = @($installerName, $portableName)
if ($actualOrder.Count -ne $expectedOrder.Count) {
    throw "SHA256SUMS.txt entry count mismatch: expected $($expectedOrder.Count) ($($expectedOrder -join ', ')), got $($actualOrder.Count) ($($actualOrder -join ', '))"
}
for ($i = 0; $i -lt $expectedOrder.Count; $i++) {
    if ($actualOrder[$i] -cne $expectedOrder[$i]) {
        throw "SHA256SUMS.txt entry #$($i + 1) mismatch: expected '$($expectedOrder[$i])', got '$($actualOrder[$i])'"
    }
}
if (-not [string]::IsNullOrWhiteSpace($ExpectedInstallerSha256)) {
    $wantInst = $ExpectedInstallerSha256.Trim().ToLowerInvariant()
    if ($verifiedHashes[$installerName] -cne $wantInst) {
        throw "Installer SHA-256 mismatch against independently verified digest: expected $wantInst, got $($verifiedHashes[$installerName])"
    }
}
if (-not [string]::IsNullOrWhiteSpace($ExpectedPortableSha256)) {
    $wantPort = $ExpectedPortableSha256.Trim().ToLowerInvariant()
    if ($verifiedHashes[$portableName] -cne $wantPort) {
        throw "Portable ZIP SHA-256 mismatch against independently verified digest: expected $wantPort, got $($verifiedHashes[$portableName])"
    }
}

# Validate closed-source release-manifest.v1.json when present (or mandatory via -RequireManifest).
$manifestVerified = $false
$manifestChannel = $null
$manifestWave = $null
$manifestPublishedAt = $null
$manifestAttestationJws = $null
if (Test-Path -LiteralPath $manifestFile -PathType Leaf) {
    if (-not [string]::IsNullOrWhiteSpace($ExpectedManifestSha256)) {
        $wantManifestSha = $ExpectedManifestSha256.Trim().ToLowerInvariant()
        $actualManifestSha = (Get-FileHash -Algorithm SHA256 -LiteralPath $manifestFile).Hash.ToLowerInvariant()
        if ($actualManifestSha -cne $wantManifestSha) {
            throw "release-manifest.v1.json SHA-256 mismatch against independently verified digest: expected $wantManifestSha, got $actualManifestSha"
        }
    }
    $rawManifestBytes = [IO.File]::ReadAllBytes($manifestFile)
    if ($rawManifestBytes.Length -eq 0) { throw "release-manifest.v1.json is empty" }
    if ($rawManifestBytes.Length -ge 3 -and $rawManifestBytes[0] -eq 0xEF -and $rawManifestBytes[1] -eq 0xBB -and $rawManifestBytes[2] -eq 0xBF) {
        throw "release-manifest.v1.json must be UTF-8 without BOM"
    }
    $rawManifestText = [Text.Encoding]::UTF8.GetString($rawManifestBytes)
    $doc = [System.Text.Json.JsonDocument]::Parse($rawManifestText)
    try {
        $rootEl = $doc.RootElement
        if ($rootEl.ValueKind -ne [System.Text.Json.JsonValueKind]::Object) {
            throw "release-manifest.v1.json root must be a JSON object."
        }
        $propEl = [System.Text.Json.JsonElement]::new()
        if ($rootEl.TryGetProperty('source_archive', [ref]$propEl)) {
            throw "Closed-source release-manifest.v1.json must not contain forbidden 'source_archive' property."
        }

        if (-not $rootEl.TryGetProperty('schema_version', [ref]$propEl) -or $propEl.ValueKind -ne [System.Text.Json.JsonValueKind]::Number) {
            throw "Manifest schema_version must be integer 1."
        }
        $schemaVer = 0
        if (-not $propEl.TryGetInt32([ref]$schemaVer) -or $schemaVer -ne 1) {
            throw "Unsupported manifest schema_version: $($propEl.GetRawText()) (expected 1)"
        }

        if (-not $rootEl.TryGetProperty('channel', [ref]$propEl) -or $propEl.ValueKind -ne [System.Text.Json.JsonValueKind]::String) {
            throw "Manifest channel must be a string ('stable' or 'beta')."
        }
        $mChannel = $propEl.GetString()
        if ($mChannel -cnotin @('stable', 'beta')) {
            throw "Invalid manifest channel: '$mChannel' (expected 'stable' or 'beta')"
        }
        if (-not [string]::IsNullOrWhiteSpace($ExpectedChannel) -and $mChannel -cne $ExpectedChannel) {
            throw "Manifest channel mismatch: expected '$ExpectedChannel', got '$mChannel'"
        }
        $manifestChannel = $mChannel

        if (-not $rootEl.TryGetProperty('wave', [ref]$propEl)) {
            throw "Manifest missing 'wave' field."
        }
        if ($mChannel -ceq 'stable') {
            if ($propEl.ValueKind -ne [System.Text.Json.JsonValueKind]::Null) {
                throw "Stable manifest must set wave to null (got '$($propEl.GetRawText())')."
            }
            if ($version.Contains('-')) {
                throw "Stable manifest version must not contain a prerelease suffix: '$version'"
            }
        } else {
            if ($propEl.ValueKind -ne [System.Text.Json.JsonValueKind]::String) {
                throw "Beta manifest must set wave to a string slug."
            }
            $mWave = $propEl.GetString()
            if ([string]::IsNullOrWhiteSpace($mWave) -or $mWave.Length -gt 32 -or $mWave -cmatch '[\r\n]' -or $mWave -cnotmatch '^wave-[a-z0-9][a-z0-9-]*$') {
                throw "Beta manifest must set a valid wave slug (got '$mWave')."
            }
            if (-not [string]::IsNullOrWhiteSpace($ExpectedWave) -and $mWave -cne $ExpectedWave) {
                throw "Manifest wave mismatch: expected '$ExpectedWave', got '$mWave'"
            }
            $manifestWave = $mWave
        }

        if (-not $rootEl.TryGetProperty('state', [ref]$propEl) -or $propEl.ValueKind -ne [System.Text.Json.JsonValueKind]::String) {
            throw "Manifest state must be a string."
        }
        $mState = $propEl.GetString()
        if ($mState -cnotin @('published', 'withdrawn', 'draft')) {
            throw "Invalid manifest state: '$mState'"
        }
        if ($RequirePublishedState -and $mState -cne 'published') {
            throw "Manifest state is '$mState' (non-promotable; 'published' is required)."
        }

        if (-not $rootEl.TryGetProperty('version', [ref]$propEl) -or $propEl.ValueKind -ne [System.Text.Json.JsonValueKind]::String) {
            throw "Manifest version must be a string."
        }
        $mVersion = $propEl.GetString()
        if ($mVersion -cne $version) {
            throw "Manifest version mismatch: expected '$version', got '$mVersion'"
        }

        if (-not $rootEl.TryGetProperty('published_at', [ref]$propEl) -or $propEl.ValueKind -ne [System.Text.Json.JsonValueKind]::String) {
            throw "Manifest published_at must be a UTC ISO-8601 string."
        }
        $mPublishedAt = $propEl.GetString()
        Assert-ValidUtcIso8601 -Timestamp $mPublishedAt -Label "Manifest published_at"
        $manifestPublishedAt = $mPublishedAt

        if (-not $rootEl.TryGetProperty('source_revision', [ref]$propEl) -or $propEl.ValueKind -ne [System.Text.Json.JsonValueKind]::String) {
            throw "Manifest source_revision must be a 40-char lowercase hex SHA string."
        }
        $mSourceRev = $propEl.GetString()
        if ([string]::IsNullOrWhiteSpace($mSourceRev) -or $mSourceRev -cnotmatch '^[0-9a-f]{40}$') {
            throw "Manifest source_revision must be a 40-char lowercase hex SHA: '$mSourceRev'"
        }

        foreach ($entrySpec in @(
            @{ Prop = 'installer';    ExpectedName = $installerName;  ExpectedSha = $verifiedHashes[$installerName] },
            @{ Prop = 'portable_zip'; ExpectedName = $portableName;   ExpectedSha = $verifiedHashes[$portableName] },
            @{ Prop = 'checksums';    ExpectedName = 'SHA256SUMS.txt'; ExpectedSha = $actualSumsHash }
        )) {
            if (-not $rootEl.TryGetProperty($entrySpec.Prop, [ref]$propEl) -or $propEl.ValueKind -ne [System.Text.Json.JsonValueKind]::Object) {
                throw "Manifest missing object '$($entrySpec.Prop)'."
            }
            $nameEl = [System.Text.Json.JsonElement]::new()
            $shaEl = [System.Text.Json.JsonElement]::new()
            if (-not $propEl.TryGetProperty('name', [ref]$nameEl) -or $nameEl.ValueKind -ne [System.Text.Json.JsonValueKind]::String `
                -or -not $propEl.TryGetProperty('sha256', [ref]$shaEl) -or $shaEl.ValueKind -ne [System.Text.Json.JsonValueKind]::String) {
                throw "Manifest '$($entrySpec.Prop)' must contain string 'name' and 'sha256'."
            }
            if ($nameEl.GetString() -cne $entrySpec.ExpectedName -or $shaEl.GetString() -cne $entrySpec.ExpectedSha) {
                throw "Manifest $($entrySpec.Prop) name or sha256 does not match verified $($entrySpec.ExpectedName)."
            }
        }

        if (-not $rootEl.TryGetProperty('release_notes', [ref]$propEl) -or $propEl.ValueKind -ne [System.Text.Json.JsonValueKind]::String) {
            throw "Manifest release_notes must be a string."
        }
        $notes = $propEl.GetString()
        if ($notes -match '(?i)(https?://|ftp://|mailto:)') {
            throw "Manifest release_notes must not contain URLs."
        }
        if ($notes -match '<[A-Za-z/!][^>]*>') {
            throw "Manifest release_notes must not contain HTML tags."
        }
        if ($notes -match '(?i)(cloudflarestorage|amazonaws\.com|s3\.)') {
            throw "Manifest release_notes must not reference internal object-storage URLs."
        }

        if ($rootEl.TryGetProperty('rollback_to', [ref]$propEl) -and $propEl.ValueKind -ne [System.Text.Json.JsonValueKind]::Null) {
            if ($propEl.ValueKind -ne [System.Text.Json.JsonValueKind]::String) {
                throw "Manifest rollback_to must be null or a bare SemVer string."
            }
            $rb = $propEl.GetString()
            if ($rb -cnotmatch $semverRegex) {
                throw "Manifest rollback_to must be null or valid bare SemVer: '$rb'"
            }
        }

        if ($rootEl.TryGetProperty('attestation_jws', [ref]$propEl) -and $propEl.ValueKind -ne [System.Text.Json.JsonValueKind]::Null) {
            if ($propEl.ValueKind -ne [System.Text.Json.JsonValueKind]::String) {
                throw "Manifest attestation_jws must be null or a compact JWS string."
            }
            $jws = $propEl.GetString()
            if ($jws -cnotmatch '^[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+$') {
                throw "Manifest attestation_jws must be null or a valid 3-segment compact JWS."
            }
            $manifestAttestationJws = $jws
        } elseif ($RequireAttestation) {
            throw "Manifest attestation_jws is required but was null or absent."
        }
    } finally {
        $doc.Dispose()
    }
    $manifestVerified = $true
} elseif ($RequireManifest) {
    throw "Missing required closed-source release manifest: $manifestFile"
}

$allowedZipEntries = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
foreach ($okName in @('wisp.exe', 'wisp-maintenance.exe', 'README.txt', 'LICENSE', 'run-encoder-check.bat', 'THIRD_PARTY_NOTICES.txt')) {
    [void]$allowedZipEntries.Add($okName)
}

$stageExeHash = if ($hasStageExes) { (Get-FileHash -Algorithm SHA256 -LiteralPath $stageExe).Hash.ToLowerInvariant() } else { $null }
$stageMaintExeHash = if ($hasStageExes) { (Get-FileHash -Algorithm SHA256 -LiteralPath $stageMaintExe).Hash.ToLowerInvariant() } else { $null }

# Extract inner ZIP binaries into a temporary scratch dir ONLY for static PE & Authenticode verification
# when staged loose executables are absent (e.g. `-NoExecute` publish job inspecting the 4 public assets!).
# Round-12 Low 1: Single outer `try/finally` wraps BOTH ZIP inspection AND all downstream validation
# so early ZIP inspection errors NEVER leak extracted binaries in `$tempInspectDir`!
$tempInspectDir = Join-Path ([IO.Path]::GetTempPath()) ("wisp-verify-" + [Guid]::NewGuid().ToString("N"))
$zipExtractedExe = $null
$zipExtractedMaint = $null

Add-Type -AssemblyName System.IO.Compression.FileSystem
try {
    $archive = [IO.Compression.ZipFile]::OpenRead($portable)
    try {
    $names = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
    $zipExeHash = $null
    $zipMaintHash = $null
    foreach ($entry in $archive.Entries) {
        $rawName = $entry.FullName
        if ($rawName.Contains('\')) {
            throw "Backslash path separator forbidden in portable ZIP: $rawName"
        }
        $segments = $rawName.Split('/')
        if ([IO.Path]::IsPathRooted($rawName) -or $rawName.StartsWith('/') -or ($segments -contains '..')) {
            throw "Unsafe path in portable ZIP: $rawName"
        }
        if (-not $names.Add($rawName)) {
            throw "Duplicate portable ZIP entry: $rawName"
        }
        if ($rawName -match '\.pdb$|(^|/)\.git(/|$)') {
            throw "Private file in portable ZIP: $rawName"
        }
        if (-not $allowedZipEntries.Contains($rawName)) {
            throw "Unexpected file outside portable ZIP allowlist: $rawName"
        }
        if ($rawName -ieq 'wisp.exe' -or $rawName -ieq 'wisp-maintenance.exe') {
            $sha = [System.Security.Cryptography.SHA256]::Create()
            $stream = $entry.Open()
            try {
                if (-not $hasStageExes -and (-not $SkipPeCheck -or $RequireAuthenticode)) {
                    if (-not (Test-Path -LiteralPath $tempInspectDir)) {
                        New-Item -ItemType Directory -Force -Path $tempInspectDir | Out-Null
                    }
                    $outPath = Join-Path $tempInspectDir $rawName
                    $fsOut = [IO.File]::Create($outPath)
                    try {
                        $buf = New-Object byte[] 65536
                        while (($read = $stream.Read($buf, 0, $buf.Length)) -gt 0) {
                            $sha.TransformBlock($buf, 0, $read, $null, 0) | Out-Null
                            $fsOut.Write($buf, 0, $read)
                        }
                        $sha.TransformFinalBlock([byte[]]@(), 0, 0) | Out-Null
                    } finally {
                        $fsOut.Dispose()
                    }
                    if ($rawName -ieq 'wisp.exe') { $zipExtractedExe = $outPath } else { $zipExtractedMaint = $outPath }
                    $entryHash = ([BitConverter]::ToString($sha.Hash).Replace('-', '')).ToLowerInvariant()
                } else {
                    $hashBytes = $sha.ComputeHash($stream)
                    $entryHash = ([BitConverter]::ToString($hashBytes).Replace('-', '')).ToLowerInvariant()
                }
                if ($rawName -ieq 'wisp.exe') {
                    $zipExeHash = $entryHash
                } else {
                    $zipMaintHash = $entryHash
                }
            } finally {
                $stream.Dispose()
                $sha.Dispose()
            }
        }
    }
    foreach ($required in @('wisp.exe', 'wisp-maintenance.exe', 'README.txt', 'LICENSE')) {
        if (-not $names.Contains($required)) { throw "Portable ZIP entry missing: $required" }
    }
    if ($hasStageExes) {
        if ($zipExeHash -cne $stageExeHash) {
            throw "Portable ZIP wisp.exe SHA-256 ($zipExeHash) does not match staged wisp.exe ($stageExeHash)"
        }
        if ($zipMaintHash -cne $stageMaintExeHash) {
            throw "Portable ZIP wisp-maintenance.exe SHA-256 ($zipMaintHash) does not match staged wisp-maintenance.exe ($stageMaintExeHash)"
        }
    }
    } finally {
        $archive.Dispose()
    }

    $inspectExe = if ($hasStageExes) { $stageExe } else { $zipExtractedExe }
    $inspectMaint = if ($hasStageExes) { $stageMaintExe } else { $zipExtractedMaint }

    # 1. Static PE x64 header, +crt-static import & VersionInfo validation (ZERO execution).
    if (-not $SkipPeCheck) {
        Assert-PeX64 $inspectExe $version
        Assert-NoVcRedistImports $inspectExe
        Assert-PeX64 $inspectMaint $version
        Assert-NoVcRedistImports $inspectMaint
        Assert-PeX64 $installer $version
        Assert-NoVcRedistImports $installer
    }

    # 2. Cryptographic Authenticode + RFC 3161 + publisher check STRICTLY BEFORE ANY EXECUTION (`Finding 3`)!
    if ($RequireAuthenticode) {
        Assert-AuthenticodeFile $inspectExe
        Assert-AuthenticodeFile $inspectMaint
        Assert-AuthenticodeFile $installer
    }

    # 3. Cryptographic Ed25519 release attestation verification STRICTLY BEFORE ANY EXECUTION (`Finding 3`, `H7`)!
    if ($RequireAttestation) {
        Assert-JwsClaimsMatchManifestStatic `
            -Jws $manifestAttestationJws `
            -ExpectedChannel $manifestChannel `
            -ExpectedWave $manifestWave `
            -ExpectedVersion $version `
            -ExpectedPublishedAt $manifestPublishedAt `
            -ExpectedInstSha $verifiedHashes[$installerName] `
            -ExpectedPortSha $verifiedHashes[$portableName] `
            -ExpectedKid $ExpectedAttestationKid

        if (-not $SkipExternalVerifier) {
            $pubKey = if (-not [string]::IsNullOrWhiteSpace($ExpectedAttestationPublicKeyB64)) {
                $ExpectedAttestationPublicKeyB64.Trim()
            } elseif ($null -ne $env:WISP_RELEASE_ED25519_PUBLIC_KEY_B64) {
                $env:WISP_RELEASE_ED25519_PUBLIC_KEY_B64.Trim()
            } else { "" }
            if ([string]::IsNullOrWhiteSpace($pubKey)) {
                throw "-RequireAttestation requires -ExpectedAttestationPublicKeyB64 or WISP_RELEASE_ED25519_PUBLIC_KEY_B64."
            }
            $vArgs = @(
                "verify",
                "--manifest", $manifestFile,
                "--public-key-b64", $pubKey,
                "--expected-version", $version,
                "--expected-installer-sha256", $verifiedHashes[$installerName],
                "--expected-portable-sha256", $verifiedHashes[$portableName]
            )
            if (-not [string]::IsNullOrWhiteSpace($manifestChannel)) {
                $vArgs += @("--expected-channel", $manifestChannel)
            }
            if (-not [string]::IsNullOrWhiteSpace($manifestWave)) {
                $vArgs += @("--expected-wave", $manifestWave)
            }
            if (-not [string]::IsNullOrWhiteSpace($ExpectedAttestationKid)) {
                $vArgs += @("--kid", $ExpectedAttestationKid.Trim())
            }
            if (-not $RequirePublishedState) {
                $vArgs += "--allow-non-published"
            }

            if (-not [string]::IsNullOrWhiteSpace($AttestationVerifierPath)) {
                $verifierFull = [System.IO.Path]::GetFullPath($AttestationVerifierPath)
                if ($verifierFull.StartsWith($rootPrefix, [StringComparison]::OrdinalIgnoreCase)) {
                    throw "AttestationVerifierPath must not reside inside DistRoot '$root'."
                }
                if (-not (Test-Path -LiteralPath $verifierFull -PathType Leaf)) {
                    throw "AttestationVerifierPath not found: $AttestationVerifierPath"
                }
                & $verifierFull @vArgs | Out-Null
            } else {
                if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
                    $CargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
                    if (Test-Path $CargoBin) { $env:PATH = "$CargoBin;$env:PATH" }
                }
                $repoRoot = Split-Path -Parent $PSScriptRoot
                & cargo run --quiet --locked --manifest-path (Join-Path $repoRoot "Cargo.toml") -p wisp-install-common --example release_attestation -- @vArgs | Out-Null
            }
            if ($LASTEXITCODE -ne 0) {
                throw "Cryptographic Ed25519 release attestation verification failed (exit $LASTEXITCODE)."
            }
        }
    }

    # 4. Artifact execution checks run ONLY after signatures & attestations pass AND NEVER under `-NoExecute` (`Finding 3`).
    if (-not $NoExecute) {
        if (-not $SkipPeCheck -and -not $SkipPayloadParity) {
            $payloadOut = (& $installer --verify-payload-sha256 | Out-String)
            if ($LASTEXITCODE -ne 0) {
                throw "wisp-setup.exe --verify-payload-sha256 failed (exit $LASTEXITCODE): $payloadOut"
            }
            $pmap = @{}
            foreach ($line in ($payloadOut -split "`r?`n")) {
                if ($line -match '^([a-z0-9_]+)=(.+)$') { $pmap[$Matches[1]] = $Matches[2].Trim() }
            }
            if ($pmap['has_payload'] -cne '1' -or $pmap['version'] -cne $version -or $pmap['payload_sha256'] -cne $verifiedHashes[$portableName]) {
                throw "wisp-setup.exe embedded payload parity failed (has_payload=$($pmap['has_payload']), version=$($pmap['version']), sha=$($pmap['payload_sha256']), expected_zip_sha=$($verifiedHashes[$portableName]))"
            }
        }

        if ($VerifyCliVersion) {
            $cliOut = (& $stageExe --version | Out-String).Trim()
            if ($LASTEXITCODE -ne 0 -or $cliOut -cne "wisp $version") {
                throw "wisp.exe --version ('$cliOut', exit $LASTEXITCODE) did not match expected exact 'wisp $version'"
            }
            $maintOut = (& $stageMaintExe --version | Out-String).Trim()
            if ($LASTEXITCODE -ne 0 -or $maintOut -cne "wisp-maintenance $version") {
                throw "wisp-maintenance.exe --version ('$maintOut', exit $LASTEXITCODE) did not match expected 'wisp-maintenance $version'"
            }
            $setupVerOut = (& $installer --version | Out-String).Trim()
            if ($LASTEXITCODE -ne 0 -or $setupVerOut -cne "wisp-setup $version") {
                throw "wisp-setup.exe --version ('$setupVerOut', exit $LASTEXITCODE) did not match expected 'wisp-setup $version'"
            }
        }
    }
} finally {
    if (Test-Path -LiteralPath $tempInspectDir) {
        Remove-Item -Recurse -Force $tempInspectDir -ErrorAction SilentlyContinue
    }
}

$manifestSummary = if ($manifestVerified) { ", release-manifest.v1.json" } else { "" }
$modeNote = if ($NoExecute) { "read-only static/crypto verification (no artifact execution)" } else { "full verification" }
Write-Host "Verified closed-source package v$version (exact 2-entry sums$manifestSummary, ZIP allowlist, $modeNote) without side effects."
