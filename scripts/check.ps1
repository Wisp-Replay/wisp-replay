<#
.SYNOPSIS
    Runs the local Wisp verification suite mirroring GitHub Actions CI:
      1. Workspace markdown link integrity (_tools/links.py)
      2. Rust formatting check (cargo fmt --all -- --check)
      3. Strict Clippy lints (cargo clippy --all-targets -- -D warnings)
      4. Test suite (cargo test --all-targets)

.EXAMPLE
    pwsh -File scripts/check.ps1
    pwsh -File scripts/check.ps1 -FixFmt
    pwsh -File scripts/check.ps1 -ChangedOnly -LowPriority
    pwsh -File scripts/check.ps1 -Package replay-core,replay-mux -Jobs 4
    pwsh -File scripts/check.ps1 -IncludeReleaseCheck
#>
param(
    [switch]$FixFmt,
    [switch]$IncludeReleaseCheck,
    [switch]$SkipLinks,
    [switch]$ChangedOnly,
    [switch]$LowPriority,
    [string[]]$Package = @(),
    [int]$Jobs = 0,
    [string]$BaseRef = "origin/main"
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot
Push-Location $RepoRoot

function Invoke-Step {
    param(
        [string]$Label,
        [scriptblock]$Action
    )
    Write-Host "`n==> $Label" -ForegroundColor Cyan
    & $Action
    if ($LASTEXITCODE -ne 0) {
        throw "$Label failed with exit code $LASTEXITCODE"
    }
}

function Resolve-ChangedScope {
    param([string]$Ref)

    $changed = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::OrdinalIgnoreCase)

    $mergeBase = $null
    try {
        $mb = (& git merge-base HEAD $Ref 2>$null)
        if ($LASTEXITCODE -eq 0 -and $mb) {
            $mergeBase = ($mb | Select-Object -First 1).Trim()
        }
    } catch {}

    if ($mergeBase) {
        foreach ($line in (& git diff --name-only "$mergeBase..HEAD" 2>$null)) {
            if ($line.Trim()) { [void]$changed.Add($line.Trim()) }
        }
    }
    foreach ($line in (& git diff --name-only 2>$null)) {
        if ($line.Trim()) { [void]$changed.Add($line.Trim()) }
    }
    foreach ($line in (& git diff --cached --name-only 2>$null)) {
        if ($line.Trim()) { [void]$changed.Add($line.Trim()) }
    }
    foreach ($line in (& git ls-files --others --exclude-standard 2>$null)) {
        if ($line.Trim()) { [void]$changed.Add($line.Trim()) }
    }

    if ($changed.Count -eq 0) {
        return @{ Mode = "none"; Packages = @() }
    }

    $reverseDeps = @{
        "replay-app"          = @()
        "replay-ui"           = @("replay-app")
        "replay-export"       = @("replay-app")
        "replay-audio"        = @("replay-app")
        "replay-triggers"     = @("replay-ui", "replay-app")
        "replay-mux"          = @("replay-export", "replay-app")
        "replay-encode"       = @("replay-export", "replay-app")
        "replay-capture"      = @("replay-encode", "replay-export", "replay-app")
        "wisp-ipc"            = @("wisp-install-common", "wisp-maintenance", "wisp-setup", "replay-ui", "replay-app")
        "wisp-install-common" = @("wisp-maintenance", "wisp-setup", "replay-app")
        "wisp-maintenance"    = @()
        "wisp-setup"          = @()
    }

    $pkgs = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::OrdinalIgnoreCase)
    $needsWorkspace = $false
    $anyRust = $false

    foreach ($p in $changed) {
        $norm = $p -replace "\\", "/"
        if ($norm -match '^(Cargo\.toml|Cargo\.lock|rust-toolchain\.toml|\.cargo/)') {
            $anyRust = $true
            $needsWorkspace = $true
            break
        }
        if ($norm -match '^crates/([^/]+)/') {
            $anyRust = $true
            $crate = $Matches[1]
            if ($crate -eq "replay-core" -or -not $reverseDeps.ContainsKey($crate)) {
                $needsWorkspace = $true
                break
            }
            [void]$pkgs.Add($crate)
            foreach ($dep in $reverseDeps[$crate]) {
                [void]$pkgs.Add($dep)
            }
        }
    }

    if (-not $anyRust) {
        return @{ Mode = "none"; Packages = @() }
    }
    if ($needsWorkspace) {
        return @{ Mode = "workspace"; Packages = @() }
    }
    return @{ Mode = "packages"; Packages = @($pkgs | Sort-Object) }
}

try {
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        $CargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
        if (Test-Path $CargoBin) {
            $env:PATH = "$CargoBin;$env:PATH"
        }
    }

    if ($LowPriority) {
        try {
            (Get-Process -Id $PID).PriorityClass = [System.Diagnostics.ProcessPriorityClass]::BelowNormal
        } catch {}
    }

    $EffectiveJobs = $Jobs
    if ($EffectiveJobs -le 0 -and $LowPriority) {
        $cores = [Environment]::ProcessorCount
        $EffectiveJobs = [Math]::Max(2, [int][Math]::Floor($cores / 2))
    }
    if ($EffectiveJobs -gt 0) {
        $env:CARGO_BUILD_JOBS = "$EffectiveJobs"
    }

    # Non-blocking worktree hygiene advisory: separate worktree target/ dirs duplicate 10-30 GB
    # each and deep worktree paths can exceed Windows' 32,767-char CreateProcess command limit.
    $gitMarker = Get-Item (Join-Path $RepoRoot ".git") -Force -ErrorAction SilentlyContinue
    if ($gitMarker -is [System.IO.FileInfo] -and -not $env:CARGO_TARGET_DIR -and -not $env:RUSTC_WRAPPER) {
        Write-Host "[tip] Running in a Git worktree without CARGO_TARGET_DIR or RUSTC_WRAPPER." -ForegroundColor Yellow
        Write-Host "      Set a short shared CARGO_TARGET_DIR (e.g. C:\cargo-target\wisp) or sccache to avoid" -ForegroundColor Yellow
        Write-Host "      duplicating multi-GB target/ dirs and Windows os error 206 path-length limits." -ForegroundColor Yellow
        Write-Host "      Prune stale worktree targets with: pwsh -File scripts/prune-worktree-targets.ps1" -ForegroundColor Yellow
    }

    if (-not $SkipLinks -and (Test-Path (Join-Path $RepoRoot "_tools/links.py"))) {
        $Python = Get-Command python -ErrorAction SilentlyContinue
        if (-not $Python) { $Python = Get-Command python3 -ErrorAction SilentlyContinue }
        if ($Python) {
            Invoke-Step "Workspace link integrity (_tools/links.py)" {
                & $Python.Source -I _tools/links.py
            }
        }
    }

    $TargetPackages = @($Package | Where-Object { $_ -and $_.Trim() })
    $SkipRust = $false

    if ($TargetPackages.Count -eq 0 -and $ChangedOnly) {
        $scope = Resolve-ChangedScope -Ref $BaseRef
        if ($scope.Mode -eq "none") {
            Write-Host "`n==> No Rust/Cargo changes detected (-ChangedOnly); skipping Cargo checks." -ForegroundColor Green
            $SkipRust = $true
        } elseif ($scope.Mode -eq "packages") {
            $TargetPackages = $scope.Packages
            Write-Host "`n==> Scoped Rust checks (-ChangedOnly) to: $($TargetPackages -join ', ')" -ForegroundColor Cyan
        } else {
            Write-Host "`n==> Core/workspace Cargo changes detected (-ChangedOnly); running full workspace checks." -ForegroundColor Cyan
        }
    }

    if (-not $SkipRust) {
        $CargoJobArgs = @()
        if ($EffectiveJobs -gt 0) {
            $CargoJobArgs = @("-j", "$EffectiveJobs")
        }

        if ($FixFmt) {
            Invoke-Step "Format workspace (cargo fmt --all)" {
                cargo fmt --all
            }
        } else {
            Invoke-Step "Formatting check (cargo fmt --all -- --check)" {
                cargo fmt --all -- --check
            }
        }

        $ScopeArgs = @()
        if ($TargetPackages.Count -gt 0) {
            foreach ($pkg in $TargetPackages) {
                $ScopeArgs += @("-p", $pkg)
            }
            $ScopeLabel = $TargetPackages -join ", "
        } else {
            $ScopeArgs = @("--workspace")
            $ScopeLabel = "workspace"
        }

        Invoke-Step "Clippy lints ($ScopeLabel)" {
            & cargo clippy @CargoJobArgs @ScopeArgs --all-targets -- -D warnings
        }

        Invoke-Step "Tests ($ScopeLabel)" {
            & cargo test @CargoJobArgs @ScopeArgs --all-targets
        }

        if ($IncludeReleaseCheck) {
            Invoke-Step "Release binary build check (cargo check --release -p replay-app --bin wisp)" {
                & cargo check @CargoJobArgs --release -p replay-app --bin wisp
            }
        }
    }

    Write-Host "`nAll checks passed!" -ForegroundColor Green
}
finally {
    Pop-Location
}
