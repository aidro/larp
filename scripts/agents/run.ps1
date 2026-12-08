# The agent loop (see CLAUDE.md): asks GitHub for this PC's next job and runs it.
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\agents\run.ps1 [-Once] [-Release] [-MaxJobs 20]
# -Once       one job (or none)
# -Release    treat this as a good point: a release-writer job once
# -DryRun     read-only: print the next job and what would start, claim and start nothing
# -Install    register the Windows scheduled task 'larp agents' (hourly, while logged on)
# -Uninstall  remove it
#
# It runs in a checkout of its own (a worktree), never in one a person works in: before every
# job it puts that checkout back at origin/agents/next (detached, `git reset --hard`,
# `git clean -fd`; ignored files such as station.toml and agent-runs\ stay). Every loop command
# runs from agent-runs\bin\xtask-guard.exe, built from origin/agents/next and rebuilt when that
# moves, never from the checkout an agent last changed. With no work it stops; the hourly task
# starts the next run.
param(
    [switch]$Once,
    [switch]$Release,
    [int]$MaxJobs = 20,
    [switch]$DryRun,
    [switch]$Install,
    [switch]$Uninstall
)
$ErrorActionPreference = 'Continue'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
Set-Location $root
$taskName = 'larp agents'
$next = 'origin/agents/next'
# xtask's exit codes: no work, not ready to release, a PR that waits.
$codeNoWork = 3
$codeNotReady = 4
$codeWait = 5

function Write-Log([string]$msg) { Write-Host ("[{0}] {1}" -f (Get-Date -Format 'HH:mm:ss'), $msg) }

if ($Uninstall) {
    if (Get-ScheduledTask -TaskName $taskName -ErrorAction SilentlyContinue) {
        Unregister-ScheduledTask -TaskName $taskName -Confirm:$false
        Write-Log "removed the scheduled task '$taskName'"
    } else {
        Write-Log "no scheduled task '$taskName'; nothing to remove"
    }
    exit 0
}
if ($Install) {
    $answer = Read-Host "Register the scheduled task '$taskName' (run.ps1 -MaxJobs 20 every hour while you are logged on)? (y/N)"
    if ($answer -notmatch '^[yY]') { Write-Log 'not registered'; exit 0 }
    $script = Join-Path $PSScriptRoot 'run.ps1'
    $action = New-ScheduledTaskAction -Execute 'powershell.exe' -WorkingDirectory $root `
        -Argument "-NoProfile -ExecutionPolicy Bypass -File `"$script`" -MaxJobs 20"
    $trigger = New-ScheduledTaskTrigger -Once -At (Get-Date) -RepetitionInterval (New-TimeSpan -Hours 1)
    $settings = New-ScheduledTaskSettingsSet -MultipleInstances IgnoreNew -StartWhenAvailable
    $principal = New-ScheduledTaskPrincipal -UserId ([Security.Principal.WindowsIdentity]::GetCurrent().Name) -LogonType Interactive
    Register-ScheduledTask -TaskName $taskName -Action $action -Trigger $trigger -Settings $settings -Principal $principal | Out-Null
    Write-Log "registered the scheduled task '$taskName'"
    exit 0
}

# The loop's checkout is reset before every job, so it must be one nobody works in: detached
# (as `git worktree add --detach <dir> origin/agents/next` leaves it) or on an agent branch.
$agentBranch = '^(feat|fix|perf|refactor|test|docs|ci|build|chore|revert)/[0-9]+-[a-z0-9-]+$'
$branch = ((& git rev-parse --abbrev-ref HEAD 2>$null) -join '').Trim()
if (-not $DryRun -and $branch -ne 'HEAD' -and $branch -notmatch $agentBranch) {
    Write-Log "this checkout is on '$branch': run.ps1 resets its checkout before every job, so it runs in a worktree of its own"
    Write-Log "  run: git worktree add --detach ..\port-agents $next   (then run.ps1 from there)"
    exit 1
}

# A PC without station.toml is set up first, not failed (never asking: this may be the scheduled task).
if (-not (Test-Path (Join-Path $root 'station.toml'))) {
    Write-Log 'no station.toml: running setup.ps1 first'
    & powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot 'setup.ps1') -NonInteractive
    if ($LASTEXITCODE -ne 0) { exit 1 }
}

# Each PC builds for its own CPU (station.toml), for this process only.
$rf = [regex]::Match((Get-Content (Join-Path $root 'station.toml') -Raw), '(?m)^rustflags\s*=\s*"([^"]*)"')
if ($rf.Success -and -not $env:RUSTFLAGS) { $env:RUSTFLAGS = $rf.Groups[1].Value }

# Every gh call works on the fork (origin). gh prefers a remote named 'upstream',
# which is larpcity/larp; the agents never work there.
$originUrl = (& git -C $root remote get-url origin).Trim()
$m = [regex]::Match($originUrl, 'github\.com[:/]([^/]+/[^/]+?)(\.git)?$')
if (-not $m.Success) { throw "origin is not a GitHub repository: $originUrl" }
if ($m.Groups[1].Value -ieq 'larpcity/larp') { throw 'origin is larpcity/larp; the agents work only in the fork' }
$env:GH_REPO = $m.Groups[1].Value

# Marks every agent process for the guard (the hook in .claude/settings.json).
$env:VICTORY_AGENT = '1'
# The prebuilt xtask works on this checkout, wherever it was built.
$env:XTASK_ROOT = $root

$binDir = Join-Path $root 'agent-runs\bin'
# The dry run builds a copy of its own from this checkout and never replaces the guard.
if ($DryRun) {
    $xt = Join-Path $binDir 'xtask-dryrun.exe'
} else {
    $xt = Join-Path $binDir 'xtask-guard.exe'
}
$builtFile = "$xt.sha"
$checkoutBuilt = $false

# Builds xtask from origin/agents/next (or, before it exists and in a dry run, this checkout)
# into $xt and records what it was built from. False if it could not.
function Build-Xtask([string]$want) {
    New-Item -ItemType Directory -Force $binDir | Out-Null
    $src = $root
    $tmp = $null
    if ($want -ne 'checkout') {
        $tmp = Join-Path ([IO.Path]::GetTempPath()) ('xtask-' + [guid]::NewGuid().ToString('N').Substring(0, 8))
        & git worktree add --detach $tmp $want *> $null
        if ($LASTEXITCODE -ne 0) { Write-Log "could not check out $want to build xtask"; return $false }
        $src = $tmp
    }
    Write-Log ('building xtask from ' + $(if ($tmp) { "$next ($want)" } else { 'this checkout' }))
    $old = $env:CARGO_TARGET_DIR
    $targetDir = if ($old) { $old } else { Join-Path $root 'agent-runs\target' }
    $env:CARGO_TARGET_DIR = $targetDir
    & cargo build --release --quiet --locked --package xtask --manifest-path (Join-Path $src 'Cargo.toml')
    $ok = ($LASTEXITCODE -eq 0)
    $env:CARGO_TARGET_DIR = $old
    if ($ok) {
        try {
            Copy-Item (Join-Path $targetDir 'release\xtask.exe') $xt -Force -ErrorAction Stop
            Set-Content -Path $builtFile -Value $want -Encoding ascii -ErrorAction Stop
        } catch {
            Write-Log "could not install the new xtask at $xt ($($_.Exception.Message))"
            $ok = $false
        }
    }
    if ($tmp) { & git worktree remove --force $tmp *> $null }
    return $ok
}

# What xtask should be built from now: origin/agents/next's commit, or 'checkout'.
function Get-XtaskSource {
    if ($DryRun) { return 'checkout' }
    $sha = ((& git rev-parse --verify --quiet "refs/remotes/$next" 2>$null) -join '').Trim()
    if ($LASTEXITCODE -ne 0 -or -not $sha) { return 'checkout' }
    return $sha
}

# Rebuilds $xt when origin/agents/next moved. A failed rebuild keeps the copy there is (and
# tries again next time); without any copy the loop cannot run.
function Update-Xtask {
    $want = Get-XtaskSource
    $have = ''
    if (Test-Path $builtFile) { $have = "$(Get-Content $builtFile -Raw)".Trim() }
    if ((Test-Path $xt) -and $have -eq $want -and $want -ne 'checkout') { return $true }
    # A build from this checkout is made once per run.
    if ($want -eq 'checkout' -and $script:checkoutBuilt) { return $true }
    if (Build-Xtask $want) {
        if ($want -eq 'checkout') { $script:checkoutBuilt = $true }
        return $true
    }
    if (Test-Path $xt) { Write-Log 'building xtask failed; keeping the copy there is'; return $true }
    return $false
}

# Puts this checkout back at origin/agents/next before a job, keeping ignored files.
function Reset-Checkout {
    & git rev-parse --verify --quiet "refs/remotes/$next" *> $null
    if ($LASTEXITCODE -ne 0) { Write-Log "no $next yet: the checkout is not reset"; return $true }
    & git checkout --quiet --force --detach $next
    if ($LASTEXITCODE -ne 0) { Write-Log "could not check out $next"; return $false }
    & git reset --quiet --hard $next
    if ($LASTEXITCODE -ne 0) { Write-Log 'git reset --hard failed'; return $false }
    & git clean -fdq
    if ($LASTEXITCODE -ne 0) { Write-Log 'git clean -fd failed'; return $false }
    return $true
}

# What a job can change on its item (labels but the claim's, comment counts), as one line; $null if unreadable.
function Get-Snapshot($job) {
    if ($job.number -eq 0) { return $null }
    $a = @('agents', 'snapshot', "$($job.number)")
    if ($job.kind -eq 'pr') { $a += '--pr' }
    $out = ((& $xt @a 2>$null) -join '')
    if ($LASTEXITCODE -ne 0) { return $null }
    return $out
}

# Takes this station's claim off the item, whatever the job's exit code; a failed run also counts
# against the item's attempts budget (after it the router sets status:needs-human).
function Invoke-ReleaseClaim($job, [bool]$failed) {
    if ($job.number -eq 0) { return }
    $a = @('agents', 'release-claim', "$($job.number)")
    if ($failed) { $a += @('--failed', "$($job.agent)") }
    & $xt @a 2>&1 | ForEach-Object { "$_" } | Out-Host
    if ($LASTEXITCODE -ne 0) { Write-Log "releasing the claim on #$($job.number) failed (exit $LASTEXITCODE); it expires after claim_hours" }
}

Write-Log 'git fetch origin'
& git fetch origin --prune
if ($LASTEXITCODE -ne 0) { Write-Log 'git fetch failed (offline?); continuing with what is local' }
if (-not (Update-Xtask)) { Write-Log 'building xtask failed; not starting agents'; exit 1 }

# This PC's ids, for the agents (they cannot run `cargo xtask agents station`): the station id
# labels claims, the hardware id ends their comments.
$stationId = ([regex]::Match((Get-Content (Join-Path $root 'station.toml') -Raw), '(?m)^id\s*=\s*"([^"]*)"')).Groups[1].Value
$hardwareId = ''
$stationInfo = ((& $xt agents station) -join ' ')
$hw = [regex]::Match($stationInfo, 'hardware (\S+?)\)')
if ($hw.Success) { $hardwareId = $hw.Groups[1].Value }
$env:VICTORY_STATION_ID = $stationId
$env:VICTORY_HARDWARE_ID = $hardwareId

$logDir = Join-Path $root 'agent-runs'
New-Item -ItemType Directory -Force $logDir | Out-Null
$jobsRun = 0
$release = $Release

while ($jobsRun -lt $MaxJobs) {
    & git fetch origin --prune *> $null
    if (-not (Update-Xtask)) { Write-Log 'no xtask to run the loop with; stopping'; exit 1 }
    if (-not $DryRun) {
        if (-not (Reset-Checkout)) { Write-Log 'could not reset the checkout; stopping'; exit 1 }
    }
    $nextArgs = @('agents', 'next')
    if ($release) { $nextArgs += '--release' }
    if ($DryRun) { $nextArgs += '--dry-run' }
    $json = (& $xt @nextArgs) -join "`n"
    $code = $LASTEXITCODE
    if ($code -eq $codeNoWork) {
        Write-Log 'no work; stopping (the hourly task starts the next run)'
        exit 0
    }
    if ($code -ne 0) { Write-Log "agents next failed (exit $code)"; exit 1 }
    try { $job = $json | ConvertFrom-Json } catch { Write-Log "next printed no job: $json"; exit 1 }
    $release = $false
    $before = $null
    $waiting = $false
    $jobsRun++
    $name = $job.agent
    $stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
    $log = Join-Path $logDir "$stamp-$name-$($job.number).log"
    Write-Log "job ${jobsRun}/${MaxJobs}: $name #$($job.number) ($($job.kind))"

    if ($name -eq 'merge' -or $name -eq 'station-run') {
        $cmd = @('agents', $name, "$($job.number)")
        $shown = 'xtask ' + ($cmd -join ' ')
        if ($DryRun) { Write-Log "dry run: would start: $shown"; exit 0 }
        Write-Log "starting: $shown (log: $log)"
        & $xt @cmd 2>&1 | ForEach-Object { "$_" } | Tee-Object -FilePath $log | Out-Host
        $rc = $LASTEXITCODE
        # A PR that waits (CI running, the branch updated, back to the reviewer or a station) has not failed.
        if ($name -eq 'merge' -and $rc -eq $codeWait) { $waiting = $true; $rc = 0 }
    } else {
        if ($name -eq 'release-writer') {
            # The facts and the gate come first: exit 4 means not ready (said on the staging PR), so no agent.
            if ($DryRun) { Write-Log 'dry run: would run: xtask agents release' }
            else {
                & $xt agents release 2>&1 | ForEach-Object { "$_" } | Tee-Object -FilePath $log | Out-Host
                $rc = $LASTEXITCODE
                if ($rc -eq $codeNotReady) { Write-Log 'not ready to release yet (a draft staging PR waits for a station run, or the reason is on it); stopping'; exit 0 }
                if ($rc -ne 0) { Write-Log "release facts failed (exit $rc, see $log); stopping"; exit 1 }
            }
        }
        # The agent's own tools from its .claude/agents file (xtask agents allowed-tools);
        # anything else is refused (dontAsk), never prompted for.
        $allowed = ((& $xt agents allowed-tools $name) -join '')
        if ($LASTEXITCODE -ne 0 -or -not $allowed) {
            Write-Log "$name #$($job.number) is stuck: no tool list for the agent; continuing"
            if (-not $DryRun) { Invoke-ReleaseClaim $job $true }
            if ($DryRun -or $Once) { exit 1 }
            continue
        }
        $claimNote = 'This PC''s station (' + $stationId + ') has claimed #' + $job.number + ' for you as ' + $name + '; the `status:in-progress` and `station:' + $stationId + '` labels are that claim. Hardware id for your comments: ' + $hardwareId + '. '
        $prompt = $claimNote + $job.prompt
        $cmd = @('-p', $prompt, '--agent', $name, '--permission-mode', 'dontAsk', '--allowedTools', $allowed)
        $shown = 'claude -p "<prompt>" --agent ' + $name + ' --permission-mode dontAsk --allowedTools "' + $allowed + '"   (VICTORY_AGENT=1, VICTORY_AGENT_NAME=' + $name + ', run from ' + $root + ')'
        if ($DryRun) {
            Write-Log "dry run: would start: $shown"
            Write-Log "prompt: $prompt"
            exit 0
        }
        Write-Log "starting: $shown (log: $log)"
        $before = Get-Snapshot $job
        # The guard reads which agent this is (only the reviewer posts the reviewer's verdict).
        $env:VICTORY_AGENT_NAME = $name
        & claude @cmd 2>&1 | ForEach-Object { "$_" } | Out-File -FilePath $log -Encoding utf8
        $rc = $LASTEXITCODE
        Remove-Item Env:\VICTORY_AGENT_NAME -ErrorAction SilentlyContinue
    }
    # An agent that exits 0 but leaves its item's labels and comments as they were did nothing.
    $noChange = $false
    if ($rc -eq 0 -and $before) {
        $after = Get-Snapshot $job
        if ($after -and $after -eq $before) { $noChange = $true }
    }
    if ($rc -ne 0) { Write-Log "$name #$($job.number) is stuck: exited with $rc (see $log); continuing" }
    elseif ($noChange) { Write-Log "$name #$($job.number) no change: labels and comments are as before (see $log); counts as a failed attempt" }
    elseif ($waiting) { Write-Log "$name #$($job.number) waits (see $log); not a failed attempt" }
    else {
        if ($name -eq 'release-writer') {
            & $xt agents release --publish 2>&1 | ForEach-Object { "$_" } | Tee-Object -FilePath $log -Append | Out-Host
            if ($LASTEXITCODE -ne 0) { Write-Log "publishing the staging PR failed (see $log)"; $rc = 1 }
        }
        if ($rc -eq 0) { Write-Log "$name #$($job.number) done" }
    }
    Invoke-ReleaseClaim $job ($rc -ne 0 -or $noChange)
    if ($Once) { exit 0 }
}
Write-Log "stopping after $jobsRun jobs"
exit 0
