<#
.SYNOPSIS
  Per-user install of the benchit-telemetry logger on Windows. No administrator rights.

.DESCRIPTION
  Copies benchit-telemetry.exe to %LOCALAPPDATA%\benchit-telemetry\bin (the previous one is kept
  as *.prev), registers a scheduled task "benchit-telemetry" that starts the logger at logon
  without a console window, and starts it. Safe to re-run. History, the panel feeds and the
  database live in %LOCALAPPDATA%\benchit-telemetry unless -DataDir says otherwise.

.EXAMPLE
  .\contrib\install.ps1 -Binary .\target\release\benchit-telemetry.exe

.EXAMPLE
  .\contrib\install.ps1 -Uninstall      # stops and removes the task and the binary, keeps the data
#>
param(
  [string]$Binary,
  [string]$DataDir,
  [switch]$NoStart,
  [switch]$Uninstall
)
$ErrorActionPreference = 'Stop'
$TaskName = 'benchit-telemetry'
$Root = Join-Path $env:LOCALAPPDATA 'benchit-telemetry'
$BinDir = Join-Path $Root 'bin'
$Exe = Join-Path $BinDir 'benchit-telemetry.exe'

function Say($m) { Write-Host "install: $m" }

function Stop-Logger {
  Stop-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
  # a running exe cannot be replaced, and the task only stops its own launcher
  Get-Process -Name 'benchit-telemetry' -ErrorAction SilentlyContinue |
    Where-Object { $_.Path -eq $Exe } | Stop-Process -Force
  Start-Sleep -Milliseconds 500
}

if ($Uninstall) {
  Stop-Logger
  Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false -ErrorAction SilentlyContinue
  Remove-Item -Force -ErrorAction SilentlyContinue $Exe, "$Exe.prev"
  Say "removed the task and $Exe (data in $Root is kept)"
  exit 0
}

if (-not $Binary) {
  $Binary = Join-Path (Split-Path -Parent $PSScriptRoot) 'target\release\benchit-telemetry.exe'
}
if (-not (Test-Path -LiteralPath $Binary)) {
  throw "$Binary not found (build first: cargo build --release -p benchit-telemetry, or pass -Binary)"
}

New-Item -ItemType Directory -Force $BinDir | Out-Null
Stop-Logger
if ((Test-Path $Exe) -and ((Get-FileHash $Exe).Hash -ne (Get-FileHash $Binary).Hash)) {
  Copy-Item -Force $Exe "$Exe.prev"
}
Copy-Item -Force $Binary $Exe
Say "installed $Exe"

# conhost --headless runs the console program without a window
$argLine = 'daemon --tick 2 --interval 10 --retain-days 30 --listen 127.0.0.1:9184'
if ($DataDir) { $argLine = "--dir `"$DataDir`" $argLine" }
$conhost = Join-Path $env:SystemRoot 'System32\conhost.exe'
if (Test-Path $conhost) {
  $action = New-ScheduledTaskAction -Execute $conhost -Argument "--headless `"$Exe`" $argLine"
} else {
  $action = New-ScheduledTaskAction -Execute $Exe -Argument $argLine
}
$me = $env:USERNAME
$trigger = New-ScheduledTaskTrigger -AtLogOn -User $me
$settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries `
  -StartWhenAvailable -MultipleInstances IgnoreNew -ExecutionTimeLimit ([TimeSpan]::Zero) `
  -RestartCount 3 -RestartInterval (New-TimeSpan -Minutes 1)
Register-ScheduledTask -TaskName $TaskName -Action $action -Trigger $trigger -User $me `
  -Settings $settings -Force | Out-Null
Say "registered the scheduled task '$TaskName' (runs at logon as $me)"

if (-not $NoStart) {
  Start-ScheduledTask -TaskName $TaskName
  Start-Sleep -Seconds 4
  if ($DataDir) { $env:BENCHIT_TELEMETRY_DIR = $DataDir }
  & $Exe status
}
