# One-time setup of this PC for the agent automation (see CLAUDE.md).
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\agents\setup.ps1
# Checks the tools and logins, installs the git hooks, writes station.toml, and
# (for a repository admin, asking first) creates the labels, branches and rulesets.
# Exits 1 with the command to run when something is missing.
# -NonInteractive  never asks (run.ps1 passes it: it may be the scheduled task); the GitHub
#                  setup is then only described, not done.
param([switch]$NonInteractive)
$ErrorActionPreference = 'Continue'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
Set-Location $root

function Stop-Setup([string]$what, [string]$command) {
    Write-Host "setup: $what"
    Write-Host "  run: $command"
    exit 1
}

# 1. Tools.
$tools = [ordered]@{
    git    = 'winget install --id Git.Git -e'
    cargo  = 'winget install --id Rustlang.Rustup -e   (then open a new terminal)'
    gh     = 'winget install --id GitHub.cli -e   (then open a new terminal)'
    claude = 'irm https://claude.ai/install.ps1 | iex   (then open a new terminal)'
}
foreach ($t in $tools.Keys) {
    if (-not (Get-Command $t -ErrorAction SilentlyContinue)) {
        Stop-Setup "$t is not installed." $tools[$t]
    }
}

# 2. Logins.
& gh auth status *> $null
if ($LASTEXITCODE -ne 0) { Stop-Setup 'gh is not logged in.' 'gh auth login' }
$claudeOk = $false
try {
    $status = (& claude auth status 2>$null) -join "`n" | ConvertFrom-Json
    $claudeOk = [bool]$status.loggedIn
} catch { }
if (-not $claudeOk) { Stop-Setup 'claude is not logged in.' 'claude auth login' }

# 3. Hooks and this PC's station.toml.
& cargo xtask install-hooks
if ($LASTEXITCODE -ne 0) { Stop-Setup 'cargo xtask install-hooks failed.' 'cargo xtask install-hooks' }
& cargo xtask agents station --refresh
if ($LASTEXITCODE -ne 0) { Stop-Setup 'cargo xtask agents station failed.' 'cargo xtask agents station --refresh' }

# 4. GitHub: labels, branches, rulesets (admins only, asks first).
$isAdmin = (& gh api 'repos/{owner}/{repo}' --jq .permissions.admin 2>$null) -eq 'true'
if ($isAdmin) {
    $labels = (& gh label list --limit 200 --json name --jq '.[].name' 2>$null)
    if ($labels -notcontains 'status:needs-human') {
        $answer = 'n'
        if ($NonInteractive) {
            Write-Host 'The GitHub labels and branches are not set up yet; an admin runs: cargo xtask agents bootstrap-repo'
        } else {
            $answer = Read-Host 'Set up labels, branches and rulesets on GitHub now? (y/N)'
        }
        if ($answer -match '^[yY]') {
            & cargo xtask agents bootstrap-repo
            if ($LASTEXITCODE -ne 0) { Stop-Setup 'bootstrap-repo failed.' 'cargo xtask agents bootstrap-repo --dry-run' }
        }
    }
} else {
    Write-Host 'Not a repository admin: skipping the GitHub setup (an admin runs this script once).'
}

# 5. Summary (station.toml is read back, never assumed).
$toml = Get-Content (Join-Path $root 'station.toml') -Raw
$id = [regex]::Match($toml, '(?m)^id\s*=\s*"([^"]+)"').Groups[1].Value
$hw = [regex]::Match($toml, '(?m)^is_station\s*=\s*(true|false)').Groups[1].Value
Write-Host ''
Write-Host "station id: $id"
Write-Host ('hardware station: ' + $(if ($hw -eq 'true') { 'yes' } else { 'no' }))
Write-Host 'next: powershell -NoProfile -ExecutionPolicy Bypass -File scripts\agents\run.ps1'
exit 0
