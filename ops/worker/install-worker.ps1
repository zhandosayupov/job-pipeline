# Registers the jobpipe laptop processes to start at logon and every 5 minutes (one instance each,
# hidden, low priority). Run in PowerShell from the repository folder on the laptop:
#   powershell -ExecutionPolicy Bypass -File ops\worker\install-worker.ps1 [-Tunnel jobpipe] [-Userbot] [-SecondWorker]
# Before: uv sync --group worker
#         create %USERPROFILE%\.jobpipe-worker\worker.env with JOBPIPE_CORE_URL, WORKER_TOKEN and
#         JOBPIPE_BROWSER_CHANNEL=msedge (the installed Edge; without it run
#         .venv\Scripts\python -m playwright install chromium)
#         (the same token as WORKER_TOKEN in /etc/jobpipe/secrets.env on the VM)
#         optional: JOBPIPE_SOLVER=none to never try the captcha solver (ADR 0031)
#         log in once per platform: .venv\Scripts\jobpipe worker --login hh --login-url https://hh.kz/account/login
#
# Processes, with names you can tell apart in Task Manager:
#   jobpipe-tunnel.exe   (-Tunnel <ssh host>) `jobpipe tunnel`: keeps a hidden ssh -L <port>:127.0.0.1:8080
#                        to the VM; worker.env then says JOBPIPE_CORE_URL=http://127.0.0.1:<port>.
#                        The host is an alias from ~/.ssh/config with a key that needs no prompt.
#   jobpipe-worker.exe   the browser worker
#   jobpipe-userbot.exe  (-Userbot) the Telegram userbot
# Each is a renamed copy of the venv's pythonw.exe: no console window, and a name you can recognise
# (the venv starts the real interpreter as a pythonw.exe child). Output goes to
# %USERPROFILE%\.jobpipe-worker\logs\<command>.log.
# Sleep, a closed lid, a dropped network or a reboot: the 5-minute trigger starts whatever is not
# running, and the worker itself waits and retries while the VM is unreachable. Interrupted work on
# the VM is never redone blindly (a submit cut off mid-way becomes "unknown" for the owner).
# Remove everything: Unregister-ScheduledTask jobpipe-tunnel,jobpipe-worker,jobpipe-userbot -Confirm:$false
param(
    [switch]$Userbot,
    [switch]$SecondWorker,
    [string]$Tunnel = "",
    [int]$TunnelPort = 18080
)
$ErrorActionPreference = "Stop"
$repo = (Resolve-Path "$PSScriptRoot\..\..").Path
$wdir = Join-Path $env:USERPROFILE ".jobpipe-worker"
New-Item -ItemType Directory -Force -Path $wdir | Out-Null
if (-not (Test-Path (Join-Path $wdir "worker.env"))) {
    Write-Error "Create $wdir\worker.env first (JOBPIPE_CORE_URL=..., WORKER_TOKEN=...)"
}
# The token file is readable by the current user only.
icacls (Join-Path $wdir "worker.env") /inheritance:r /grant:r "$($env:USERNAME):(R,W)" | Out-Null

$launcher = Join-Path $repo ".venv\Scripts\pythonw.exe"
if (-not (Test-Path $launcher)) { Write-Error "No ${launcher}: run uv sync --group worker in $repo first" }

function Register-Jobpipe($name, $exe, $arguments, $description) {
    $atLogon = New-ScheduledTaskTrigger -AtLogOn -User $env:USERNAME
    $every5 = New-ScheduledTaskTrigger -Once -At (Get-Date).AddMinutes(1) `
        -RepetitionInterval (New-TimeSpan -Minutes 5)
    $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries `
        -StartWhenAvailable -MultipleInstances IgnoreNew -ExecutionTimeLimit (New-TimeSpan -Days 0) `
        -RestartCount 3 -RestartInterval (New-TimeSpan -Minutes 1) -Priority 7 -Hidden
    $action = New-ScheduledTaskAction -Execute $exe -Argument $arguments -WorkingDirectory $repo
    Register-ScheduledTask -TaskName $name -Action $action -Trigger @($atLogon, $every5) -Settings $settings `
        -Description $description -Force | Out-Null
    Start-ScheduledTask -TaskName $name
    Write-Host "$name registered and started ($exe). Stop: Stop-ScheduledTask $name"
}

if ($Tunnel) {
    if ($Tunnel -notmatch '^[A-Za-z0-9._-]+$') { Write-Error "-Tunnel must be an ssh host alias like jobpipe" }
    Get-Command ssh -ErrorAction Stop | Out-Null          # Windows OpenSSH client
    $tunnelExe = Join-Path $repo ".venv\Scripts\jobpipe-tunnel.exe"
    Copy-Item $launcher $tunnelExe -Force
    Register-Jobpipe "jobpipe-tunnel" $tunnelExe "-m jobpipe.cli tunnel --host $Tunnel --port $TunnelPort" `
        "jobpipe: SSH tunnel to the VM's worker API (127.0.0.1:$TunnelPort)"
}

$workerExe = Join-Path $repo ".venv\Scripts\jobpipe-worker.exe"
Copy-Item $launcher $workerExe -Force
Register-Jobpipe "jobpipe-worker" $workerExe "-m jobpipe.cli worker" "jobpipe browser worker (headless, one task at a time)"

if ($SecondWorker) {
    # A second browser for the ATS forms only (no sign-in needed there), with its own profiles (@2): two
    # browsers cannot open one profile. hh, scans, resume raises and chats stay with the first worker.
    $worker2Exe = Join-Path $repo ".venv\Scripts\jobpipe-worker2.exe"
    Copy-Item $launcher $worker2Exe -Force
    Register-Jobpipe "jobpipe-worker-2" $worker2Exe `
        "-m jobpipe.cli worker --id laptop-2 --platforms greenhouse,lever,ashby,generic --profile-suffix @2" `
        "jobpipe second browser worker (ATS forms only)"
}

if ($Userbot) {
    if (-not (Test-Path (Join-Path $wdir "userbot.session"))) {
        Write-Error "Log in first: .venv\Scripts\jobpipe userbot --login"
    }
    icacls (Join-Path $wdir "userbot.session") /inheritance:r /grant:r "$($env:USERNAME):(R,W)" | Out-Null
    $userbotExe = Join-Path $repo ".venv\Scripts\jobpipe-userbot.exe"
    Copy-Item $launcher $userbotExe -Force
    Register-Jobpipe "jobpipe-userbot" $userbotExe "-m jobpipe.cli userbot" "jobpipe Telegram userbot (reads recruiter chats, saves drafts, never sends)"
}
