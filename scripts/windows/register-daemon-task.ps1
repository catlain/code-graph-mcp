# Register (or unregister) the code-graph daemon as a Windows Scheduled Task
# for the current user: starts at logon, then re-runs every -RepeatMinutes.
# Combined with MultipleInstances=IgnoreNew this is the crash watchdog:
# if the daemon process dies, the next repetition relaunches it.
#
# The default -ExePath is the fork deployment name
# (~/.cache/code-graph/bin/code-graph-mcp-fork.exe; see README "HTTP daemon
# deployment"). Do NOT point the task at the upstream fixed-name binary in
# the same directory: the npm wrapper's auto-update manages that file and the
# upstream build does not understand the `daemon` subcommand, so the task
# would relaunch a process that errors out immediately every repeat tick.
#
# Hidden-window strategy (verified on this machine, 2026, Windows 11 build 26100):
#   `conhost.exe --headless cmd /c "echo > marker"` produced the marker file
#   with no console host attached to the caller (probe script + marker check).
#   Task Scheduler runs `conhost.exe --headless "<exe>" daemon --port N` so the
#   daemon has no visible window. If a target machine's conhost lacks
#   --headless (Windows 10 pre-1809), replace the -Execute/-Argument lines below
#   with a forwarding wrapper:
#     Execute: powershell.exe
#     Argument: -NoProfile -WindowStyle Hidden -Command "& '<exe>' daemon --port N"
#   NOTE: "no visible window at all" was verified only indirectly (process runs,
#   marker written); a human should confirm on the real desktop during cutover.
#
# ExecutionTimeLimit is set to zero (= unlimited): the Task Scheduler default
# of 72 hours would kill the long-running daemon mid-flight.
param(
    [switch]$Unregister,
    [string]$TaskName = "code-graph-daemon",
    [string]$ExePath = "$env:USERPROFILE\.cache\code-graph\bin\code-graph-mcp-fork.exe",
    [int]$Port = 7717,
    [int]$RepeatMinutes = 5,
    [switch]$StartNow
)

$ErrorActionPreference = "Stop"

if ($Unregister) {
    if (Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue) {
        Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false
        Write-Output "Unregistered task '$TaskName'."
    } else {
        Write-Output "Task '$TaskName' does not exist; nothing to unregister."
    }
    exit 0
}

$ExePath = (Resolve-Path -Path $ExePath).Path  # normalize / to \, fail if missing

# Trigger 1: plain logon trigger for the current user (one run per sign-in).
$logonTrigger = New-ScheduledTaskTrigger -AtLogOn -User "$env:USERDOMAIN\$env:USERNAME"
# Trigger 2: the repeat clock, as a Once trigger anchored at registration time.
# Grafting a Repetition onto the LogonTrigger itself does NOT work: the
# repetition clock only starts after a logon event fires, and the logon that
# happened before registration is never re-delivered -- NextRunTime stays
# empty forever and the crash watchdog never ticks (verified live on Win11
# 26100: manual start runs once, then NumberOfMissedRuns=0 forever).
# Repetition.Duration is pinned to P3650D (~10 years) because PS 5.1 cannot
# serialize [TimeSpan]::MaxValue into the task XML, and an empty Duration is
# unreliable across Windows builds.
$repeatTrigger = New-ScheduledTaskTrigger -Once -At (Get-Date) `
    -RepetitionInterval (New-TimeSpan -Minutes $RepeatMinutes)
$repeatTrigger.Repetition.Duration = "P3650D"
$triggers = @($logonTrigger, $repeatTrigger)

$settings = New-ScheduledTaskSettingsSet `
    -MultipleInstances IgnoreNew `
    -ExecutionTimeLimit ([TimeSpan]::Zero) `
    -StartWhenAvailable `
    -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries

$principal = New-ScheduledTaskPrincipal `
    -UserId "$env:USERDOMAIN\$env:USERNAME" `
    -LogonType Interactive -RunLevel Limited

# conhost.exe --headless: see the header comment for the verified choice.
$action = New-ScheduledTaskAction `
    -Execute "$env:SystemRoot\System32\conhost.exe" `
    -Argument "--headless `"$ExePath`" daemon --port $Port"

# -Force overwrites an existing task with the same name -> idempotent re-run.
# IgnoreNew keeps the two triggers from racing into concurrent instances.
Register-ScheduledTask -TaskName $TaskName -Action $action `
    -Trigger $triggers -Settings $settings -Principal $principal `
    -Force | Out-Null

# Read back and self-verify what actually landed in Task Scheduler.
$task = Get-ScheduledTask -TaskName $TaskName
$rep = $task.Triggers[1].Repetition
Write-Output ("Registered task '$TaskName'.")
Write-Output ("  state:              {0}" -f $task.State)
Write-Output ("  action:             {0} {1}" -f $task.Actions[0].Execute, $task.Actions[0].Arguments)
foreach ($t in $task.Triggers) {
    Write-Output ("  trigger:            {0} (user {1})" -f $t.CimClass.CimClassName, $t.UserId)
}
Write-Output ("  repetition interval:{0}  duration: {1}" -f $rep.Interval, $rep.Duration)
Write-Output ("  instances:          {0}" -f $task.Settings.MultipleInstances)
Write-Output ("  execution time limit:{0}" -f $(if ($task.Settings.ExecutionTimeLimit -eq "PT0S") { "<unlimited>" } else { $task.Settings.ExecutionTimeLimit }))

if ($rep.Interval -ne "PT$($RepeatMinutes)M") {
    throw "Repetition interval did not land as PT$($RepeatMinutes)M (got '$($rep.Interval)')."
}
if ($rep.Duration -ne "P3650D") {
    throw "Repetition duration is '$($rep.Duration)', expected 'P3650D'."
}
# The repeat trigger must be scheduled: an empty NextRunTime means the
# repetition clock is dead and crash-restart will never happen.
$info = $task | Get-ScheduledTaskInfo
if (-not $info.NextRunTime) {
    throw "NextRunTime is empty after registration: the repetition trigger was not scheduled."
}
Write-Output ("  next run:           {0}" -f $info.NextRunTime)

if ($StartNow) {
    Start-ScheduledTask -TaskName $TaskName
    Write-Output "Started task '$TaskName'."
}
