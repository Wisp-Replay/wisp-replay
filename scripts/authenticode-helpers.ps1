<#
.SYNOPSIS
    Shared Windows Authenticode, PE file digest algorithm, and RFC 3161 timestamp token
    verification helpers used by `package-release.ps1`, `verify-release-package.ps1`, and
    `release.yml` (`M5`).

    Inspects the actual PKCS#7 `SignedCms` structure embedded in the PE Certificate Table
    (`DataDirectory[4]`) rather than relying solely on timestamp certificate presence:
      - Verifies both CMS `SignerInfo.DigestAlgorithm` and embedded `SPC_INDIRECT_DATA_CONTENT`
        PE image digest algorithm OID are SHA-256, SHA-384, or SHA-512 (rejecting SHA-1 / MD5).
      - Requires an actual RFC 3161 timestamp token (`1.3.6.1.4.1.311.3.3.1` -> `id-ct-TSTInfo`
        `1.2.840.113549.1.9.16.1.4`), decoding `TSTInfo` via ASN.1 to prove `messageImprint` uses a
        strong digest and matches the actual Authenticode `SignerInfo` signature bytes, checking
        TSA signer digest algorithm, TSA `id-kp-timeStamping` EKU (`1.3.6.1.5.5.7.3.8`), and full
        cryptographic + X.509 chain trust (`CheckSignature($false)`).
      - Explicitly rejects executables carrying only legacy Authenticode counter-signatures
        (`1.2.840.113549.1.9.6`).
#>

Add-Type -AssemblyName System.Security.Cryptography.Pkcs
Add-Type -AssemblyName System.Formats.Asn1

$script:WispStrongDigestOids = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
foreach ($oid in @(
    '2.16.840.1.101.3.4.2.1', # SHA-256
    '2.16.840.1.101.3.4.2.2', # SHA-384
    '2.16.840.1.101.3.4.2.3'  # SHA-512
)) {
    [void]$script:WispStrongDigestOids.Add($oid)
}

$script:OID_SPC_INDIRECT_DATA   = '1.3.6.1.4.1.311.2.1.4'
$script:OID_RFC3161_COUNTERSIGN = '1.3.6.1.4.1.311.3.3.1'
$script:OID_LEGACY_COUNTERSIGN  = '1.2.840.113549.1.9.6'
$script:OID_NESTED_SIGNATURE    = '1.3.6.1.4.1.311.2.4.1'
$script:OID_TST_INFO            = '1.2.840.113549.1.9.16.1.4'
$script:OID_EKU_TIMESTAMPING    = '1.3.6.1.5.5.7.3.8'

function Assert-ValidUtcIso8601 {
    param(
        [Parameter(Mandatory = $true)][AllowEmptyString()][string]$Timestamp,
        [string]$Label = "published_at"
    )
    if ([string]::IsNullOrWhiteSpace($Timestamp) -or
        $Timestamp -cnotmatch '^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})(?:\.(\d{1,9}))?Z$') {
        throw "$Label must be a strict UTC ISO-8601 timestamp (YYYY-MM-DDTHH:MM:SSZ): '$Timestamp'"
    }
    $year   = [int]$Matches[1]
    $month  = [int]$Matches[2]
    $day    = [int]$Matches[3]
    $hour   = [int]$Matches[4]
    $minute = [int]$Matches[5]
    $second = [int]$Matches[6]
    if ($year -lt 2020 -or $year -gt 2100 -or $month -lt 1 -or $month -gt 12) {
        throw "$Label contains an out-of-range year or month: '$Timestamp'"
    }
    $daysInMonth = [DateTime]::DaysInMonth($year, $month)
    if ($day -lt 1 -or $day -gt $daysInMonth) {
        throw "$Label contains an impossible calendar date ($year-$month-$day, max $daysInMonth days): '$Timestamp'"
    }
    if ($hour -gt 23 -or $minute -gt 59 -or $second -gt 59) {
        throw "$Label contains an invalid UTC time component: '$Timestamp'"
    }
}

function Assert-ValidSigningCommandConfig {
    param([string]$SignCommand)
    if ([string]::IsNullOrWhiteSpace($SignCommand)) {
        return
    }
    if ($SignCommand -match '(?i)\b(?:azuresigntool|signtool)(?:\.exe)?\b') {
        if ($SignCommand -match '(?i)(?:^|\s)[/-]t(?:\s|$)') {
            throw "Signing command uses legacy Authenticode timestamp flag '/t' or '-t'; RFC 3161 '/tr <https-tsa> /td sha256' is required."
        }
        if ($SignCommand -notmatch '(?i)(?:^|\s)[/-]tr\s+["'']?https://') {
            throw "Signing command must specify an HTTPS RFC 3161 timestamp server via '/tr https://...' (or '-tr https://...')."
        }
        if ($SignCommand -notmatch '(?i)(?:^|\s)[/-]td\s+(?:sha256|sha384|sha512)\b') {
            throw "Signing command must specify a strong RFC 3161 timestamp digest via '/td sha256|sha384|sha512'."
        }
        if ($SignCommand -notmatch '(?i)(?:^|\s)[/-]fd\s+(?:sha256|sha384|sha512)\b') {
            throw "Signing command must specify a strong PE file digest algorithm via '/fd sha256|sha384|sha512'."
        }
    }
}

function Get-SpcIndirectDataDigestOid {
    param([Parameter(Mandatory = $true)][byte[]]$ContentBytes)
    $reader = [System.Formats.Asn1.AsnReader]::new($ContentBytes, [System.Formats.Asn1.AsnEncodingRules]::BER)
    $seq = $reader.ReadSequence()
    $null = $seq.ReadEncodedValue() # SpcAttributeTypeAndOptionalValue (data)
    $digestInfo = $seq.ReadSequence()
    $algId = $digestInfo.ReadSequence()
    return $algId.ReadObjectIdentifier()
}

function Assert-Rfc3161TstInfoMatchesSignature {
    param(
        [Parameter(Mandatory = $true)][byte[]]$TstInfoBytes,
        [Parameter(Mandatory = $true)][byte[]]$SignerSignatureBytes,
        [Parameter(Mandatory = $true)][string]$Label
    )
    $reader = [System.Formats.Asn1.AsnReader]::new($TstInfoBytes, [System.Formats.Asn1.AsnEncodingRules]::BER)
    $seq = $reader.ReadSequence()
    $version = $seq.ReadInteger()
    if ($version -ne [System.Numerics.BigInteger]::One) {
        throw "RFC 3161 TSTInfo on '$Label' has unsupported version '$version' (expected 1)."
    }
    $null = $seq.ReadObjectIdentifier() # TSAPolicyId
    $imprint = $seq.ReadSequence()
    $hashAlg = $imprint.ReadSequence()
    $imprintOid = $hashAlg.ReadObjectIdentifier()
    if (-not $script:WispStrongDigestOids.Contains($imprintOid)) {
        throw "RFC 3161 TSTInfo messageImprint on '$Label' uses weak digest OID '$imprintOid' (SHA-256/384/512 required)."
    }
    $hashedMessage = $imprint.ReadOctetString()
    $expectedHash = switch ($imprintOid) {
        '2.16.840.1.101.3.4.2.1' { [System.Security.Cryptography.SHA256]::HashData($SignerSignatureBytes) }
        '2.16.840.1.101.3.4.2.2' { [System.Security.Cryptography.SHA384]::HashData($SignerSignatureBytes) }
        '2.16.840.1.101.3.4.2.3' { [System.Security.Cryptography.SHA512]::HashData($SignerSignatureBytes) }
        default { throw "Unsupported TSTInfo digest OID '$imprintOid' on '$Label'." }
    }
    if ($hashedMessage.Length -ne $expectedHash.Length) {
        throw "RFC 3161 TSTInfo messageImprint digest length mismatch on '$Label'."
    }
    for ($i = 0; $i -lt $expectedHash.Length; $i++) {
        if ($hashedMessage[$i] -ne $expectedHash[$i]) {
            throw "RFC 3161 TSTInfo messageImprint does not match Authenticode signature bytes on '$Label'."
        }
    }
}

function Get-PePkcs7SignatureBlobs {
    param([Parameter(Mandatory = $true)][string]$PePath)

    $fs = [IO.File]::OpenRead($PePath)
    try {
        $br = [IO.BinaryReader]::new($fs)
        if ($fs.Length -lt 64) {
            throw "File too small to contain a PE header: $PePath"
        }
        if ($br.ReadUInt16() -ne 0x5A4D) {
            throw "Missing MZ DOS header in: $PePath"
        }
        $fs.Seek(60, [IO.SeekOrigin]::Begin) | Out-Null
        $peOffset = $br.ReadInt32()
        if ($peOffset -lt 64 -or ($peOffset + 24) -gt $fs.Length) {
            throw "Invalid PE header offset ($peOffset) in: $PePath"
        }
        $fs.Seek($peOffset, [IO.SeekOrigin]::Begin) | Out-Null
        if ($br.ReadUInt32() -ne 0x00004550) {
            throw "Missing PE\0\0 signature in: $PePath"
        }
        $null = $br.ReadUInt16() # Machine
        $null = $br.ReadUInt16() # NumberOfSections
        $null = $br.ReadUInt32() # TimeDateStamp
        $null = $br.ReadUInt32() # PointerToSymbolTable
        $null = $br.ReadUInt32() # NumberOfSymbols
        $sizeOfOpt = $br.ReadUInt16()
        $null = $br.ReadUInt16() # Characteristics

        $optStart = $peOffset + 24
        if ($sizeOfOpt -lt 112 -or ($optStart + $sizeOfOpt) -gt $fs.Length) {
            throw "Invalid PE optional header bounds in: $PePath"
        }
        $magic = $br.ReadUInt16()
        $secDirOffset = if ($magic -eq 0x020B) {
            $optStart + 144 # PE32+ DataDirectory[4] (Security)
        } elseif ($magic -eq 0x010B) {
            $optStart + 128 # PE32 DataDirectory[4] (Security)
        } else {
            throw ("Unsupported PE optional header magic 0x{0:X4} in: {1}" -f $magic, $PePath)
        }
        if (($secDirOffset + 8) -gt ($optStart + $sizeOfOpt)) {
            throw "PE optional header does not include Security DataDirectory in: $PePath"
        }
        $fs.Seek($secDirOffset, [IO.SeekOrigin]::Begin) | Out-Null
        $certFileOffset = [int64]$br.ReadUInt32()
        $certTableSize  = [int64]$br.ReadUInt32()
        if ($certFileOffset -le 0 -or $certTableSize -le 8) {
            throw "PE binary has no Authenticode Security Certificate Table: $PePath"
        }
        if (($certFileOffset + $certTableSize) -gt $fs.Length) {
            throw "PE Authenticode Certificate Table exceeds file length in: $PePath"
        }

        $blobs = New-Object System.Collections.Generic.List[byte[]]
        $pos = $certFileOffset
        $end = $certFileOffset + $certTableSize
        while (($pos + 8) -le $end) {
            $fs.Seek($pos, [IO.SeekOrigin]::Begin) | Out-Null
            $dwLength = [int64]$br.ReadUInt32()
            $null = $br.ReadUInt16() # wRevision
            $wCertType = $br.ReadUInt16()
            if ($dwLength -lt 8 -or ($pos + $dwLength) -gt $end) {
                throw "Malformed WIN_CERTIFICATE entry in PE Certificate Table: $PePath"
            }
            if ($wCertType -eq 0x0002) {
                $pkcsLen = [int]($dwLength - 8)
                $bytes = $br.ReadBytes($pkcsLen)
                if ($bytes.Length -ne $pkcsLen) {
                    throw "Truncated PKCS#7 WIN_CERTIFICATE entry in: $PePath"
                }
                $blobs.Add($bytes)
            }
            # WIN_CERTIFICATE entries are 8-byte aligned.
            $aligned = ($dwLength + 7) -band (-bnot 7L)
            $pos += $aligned
        }
        if ($blobs.Count -eq 0) {
            throw "PE Certificate Table contains no PKCS#7 SignedData signature in: $PePath"
        }
        return ,$blobs.ToArray()
    } finally {
        $fs.Dispose()
    }
}

function Assert-SignerInfoRfc3161AndDigest {
    param(
        [Parameter(Mandatory = $true)][System.Security.Cryptography.Pkcs.SignerInfo]$SignerInfo,
        [Parameter(Mandatory = $true)][string]$Label,
        [bool]$VerifySignatureAndTrust = $true
    )

    $digestOid = if ($null -ne $SignerInfo.DigestAlgorithm) { $SignerInfo.DigestAlgorithm.Value } else { "" }
    if (-not $script:WispStrongDigestOids.Contains($digestOid)) {
        throw "Authenticode CMS signer digest algorithm OID '$digestOid' on '$Label' is not allowed (SHA-256/384/512 required)."
    }

    $sigBytes = $SignerInfo.GetSignature()
    $foundRfc3161 = $false
    $foundLegacyOnly = $false
    foreach ($attr in $SignerInfo.UnsignedAttributes) {
        $attrOid = if ($null -ne $attr.Oid) { $attr.Oid.Value } else { "" }
        if ($attrOid -ceq $script:OID_RFC3161_COUNTERSIGN) {
            if ($attr.Values.Count -lt 1) {
                throw "Empty RFC 3161 timestamp attribute on '$Label'."
            }
            foreach ($val in $attr.Values) {
                $tsCms = [System.Security.Cryptography.Pkcs.SignedCms]::new()
                try {
                    $tsCms.Decode($val.RawData)
                } catch {
                    throw "Malformed RFC 3161 timestamp SignedCms token on '$Label': $($_.Exception.Message)"
                }
                $contentOid = if ($null -ne $tsCms.ContentInfo -and $null -ne $tsCms.ContentInfo.ContentType) {
                    $tsCms.ContentInfo.ContentType.Value
                } else { "" }
                if ($contentOid -cne $script:OID_TST_INFO) {
                    throw "Timestamp token on '$Label' has content OID '$contentOid' (expected RFC 3161 id-ct-TSTInfo '$($script:OID_TST_INFO)')."
                }
                if ($tsCms.SignerInfos.Count -lt 1) {
                    throw "RFC 3161 timestamp token on '$Label' has no TSA signer info."
                }
                $tsSigner = $tsCms.SignerInfos[0]
                $tsDigestOid = $tsSigner.DigestAlgorithm.Value
                if (-not $script:WispStrongDigestOids.Contains($tsDigestOid)) {
                    throw "RFC 3161 timestamp token on '$Label' uses weak TSA digest OID '$tsDigestOid' (SHA-256/384/512 required)."
                }
                # Verify TSTInfo ASN.1 structure, strong messageImprint hash algorithm, and exact
                # cryptographic binding to this Authenticode SignerInfo signature!
                Assert-Rfc3161TstInfoMatchesSignature `
                    -TstInfoBytes $tsCms.ContentInfo.Content `
                    -SignerSignatureBytes $sigBytes `
                    -Label $Label

                if ($VerifySignatureAndTrust) {
                    try {
                        # verifySignatureOnly = $false enforces BOTH cryptographic signature AND X.509 chain trust!
                        $tsCms.CheckSignature($false)
                    } catch {
                        throw "RFC 3161 timestamp token signature/trust check failed on '$Label': $($_.Exception.Message)"
                    }
                    $tsaCert = $tsSigner.Certificate
                    if ($null -eq $tsaCert) {
                        throw "RFC 3161 timestamp token on '$Label' is missing its TSA certificate."
                    }
                    $hasTsaEku = $false
                    foreach ($ext in $tsaCert.Extensions) {
                        if ($ext -is [System.Security.Cryptography.X509Certificates.X509EnhancedKeyUsageExtension]) {
                            foreach ($eku in $ext.EnhancedKeyUsages) {
                                if ($eku.Value -ceq $script:OID_EKU_TIMESTAMPING) {
                                    $hasTsaEku = $true
                                    break
                                }
                            }
                        }
                    }
                    if (-not $hasTsaEku) {
                        throw "RFC 3161 TSA certificate on '$Label' is missing id-kp-timeStamping EKU ($($script:OID_EKU_TIMESTAMPING))."
                    }
                }
                $foundRfc3161 = $true
            }
        } elseif ($attrOid -ceq $script:OID_LEGACY_COUNTERSIGN) {
            $foundLegacyOnly = $true
        }
    }

    if (-not $foundRfc3161) {
        if ($foundLegacyOnly) {
            throw "Authenticode signature on '$Label' contains only a legacy Authenticode timestamp ($($script:OID_LEGACY_COUNTERSIGN)); an RFC 3161 timestamp token ($($script:OID_RFC3161_COUNTERSIGN)) is required."
        }
        throw "Authenticode signature on '$Label' is missing an RFC 3161 timestamp token ($($script:OID_RFC3161_COUNTERSIGN))."
    }
}

function Assert-Pkcs7Rfc3161AndDigest {
    param(
        [Parameter(Mandatory = $true)][byte[]]$Pkcs7Bytes,
        [Parameter(Mandatory = $true)][string]$Label,
        [bool]$VerifySignatureAndTrust = $true,
        [bool]$RequireSpcIndirectData = $false
    )

    $cms = [System.Security.Cryptography.Pkcs.SignedCms]::new()
    try {
        $cms.Decode($Pkcs7Bytes)
    } catch {
        throw "Failed decoding PKCS#7 Authenticode signature on '$Label': $($_.Exception.Message)"
    }
    if ($cms.SignerInfos.Count -lt 1) {
        throw "PKCS#7 Authenticode signature on '$Label' has no SignerInfo."
    }

    $cmsContentOid = if ($null -ne $cms.ContentInfo -and $null -ne $cms.ContentInfo.ContentType) {
        $cms.ContentInfo.ContentType.Value
    } else { "" }
    if ($RequireSpcIndirectData -and $cmsContentOid -cne $script:OID_SPC_INDIRECT_DATA) {
        throw "PKCS#7 Authenticode signature on '$Label' has unexpected ContentType OID '$cmsContentOid' (expected SPC_INDIRECT_DATA '$($script:OID_SPC_INDIRECT_DATA)')."
    }
    if ($cmsContentOid -ceq $script:OID_SPC_INDIRECT_DATA) {
        $peImageDigestOid = Get-SpcIndirectDataDigestOid -ContentBytes $cms.ContentInfo.Content
        if (-not $script:WispStrongDigestOids.Contains($peImageDigestOid)) {
            throw "Authenticode PE image digest algorithm OID '$peImageDigestOid' on '$Label' is not allowed (SHA-256/384/512 required)."
        }
    }

    $primary = $cms.SignerInfos[0]
    Assert-SignerInfoRfc3161AndDigest -SignerInfo $primary -Label $Label -VerifySignatureAndTrust:$VerifySignatureAndTrust

    # Also validate any nested dual-signature (szOID_NESTED_SIGNATURE) so a weak nested entry cannot slip in.
    foreach ($attr in $primary.UnsignedAttributes) {
        if ($null -ne $attr.Oid -and $attr.Oid.Value -ceq $script:OID_NESTED_SIGNATURE) {
            foreach ($val in $attr.Values) {
                $nestedCms = [System.Security.Cryptography.Pkcs.SignedCms]::new()
                $nestedCms.Decode($val.RawData)
                if ($nestedCms.SignerInfos.Count -lt 1) {
                    throw "Nested Authenticode signature on '$Label' has no SignerInfo."
                }
                if ($null -ne $nestedCms.ContentInfo -and $null -ne $nestedCms.ContentInfo.ContentType -and $nestedCms.ContentInfo.ContentType.Value -ceq $script:OID_SPC_INDIRECT_DATA) {
                    $nestedPeOid = Get-SpcIndirectDataDigestOid -ContentBytes $nestedCms.ContentInfo.Content
                    if (-not $script:WispStrongDigestOids.Contains($nestedPeOid)) {
                        throw "Nested Authenticode PE image digest OID '$nestedPeOid' on '$Label' is not allowed (SHA-256/384/512 required)."
                    }
                }
                Assert-SignerInfoRfc3161AndDigest -SignerInfo $nestedCms.SignerInfos[0] -Label "$Label (nested)" -VerifySignatureAndTrust:$VerifySignatureAndTrust
            }
        }
    }
}

function Assert-AuthenticodeRfc3161File {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [string]$ExpectedPublisher = "",
        [string]$ExpectedPublisherThumbprint = "",
        [string]$ExpectedPublisherSubject = "",
        [switch]$SkipSigntool
    )

    $signature = Get-AuthenticodeSignature -LiteralPath $Path
    if ($signature.Status -ne 'Valid') {
        throw "Authenticode verification failed for ${Path}: $($signature.Status)"
    }
    if ($null -eq $signature.SignerCertificate) {
        throw "Missing signer certificate for $Path"
    }
    if ($null -eq $signature.TimeStamperCertificate) {
        throw "Missing trusted timestamp certificate on signed binary: $Path"
    }
    $certSigAlg = $signature.SignerCertificate.SignatureAlgorithm.FriendlyName
    if ($certSigAlg -match 'sha1|md5') {
        throw "Weak Authenticode certificate signature algorithm ($certSigAlg) on: $Path"
    }
    if (-not [string]::IsNullOrWhiteSpace($ExpectedPublisher)) {
        $gotCn = $signature.SignerCertificate.GetNameInfo(
            [System.Security.Cryptography.X509Certificates.X509NameType]::SimpleName,
            $false
        )
        if ($gotCn -cne $ExpectedPublisher.Trim()) {
            throw "Publisher CN mismatch on ${Path}: expected '$($ExpectedPublisher.Trim())', got '$gotCn'"
        }
    }
    if (-not [string]::IsNullOrWhiteSpace($ExpectedPublisherThumbprint)) {
        $wantThumb = $ExpectedPublisherThumbprint.Replace(' ', '').Trim().ToUpperInvariant()
        $gotThumb = $signature.SignerCertificate.Thumbprint.Replace(' ', '').Trim().ToUpperInvariant()
        if ($gotThumb -cne $wantThumb) {
            throw "Publisher thumbprint mismatch on ${Path}: expected $wantThumb, got $gotThumb"
        }
    }
    if (-not [string]::IsNullOrWhiteSpace($ExpectedPublisherSubject)) {
        if (-not $signature.SignerCertificate.Subject.Contains($ExpectedPublisherSubject, [StringComparison]::Ordinal)) {
            throw "Publisher subject mismatch on ${Path}: expected substring '$ExpectedPublisherSubject', got '$($signature.SignerCertificate.Subject)'"
        }
    }

    # Inspect the embedded PE PKCS#7 SignedData directly: enforces SHA-256/384/512 PE file digest
    # algorithm (`SPC_INDIRECT_DATA`) AND genuine RFC 3161 `TSTInfo` timestamp token + chain trust (`M5`).
    $blobs = Get-PePkcs7SignatureBlobs -PePath $Path
    foreach ($blob in $blobs) {
        Assert-Pkcs7Rfc3161AndDigest -Pkcs7Bytes $blob -Label $Path -VerifySignatureAndTrust $true -RequireSpcIndirectData $true
    }

    if (-not $SkipSigntool) {
        $signtool = Get-Command signtool -ErrorAction SilentlyContinue
        if ($signtool) {
            & $signtool.Source verify /pa /all /tw $Path | Out-Null
            if ($LASTEXITCODE -ne 0) {
                throw "signtool verify /pa /all /tw failed for $Path (exit $LASTEXITCODE)"
            }
        }
    }
}
