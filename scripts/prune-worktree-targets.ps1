<#
.SYNOPSIS
    Reports and optionally prunes Cargo `target/` directories across Git worktrees
    of this repository to reclaim tens to hundreds of GB of duplicated build artifacts.

.DESCRIPTION
    Runs in DRY-RUN mode by default and never deletes anything unless `-Apply` is passed.
    Automatically skips the current worktree (unless `-IncludeCurrent` is specified) and
    skips any `target/` directory with an active `.cargo-lock` held by a running build.

.EXAMPLE
    pwsh -File scripts/prune-worktree-targets.ps1
    pwsh -File scripts/prune-worktree-targets.ps1 -MergedOnly -Apply
    pwsh -File scripts/prune-worktree-targets.ps1 -MinAgeHours 24 -Apply
#>
param(
    [switch]$Apply,
    [switch]$IncludeCurrent,
    [switch]$MergedOnly,
    [int]$MinAgeHours = 0,
    [string]$MainRef = "origin/main"
)

$ErrorActionPreference = "Stop"
$RepoRoot = (Resolve-Path (Split-Path -Parent $PSScriptRoot)).Path
Push-Location $RepoRoot

function Get-DirectoryStats {
    param([string]$Path)
    $bytes = [int64]0
    $latest = [DateTime]::MinValue
    $opts = [System.IO.EnumerationOptions]::new()
    $opts.RecurseSubdirectories = $true
    $opts.IgnoreInaccessible = $true
    $opts.AttributesToSkip = [System.IO.FileAttributes]::ReparsePoint

    try {
        foreach ($info in [System.IO.DirectoryInfo]::new($Path).EnumerateFiles("*", $opts)) {
            $bytes += $info.Length
            if ($info.LastWriteTimeUtc -gt $latest) {
                $latest = $info.LastWriteTimeUtc
            }
        }
    } catch {}
    return @{ Bytes = $bytes; LatestWriteUtc = $latest }
}

function Test-CargoLockBusy {
    param([string]$TargetDir)
    $lockPath = Join-Path $TargetDir ".cargo-lock"
    if (-not (Test-Path -LiteralPath $lockPath)) {
        return $false
    }
    try {
        $fs = [System.IO.File]::Open(
            $lockPath,
            [System.IO.FileMode]::Open,
            [System.IO.FileAccess]::ReadWrite,
            [System.IO.FileShare]::None
        )
        $fs.Dispose()
        return $false
    } catch {
        return $true
    }
}

function Test-CommitMerged {
    param(
        [string]$Commit,
        [string]$BaseRef
    )
    if (-not $Commit) { return $false }
    & git merge-base --is-ancestor $Commit $BaseRef 2>$null
    return ($LASTEXITCODE -eq 0)
}

try {
    $porcelain = & git worktree list --porcelain
    if ($LASTEXITCODE -ne 0) {
        throw "git worktree list failed with exit code $LASTEXITCODE"
    }

    $worktrees = [System.Collections.Generic.List[hashtable]]::new()
    $cur = $null
    foreach ($line in $porcelain) {
        if ($line -match '^worktree (.+)$') {
            if ($cur) { $worktrees.Add($cur) }
            $cur = @{ Path = $Matches[1].Trim(); Head = ""; Branch = "(detached)" }
        } elseif ($cur -and $line -match '^HEAD ([0-9a-fA-F]+)$') {
            $cur.Head = $Matches[1].Trim()
        } elseif ($cur -and $line -match '^branch refs/heads/(.+)$') {
            $cur.Branch = $Matches[1].Trim()
        }
    }
    if ($cur) { $worktrees.Add($cur) }

    $currentNorm = $RepoRoot.TrimEnd('\', '/')
    $nowUtc = [DateTime]::UtcNow
    $rows = [System.Collections.Generic.List[PSCustomObject]]::new()

    foreach ($wt in $worktrees) {
        $wtPath = $wt.Path
        try { $wtPath = (Resolve-Path -LiteralPath $wtPath).Path } catch {}
        $targetDir = Join-Path $wtPath "target"
        if (-not (Test-Path -LiteralPath $targetDir -PathType Container)) {
            continue
        }

        $isCurrent = [string]::Equals($wtPath.TrimEnd('\', '/'), $currentNorm, [System.StringComparison]::OrdinalIgnoreCase)
        $stats = Get-DirectoryStats -Path $targetDir
        $ageHours = if ($stats.LatestWriteUtc -gt [DateTime]::MinValue) {
            [Math]::Round(($nowUtc - $stats.LatestWriteUtc).TotalHours, 1)
        } else {
            9999.0
        }
        $busy = Test-CargoLockBusy -TargetDir $targetDir

        $reason = "eligible"
        if ($isCurrent -and -not $IncludeCurrent) {
            $reason = "skip:current"
        } elseif ($busy) {
            $reason = "skip:cargo-lock-busy"
        } elseif ($MinAgeHours -gt 0 -and $ageHours -lt $MinAgeHours) {
            $reason = "skip:age<${MinAgeHours}h"
        } elseif ($MergedOnly -and -not (Test-CommitMerged -Commit $wt.Head -BaseRef $MainRef)) {
            $reason = "skip:unmerged"
        }

        $rows.Add([PSCustomObject]@{
            SizeGB    = [Math]::Round($stats.Bytes / 1GB, 2)
            Bytes     = $stats.Bytes
            AgeHours  = $ageHours
            Status    = $reason
            Branch    = $wt.Branch
            TargetDir = $targetDir
        })
    }

    $sorted = @($rows | Sort-Object -Property Bytes -Descending)
    if ($sorted.Count -eq 0) {
        Write-Host "No Git worktrees with a local target/ directory were found." -ForegroundColor Green
        return
    }

    $totalBytes = [int64](($sorted | Measure-Object -Property Bytes -Sum).Sum)
    $eligible = @($sorted | Where-Object { $_.Status -eq "eligible" })
    $reclaimBytes = if ($eligible.Count -gt 0) {
        [int64](($eligible | Measure-Object -Property Bytes -Sum).Sum)
    } else {
        [int64]0
    }

    Write-Host "`nWorktree Cargo target/ inventory ($($sorted.Count) worktrees, $([Math]::Round($totalBytes / 1GB, 2)) GB total):" -ForegroundColor Cyan
    $sorted | Format-Table -AutoSize SizeGB, AgeHours, Status, Branch, TargetDir

    if (-not $Apply) {
        Write-Host "DRY RUN: $([Math]::Round($reclaimBytes / 1GB, 2)) GB across $($eligible.Count) eligible worktree target/ dir(s) would be removed." -ForegroundColor Yellow
        Write-Host "Re-run with -Apply to delete eligible target/ directories (source files and Git state are untouched)." -ForegroundColor Yellow
        return
    }

    $freedBytes = [int64]0
    $removed = 0
    foreach ($item in $eligible) {
        Write-Host "Removing $($item.TargetDir) ($($item.SizeGB) GB)..." -ForegroundColor Cyan
        try {
            Remove-Item -LiteralPath $item.TargetDir -Recurse -Force
            $freedBytes += $item.Bytes
            $removed += 1
        } catch {
            Write-Warning "Failed to remove $($item.TargetDir): $($_.Exception.Message)"
        }
    }

    Write-Host "`nPruned $removed target/ dir(s), reclaimed $([Math]::Round($freedBytes / 1GB, 2)) GB." -ForegroundColor Green
}
finally {
    Pop-Location
}
