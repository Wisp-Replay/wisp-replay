<#
.SYNOPSIS
    Alternating A/B benchmark harness (A B, B A) for comparing two Git refs on Windows.
.DESCRIPTION
    Modeled on alternating paired runs so Windows Defender, thermal boost, and background
    jitter affect both refs symmetrically. Runs an arbitrary PowerShell command or Cargo
    bench/test target across alternating pairs and prints median + delta.
.EXAMPLE
    pwsh -File scripts/bench-ab.ps1 -RefA main -RefB HEAD -Pairs 4 -Command "cargo test --release -p replay-mux -- --nocapture"
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$RefA,
    [Parameter(Mandatory = $true)][string]$RefB,
    [Parameter(Mandatory = $true)][string]$Command,
    [int]$Pairs = 4,
    [int]$Warmup = 1
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$TempBase = Join-Path ([System.IO.Path]::GetTempPath()) ("wisp-ab-" + [Guid]::NewGuid().ToString("N").Substring(0, 8))
$DirA = Join-Path $TempBase "A"
$DirB = Join-Path $TempBase "B"

function Get-Median([double[]]$Values) {
    $sorted = $Values | Sort-Object
    $n = $sorted.Count
    if ($n -eq 0) { return 0.0 }
    if ($n % 2 -eq 1) { return [double]$sorted[[int]($n / 2)] }
    return ([double]$sorted[($n / 2) - 1] + [double]$sorted[$n / 2]) / 2.0
}

function Invoke-Timed([string]$WorkDir, [string]$Label) {
    Push-Location $WorkDir
    try {
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        Invoke-Expression $Command | Out-Null
        if ($LASTEXITCODE -ne 0) {
            throw "Command failed for $Label with exit code $LASTEXITCODE"
        }
        $sw.Stop()
        return $sw.Elapsed.TotalMilliseconds
    } finally {
        Pop-Location
    }
}

try {
    New-Item -ItemType Directory -Path $TempBase -Force | Out-Null
    & git -C $RepoRoot worktree add --detach $DirA $RefA | Out-Null
    & git -C $RepoRoot worktree add --detach $DirB $RefB | Out-Null

    Write-Host "==> Warming up ($Warmup run(s) per ref)..." -ForegroundColor Cyan
    for ($w = 0; $w -lt $Warmup; $w++) {
        [void](Invoke-Timed $DirA "warmup-A")
        [void](Invoke-Timed $DirB "warmup-B")
    }

    $samplesA = [System.Collections.Generic.List[double]]::new()
    $samplesB = [System.Collections.Generic.List[double]]::new()

    for ($p = 1; $p -le $Pairs; $p++) {
        $aFirst = ($p % 2 -eq 1)
        if ($aFirst) {
            $ta = Invoke-Timed $DirA "A#$p"
            $tb = Invoke-Timed $DirB "B#$p"
        } else {
            $tb = Invoke-Timed $DirB "B#$p"
            $ta = Invoke-Timed $DirA "A#$p"
        }
        $samplesA.Add($ta)
        $samplesB.Add($tb)
        Write-Host ("Pair {0}/{1} ({2}): A={3:N1} ms  B={4:N1} ms  delta={5:+0.0;-0.0;0.0} ms" -f $p, $Pairs, $(if ($aFirst) { "A->B" } else { "B->A" }), $ta, $tb, ($tb - $ta))
    }

    $medA = Get-Median $samplesA.ToArray()
    $medB = Get-Median $samplesB.ToArray()
    $pct = if ($medA -gt 0) { (($medB - $medA) / $medA) * 100.0 } else { 0.0 }

    Write-Host ""
    Write-Host ("Median A ({0}): {1:N1} ms" -f $RefA, $medA) -ForegroundColor Green
    Write-Host ("Median B ({0}): {1:N1} ms" -f $RefB, $medB) -ForegroundColor Green
    Write-Host ("Delta (B - A): {0:+0.0;-0.0;0.0} ms ({1:+0.00;-0.00;0.00}%)" -f ($medB - $medA), $pct) -ForegroundColor Cyan
} finally {
    & git -C $RepoRoot worktree remove --force $DirA 2>$null | Out-Null
    & git -C $RepoRoot worktree remove --force $DirB 2>$null | Out-Null
    Remove-Item -Recurse -Force $TempBase -ErrorAction SilentlyContinue
}
