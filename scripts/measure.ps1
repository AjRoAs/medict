<#
.SYNOPSIS
  Measures startup time and idle memory of a desktop app (whole process tree).

.DESCRIPTION
  Method (identical for every app, so results are comparable):
    1. Start the exe (optionally with -AppArgs) and start a stopwatch.
    2. "Ready" = the first of:
         - the -ReadyPattern regex appears in the (new part of the) -ReadyLog file, or
         - without -ReadyLog: a tray icon is not detectable portably, so use the
           first moment any process of the tree owns a visible top-level window
           (MainWindowHandle != 0).
       Note: "ready" is app-defined, so compare like with like (e.g. medict's
       "Tray created" log line vs Handy's first window).
       Max wait 30 s (startup_ms = -1 on timeout).
    3. Wait -IdleSeconds (default 10) with the app untouched.
    4. Sum WorkingSet64 and PrivateMemorySize64 over the whole tree
       (the exe + all descendants, e.g. msedgewebview2 for Tauri apps and the
       transcribe worker for medict).
    (-Warmup: commands run after ready and before the idle wait.)
    5. Kill the whole tree. Repeat -Runs times (default 3); report the median.

  Output: one line per run and a summary with median startup_ms, idle_mb
  (working set) and idle_private_mb.

.EXAMPLE
  .\measure.ps1 -Exe ..\target\release\medict.exe -ReadyLog $env:APPDATA\ajroas\medict\data\logs\medict_rCURRENT.log -ReadyPattern 'Tray created'
.EXAMPLE
  .\measure.ps1 -Exe $env:LOCALAPPDATA\Handy\handy.exe
#>
param(
  [Parameter(Mandatory)][string]$Exe,
  [string[]]$AppArgs = @(),
  [string]$ReadyLog,
  [string]$ReadyPattern,
  [int]$Runs = 3,
  [int]$IdleSeconds = 10,
  [int]$TimeoutSeconds = 30,
  # Optional second-instance commands run after "ready" (4 s apart), e.g.
  # -Warmup '--toggle-transcription','--toggle-transcription' to make an app that
  # loads its model lazily (Handy) load it before the idle window starts.
  [string[]]$Warmup = @()
)

$ErrorActionPreference = 'Stop'

function Get-Tree([int]$RootPid) {
  $all = Get-CimInstance Win32_Process -Property ProcessId, ParentProcessId
  $ids = [System.Collections.Generic.HashSet[int]]::new()
  [void]$ids.Add($RootPid)
  $changed = $true
  while ($changed) {
    $changed = $false
    foreach ($p in $all) {
      if ($ids.Contains([int]$p.ParentProcessId) -and $ids.Add([int]$p.ProcessId)) { $changed = $true }
    }
  }
  $ids
}

function Stop-Tree([int]$RootPid) {
  & taskkill.exe /F /T /PID $RootPid *> $null
}

function Median($v) {
  $s = @($v | Sort-Object)
  if ($s.Count -eq 0) { return $null }
  $m = [int][math]::Floor($s.Count / 2)
  if ($s.Count % 2) { $s[$m] } else { ($s[$m - 1] + $s[$m]) / 2 }
}

$name = [IO.Path]::GetFileNameWithoutExtension($Exe)
$results = @()

for ($i = 1; $i -le $Runs; $i++) {
  if (Get-Process -Name $name -ErrorAction SilentlyContinue) { throw "$name is already running" }
  $offset = 0
  if ($ReadyLog -and (Test-Path $ReadyLog)) { $offset = (Get-Item $ReadyLog).Length }

  $sw = [Diagnostics.Stopwatch]::StartNew()
  $proc = Start-Process -FilePath $Exe -ArgumentList $AppArgs -PassThru
  $startup = -1
  while ($sw.Elapsed.TotalSeconds -lt $TimeoutSeconds) {
    if ($ReadyLog) {
      if (Test-Path $ReadyLog) {
        $fs = [IO.File]::Open($ReadyLog, 'Open', 'Read', 'ReadWrite')
        try {
          if ($fs.Length -lt $offset) { $offset = 0 }  # rotated
          [void]$fs.Seek($offset, 'Begin')
          $text = (New-Object IO.StreamReader($fs)).ReadToEnd()
        } finally { $fs.Dispose() }
        if ($text -match $ReadyPattern) { $startup = [int]$sw.ElapsedMilliseconds; break }
      }
    } else {
      $ids = Get-Tree $proc.Id
      $win = Get-Process -Id @($ids) -ErrorAction SilentlyContinue | Where-Object { $_.MainWindowHandle -ne 0 }
      if ($win) { $startup = [int]$sw.ElapsedMilliseconds; break }
    }
    Start-Sleep -Milliseconds 20
  }

  foreach ($w in $Warmup) { & $Exe $w; Start-Sleep -Seconds 4 }
  Start-Sleep -Seconds $IdleSeconds
  $ids = Get-Tree $proc.Id
  $procs = @(Get-Process -Id @($ids) -ErrorAction SilentlyContinue)
  $ws = ($procs | Measure-Object WorkingSet64 -Sum).Sum
  $priv = ($procs | Measure-Object PrivateMemorySize64 -Sum).Sum
  $row = [pscustomobject]@{
    run = $i; startup_ms = $startup; procs = $procs.Count
    idle_mb = [math]::Round($ws / 1MB, 1); idle_private_mb = [math]::Round($priv / 1MB, 1)
    tree = ($procs | ForEach-Object { $_.ProcessName } | Group-Object | ForEach-Object { "$($_.Name)x$($_.Count)" }) -join ','
  }
  $results += $row
  Write-Host ("run {0}: startup_ms={1} idle_mb={2} idle_private_mb={3} procs={4} [{5}]" -f $i, $row.startup_ms, $row.idle_mb, $row.idle_private_mb, $row.procs, $row.tree)

  Stop-Tree $proc.Id
  Get-Process -Name $name -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
  Start-Sleep -Seconds 3
}

Write-Host ""
Write-Host ("median startup_ms={0} idle_mb={1} idle_private_mb={2}" -f `
  (Median ($results | % startup_ms)), (Median ($results | % idle_mb)), (Median ($results | % idle_private_mb)))
