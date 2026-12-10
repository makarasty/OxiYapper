<#
.SYNOPSIS
  Footprint harness (ROADMAP R7.0): idle cost, model load, transcription delay and the
  after-unload state of one OxiYapper.exe, in a portable copy, three runs, median and spread.

.DESCRIPTION
  Windows PowerShell 5.1, 64-bit. Sends no keys and touches no clipboard.

  Each run starts the daemon twice, in a copy of the exe under <OutDir>\<Label>\ (a `portable`
  marker, so config and data stay beside it):

    A  preload_at_start off. Idle after settling (memory, threads, modules, processor time over a
       window), then the first dictation-sized job through the pipe (load + decode + transcribe),
       which is what the first hotkey press after an idle unload pays.
    B  preload_at_start on, idle_unload_minutes 1. Time from process start to "loaded", the daemon
       and worker memory and graphics memory, N warm jobs, then the wait for the worker to exit
       and the daemon's state after the unload.

  The key-up path is stood in for by the settings pipe request TranscribeFile: the daemon decodes
  the wav in a child, cuts it at pauses and runs the pieces through the same whisper worker and
  the same coordinator slot as a dictation. It does not include the recording, the audio
  processing, the paste or the sounds. `total_ms` is request to FileResult (adds the decode child
  and the history save); `engine_ms` is first progress push to FileResult.

  OXI_PIPE_SUFFIX gives the copy its own pipe name; the daemon then skips autostart and the
  update check (src/daemon/run.rs sync_autostart, src/daemon/update.rs), so the owner's installed
  copy and its Run entry are never involved. The script still compares the Run entry before and
  after and restores it if it changed.

  Only the processes this script started are stopped, by PID, plus workers whose exe path is the
  copy's own.

.EXAMPLE
  powershell -NoProfile -ExecutionPolicy Bypass -File scripts\bench-footprint.ps1 `
    -Exe C:\t\oxi\release\OxiYapper.exe -Label baseline `
    -Model C:\path\ggml-large-v3-turbo.bin -Wav C:\path\jfk.wav -Runs 3
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$Exe,
    [Parameter(Mandatory = $true)][string]$Label,
    [Parameter(Mandatory = $true)][string]$Model,
    [Parameter(Mandatory = $true)][string]$Wav,
    [int]$Runs = 3,
    [string]$OutDir = '',
    [int]$SettleSec = 20,
    [int]$IdleWindowSec = 60,
    [int]$Jobs = 3,
    [int]$UnloadWaitSec = 180,
    [switch]$SoundsOff,
    [switch]$Keep
)

$ErrorActionPreference = 'Stop'
$Repo = Split-Path -Parent $PSScriptRoot
if ($OutDir -eq '') { $OutDir = Join-Path $Repo 'tmp\footprint' }
if ($Label -notmatch '^[A-Za-z0-9._-]+$') { throw "Label may hold only A-Z a-z 0-9 . _ -" }
if (-not [Environment]::Is64BitProcess) { throw 'Run the 64-bit powershell.exe: the module list of a 64-bit daemon is unreadable from a 32-bit host.' }
foreach ($f in @($Exe, $Model, $Wav)) { if (-not (Test-Path -LiteralPath $f -PathType Leaf)) { throw "Not a file: $f" } }
$Exe = (Resolve-Path -LiteralPath $Exe).Path
$Model = (Resolve-Path -LiteralPath $Model).Path
$Wav = (Resolve-Path -LiteralPath $Wav).Path
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$OutDir = (Resolve-Path -LiteralPath $OutDir).Path
$Work = Join-Path $OutDir $Label
$Results = Join-Path $OutDir 'results'
New-Item -ItemType Directory -Force -Path $Results | Out-Null
$Copy = Join-Path $Work 'OxiYapper.exe'
$RunKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$Sid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value

function Say([string]$m) { Write-Host ("[{0}] {1}" -f (Get-Date).ToString('HH:mm:ss'), $m) }
function ToMB($bytes) { if ($null -eq $bytes) { return $null }; [math]::Round([double]$bytes / 1MB, 1) }

function Get-RunEntry {
    try { (Get-ItemProperty -Path $RunKey -Name 'OxiYapper' -ErrorAction Stop).OxiYapper } catch { $null }
}

function Get-GpuUsedMiB {
    if (-not (Get-Command nvidia-smi -ErrorAction SilentlyContinue)) { return $null }
    try {
        $o = & nvidia-smi --query-gpu=memory.used --format=csv,noheader,nounits 2>$null
        [int](@($o)[0].ToString().Trim())
    } catch { $null }
}

# Windows reports no per-process figure through nvidia-smi under WDDM ([N/A]), so the per-process
# graphics memory comes from the OS counter the Task Manager GPU columns read.
function Get-GpuDedicatedMB([int]$ProcId) {
    # Get-Counter failed on the first call of a busy machine in the baseline runs, hence the retries.
    for ($try = 1; $try -le 4; $try++) {
        try {
            $s = (Get-Counter -Counter '\GPU Process Memory(*)\Dedicated Usage' -ErrorAction Stop).CounterSamples
            $sum = ($s | Where-Object { $_.InstanceName -like "pid_${ProcId}_*" } | Measure-Object -Property CookedValue -Sum).Sum
            if ($null -eq $sum) { return 0 }
            return (ToMB $sum)
        } catch { Start-Sleep -Milliseconds 500 }
    }
    $null
}

function Get-MachineLoad {
    $os = Get-CimInstance -ClassName Win32_OperatingSystem
    $cpu = (Get-CimInstance -ClassName Win32_Processor | Measure-Object -Property LoadPercentage -Average).Average
    $names = @(Get-Process | Group-Object ProcessName | Sort-Object Count -Descending | Select-Object -First 5 |
        ForEach-Object { '{0}x{1}' -f $_.Name, $_.Count })
    [ordered]@{
        time = (Get-Date).ToString('s')
        free_ram_mb = [math]::Round($os.FreePhysicalMemory / 1024)
        total_ram_mb = [math]::Round($os.TotalVisibleMemorySize / 1024)
        cpu_load_pct = $cpu
        processes = @(Get-Process).Count
        top_process_names = $names
        gpu_used_mib = Get-GpuUsedMiB
        other_oxiyapper_pids = @(Get-Process -Name OxiYapper -ErrorAction SilentlyContinue | ForEach-Object { $_.Id })
    }
}

function Get-Snap([int]$ProcId) {
    $p = Get-Process -Id $ProcId -ErrorAction Stop
    $perf = Get-CimInstance -ClassName Win32_PerfFormattedData_PerfProc_Process -Filter "IDProcess=$ProcId"
    $mods = @()
    try { $mods = @($p.Modules) } catch { $mods = @() }
    [ordered]@{
        private_ws_mb = ToMB $perf.WorkingSetPrivate
        commit_mb = ToMB $p.PrivateMemorySize64
        ws_mb = ToMB $p.WorkingSet64
        threads = $p.Threads.Count
        modules = $mods.Count
        vulkan_loaded = (@($mods | Where-Object { $_.ModuleName -ieq 'vulkan-1.dll' }).Count -gt 0)
        cpu_ms = [math]::Round($p.TotalProcessorTime.TotalMilliseconds)
    }
}

function Get-WorkerProc {
    Get-CimInstance -ClassName Win32_Process | Where-Object {
        $_.ExecutablePath -ieq $Copy -and $_.CommandLine -like '*--whisper-child*' -and $_.CommandLine -notlike '*--list-devices*'
    } | Select-Object -First 1
}

function Stop-Ours([System.Diagnostics.Process]$P) {
    if ($null -ne $P -and -not $P.HasExited) {
        Stop-Process -Id $P.Id -Force -ErrorAction SilentlyContinue
        [void]$P.WaitForExit(10000)
    }
    Get-CimInstance -ClassName Win32_Process | Where-Object { $_.ExecutablePath -ieq $Copy } |
        ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
}

function Start-Daemon([string]$Suffix) {
    $env:OXI_PIPE_SUFFIX = $Suffix
    try { $p = Start-Process -FilePath $Copy -WorkingDirectory $Work -PassThru } finally { Remove-Item Env:\OXI_PIPE_SUFFIX -ErrorAction SilentlyContinue }
    [void]$p.Handle   # keeps the handle so the times stay readable after an exit
    $p
}

function New-DataDir([bool]$Preload) {
    $data = Join-Path $Work 'data'
    if (Test-Path -LiteralPath $data) {
        if (-not $data.StartsWith($OutDir, [StringComparison]::OrdinalIgnoreCase)) { throw "Refusing to clear $data" }
        Remove-Item -LiteralPath $data -Recurse -Force
    }
    New-Item -ItemType Directory -Force -Path $data | Out-Null
    $pre = if ($Preload) { 'true' } else { 'false' }
    # Chord F24: nothing types it, so a stray key of the owner's never starts a dictation that
    # would paste into a real window. History stays on because TranscribeFile refuses without it
    # (file_run in src/daemon/ipc.rs).
    # The owner's sounds are on; off only to see what they cost.
    $sounds = if ($SoundsOff) { "[sounds]`nstart = ""off""`nstop = ""off""`ndone_enabled = false`ncancel = ""off""`nerror = ""off""" } else { '' }
    $toml = @"
[hotkey]
chord = ["F24"]

[model]
id = "custom"
custom_path = '$Model'
idle_unload_minutes = 1
preload_at_start = $pre

$sounds

[history]
enabled = true

[system]
autostart = false
update_check = false
auto_update = false

[ui]
first_run_done = true
"@
    Set-Content -LiteralPath (Join-Path $data 'config.toml') -Value $toml -Encoding Ascii
}

function Open-Pipe([string]$Name, [int]$TimeoutMs) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($TimeoutMs)
    while ($true) {
        $s = New-Object System.IO.Pipes.NamedPipeClientStream('.', $Name, [System.IO.Pipes.PipeDirection]::InOut)
        $ok = $false
        try { $s.Connect(100); $ok = $true } catch { $s.Dispose() }
        if ($ok) { break }
        if ([DateTime]::UtcNow -gt $deadline) { throw "Pipe $Name not up after $TimeoutMs ms" }
        Start-Sleep -Milliseconds 20
    }
    $utf8 = New-Object System.Text.UTF8Encoding($false)
    $w = New-Object System.IO.StreamWriter($s, $utf8)
    $w.NewLine = "`n"
    $w.AutoFlush = $true
    [pscustomobject]@{ Stream = $s; Reader = (New-Object System.IO.StreamReader($s, $utf8)); Writer = $w; Pending = $null; Eof = $false }
}

function Close-Pipe($c) { if ($null -ne $c) { try { $c.Stream.Dispose() } catch { } } }

function Send-Json($c, $obj) { $c.Writer.WriteLine(($obj | ConvertTo-Json -Compress)) }

# $null is a timeout, or the end of the stream when $c.Eof is set.
function Read-Line($c, [int]$Ms) {
    if ($null -eq $c.Pending) { $c.Pending = $c.Reader.ReadLineAsync() }
    if ($c.Pending.Wait($Ms)) {
        $line = $c.Pending.Result
        $c.Pending = $null
        if ($null -eq $line) { $c.Eof = $true }
        return $line
    }
    return $null
}

function Wait-Push($c, [string]$Pattern, [int]$TimeoutMs, [scriptblock]$OnIdle = $null) {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    while ($sw.ElapsedMilliseconds -lt $TimeoutMs) {
        $line = Read-Line $c 100
        if ($null -ne $line) { if ($line -match $Pattern) { return $line }; continue }
        if ($c.Eof) { throw 'Pipe closed by the daemon' }
        if ($null -ne $OnIdle) { & $OnIdle }
    }
    return $null
}

function Connect-Daemon([string]$Name, [int]$TimeoutMs) {
    $c = Open-Pipe $Name $TimeoutMs
    Send-Json $c ([ordered]@{ t = 'Hello'; proto = 7; version = 'bench-footprint' })
    if ($null -eq (Wait-Push $c '"t":"HelloAck"' 10000)) { throw 'No HelloAck' }
    $c
}

function Invoke-FileRun($c, [int]$Run, [int]$TimeoutMs) {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    Send-Json $c ([ordered]@{ t = 'TranscribeFile'; run = $Run; path = $Wav; language = 'auto' })
    $firstMs = $null
    $result = 'timeout'
    $endMs = $null
    while ($sw.ElapsedMilliseconds -lt $TimeoutMs) {
        $line = Read-Line $c 200
        if ($null -eq $line) { if ($c.Eof) { $result = 'eof'; break }; continue }
        if ($null -eq $firstMs -and $line -match '"t":"TestProgress"') { $firstMs = $sw.ElapsedMilliseconds }
        if ($line -match '"t":"FileResult"') {
            $endMs = $sw.ElapsedMilliseconds
            $result = if ($line -match '"r":"(\w+)"') { $Matches[1] } else { 'unknown' }
            break
        }
    }
    [ordered]@{
        result = $result
        total_ms = $endMs
        engine_ms = if ($null -ne $firstMs -and $null -ne $endMs) { $endMs - $firstMs } else { $null }
    }
}

function Get-Stat($values) {
    $v = @($values | Where-Object { $null -ne $_ } | ForEach-Object { [double]$_ } | Sort-Object)
    $n = $v.Count
    if ($n -eq 0) { return $null }
    $med = if ($n % 2 -eq 1) { $v[[int](($n - 1) / 2)] } else { ($v[$n / 2 - 1] + $v[$n / 2]) / 2 }
    [ordered]@{ n = $n; median = [math]::Round($med, 1); min = $v[0]; max = $v[$n - 1]; values = $v }
}

function Median($values) { $s = Get-Stat $values; if ($null -eq $s) { $null } else { $s.median } }
function B2N($b) { if ($b) { 1 } else { 0 } }

function Invoke-Run([int]$N) {
    $m = [ordered]@{}
    $raw = [ordered]@{ run = $N }
    $raw.machine_at_start = Get-MachineLoad
    $gpuBase = $raw.machine_at_start.gpu_used_mib
    $p = $null
    $c = $null
    try {
        # A: no preload
        Say "run ${N}: A idle"
        New-DataDir $false
        $name = "OxiYapper-$Sid-fp$PID-$N-a"
        $p = Start-Daemon "fp$PID-$N-a"
        $probe = Open-Pipe $name 30000
        Close-Pipe $probe
        $m.pipe_ready_ms = [math]::Round(((Get-Date) - $p.StartTime).TotalMilliseconds)
        $left = $SettleSec - ((Get-Date) - $p.StartTime).TotalSeconds
        if ($left -gt 0) { Start-Sleep -Milliseconds ([int]($left * 1000)) }
        $s1 = Get-Snap $p.Id
        $t1 = Get-Date
        Start-Sleep -Seconds $IdleWindowSec
        $s2 = Get-Snap $p.Id
        $win = ((Get-Date) - $t1).TotalSeconds
        $raw.idle = [ordered]@{ at_settle = $s1; after_window = $s2; window_s = [math]::Round($win, 1) }
        $m.idle_private_ws_mb = $s1.private_ws_mb
        $m.idle_commit_mb = $s1.commit_mb
        $m.idle_ws_mb = $s1.ws_mb
        $m.idle_threads = $s1.threads
        $m.idle_modules = $s1.modules
        $m.idle_vulkan_in_daemon = B2N $s1.vulkan_loaded
        $m.idle_cpu_ms_per_window = $s2.cpu_ms - $s1.cpu_ms
        $m.idle_window_s = [math]::Round($win, 1)

        Say "run ${N}: A first job (load on demand)"
        $c = Connect-Daemon $name 10000
        Send-Json $c ([ordered]@{ t = 'ListDevices' })
        # The settings connection starts a GPU scan child; the job waits for it so the two do not overlap.
        if ($null -eq (Wait-Push $c '"t":"Devices"' 60000)) { throw 'No device list' }
        $cold = Invoke-FileRun $c 1 120000
        $raw.cold_first_job = $cold
        $m.cold_job_total_ms = $cold.total_ms
        $m.cold_job_ok = B2N ($cold.result -eq 'Done')
        $w = Get-WorkerProc
        if ($null -ne $w) {
            $ws = Get-Snap ([int]$w.ProcessId)
            $raw.cold_worker = $ws
            $m.cold_worker_private_ws_mb = $ws.private_ws_mb
            $m.cold_worker_commit_mb = $ws.commit_mb
        }
        $m.cold_daemon_private_ws_mb = (Get-Snap $p.Id).private_ws_mb
        Close-Pipe $c; $c = $null
        Stop-Ours $p; $p = $null

        # B: preload
        Say "run ${N}: B preload"
        New-DataDir $true
        $name = "OxiYapper-$Sid-fp$PID-$N-b"
        $p = Start-Daemon "fp$PID-$N-b"
        $c = Connect-Daemon $name 30000
        $poll = { Send-Json $c ([ordered]@{ t = 'Status' }) }
        $st = Wait-Push $c '"t":"Status".*"loaded":true' 120000 $poll
        if ($null -eq $st) { throw 'The model did not load within 120 s' }
        $m.load_ms_from_process_start = [math]::Round(((Get-Date) - $p.StartTime).TotalMilliseconds)
        Start-Sleep -Seconds 2
        Send-Json $c ([ordered]@{ t = 'ListDevices' })
        [void](Wait-Push $c '"t":"Devices"' 60000)
        $ds = Get-Snap $p.Id
        $w = Get-WorkerProc
        if ($null -eq $w) { throw 'No whisper worker process after the model loaded' }
        $wid = [int]$w.ProcessId
        $wsnap = Get-Snap $wid
        $wgpu = Get-GpuDedicatedMB $wid
        $gpuNow = Get-GpuUsedMiB
        $raw.loaded = [ordered]@{ daemon = $ds; worker = $wsnap; worker_gpu_dedicated_mb = $wgpu; gpu_used_mib = $gpuNow }
        $m.loaded_daemon_private_ws_mb = $ds.private_ws_mb
        $m.loaded_daemon_commit_mb = $ds.commit_mb
        $m.loaded_daemon_threads = $ds.threads
        $m.loaded_daemon_modules = $ds.modules
        $m.loaded_daemon_vulkan = B2N $ds.vulkan_loaded
        $m.worker_private_ws_mb = $wsnap.private_ws_mb
        $m.worker_commit_mb = $wsnap.commit_mb
        $m.worker_ws_mb = $wsnap.ws_mb
        $m.worker_threads = $wsnap.threads
        $m.worker_modules = $wsnap.modules
        $m.worker_gpu_dedicated_mb = $wgpu
        if ($null -ne $gpuNow -and $null -ne $gpuBase) { $m.gpu_used_delta_mib = $gpuNow - $gpuBase }

        Say "run ${N}: B jobs"
        $jobResults = @()
        for ($i = 1; $i -le $Jobs; $i++) { $jobResults += , (Invoke-FileRun $c (10 + $i) 60000) }
        $raw.jobs = $jobResults
        $ok = @($jobResults | Where-Object { $_.result -eq 'Done' })
        $m.jobs_ok = $ok.Count
        $m.warm_total_ms = Median ($ok | ForEach-Object { $_.total_ms })
        $m.warm_engine_ms = Median ($ok | ForEach-Object { $_.engine_ms })
        $m.warm_first_total_ms = if ($jobResults.Count -gt 0) { $jobResults[0].total_ms } else { $null }
        $after = Get-Snap $wid
        $raw.worker_after_jobs = $after
        $m.worker_private_ws_after_jobs_mb = $after.private_ws_mb
        $m.worker_commit_after_jobs_mb = $after.commit_mb

        Say "run ${N}: B wait for the unload"
        $idleFrom = Get-Date
        Close-Pipe $c; $c = $null
        $gone = $false
        while (((Get-Date) - $idleFrom).TotalSeconds -lt $UnloadWaitSec) {
            if ($null -eq (Get-Process -Id $wid -ErrorAction SilentlyContinue)) { $gone = $true; break }
            Start-Sleep -Milliseconds 500
        }
        $m.unloaded = B2N $gone
        if ($gone) { $m.unload_s_after_last_job = [math]::Round(((Get-Date) - $idleFrom).TotalSeconds, 1) }
        Start-Sleep -Seconds 5
        $us = Get-Snap $p.Id
        $raw.after_unload = $us
        $m.after_unload_private_ws_mb = $us.private_ws_mb
        $m.after_unload_commit_mb = $us.commit_mb
        $m.after_unload_threads = $us.threads
        $m.after_unload_modules = $us.modules
        $m.after_unload_vulkan_in_daemon = B2N $us.vulkan_loaded
    } catch {
        $raw.error = $_.Exception.Message
        Say "run ${N} FAILED: $($_.Exception.Message)"
    } finally {
        Close-Pipe $c
        Stop-Ours $p
    }
    $raw.metrics = $m
    $raw | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath (Join-Path $Results "$Label-run$N.json") -Encoding Ascii
    $raw
}

# Start
$runBefore = Get-RunEntry
$exeItem = Get-Item -LiteralPath $Exe
$startedAt = Get-Date
if (Test-Path -LiteralPath $Work) {
    if (-not $Work.StartsWith($OutDir, [StringComparison]::OrdinalIgnoreCase)) { throw "Refusing to clear $Work" }
    Remove-Item -LiteralPath $Work -Recurse -Force
}
New-Item -ItemType Directory -Force -Path $Work | Out-Null
Copy-Item -LiteralPath $Exe -Destination $Copy
foreach ($pat in @('vcruntime*.dll', 'msvcp*.dll')) {
    Get-ChildItem -LiteralPath (Split-Path -Parent $Exe) -Filter $pat -File -ErrorAction SilentlyContinue |
        ForEach-Object { Copy-Item -LiteralPath $_.FullName -Destination $Work }
}
New-Item -ItemType File -Path (Join-Path $Work 'portable') | Out-Null

$all = @()
try {
    for ($n = 1; $n -le $Runs; $n++) { $r = @(Invoke-Run $n); $all += , $r[-1] }
} finally {
    Stop-Ours $null
    if (-not $Keep -and (Test-Path -LiteralPath $Work)) {
        if ($Work.StartsWith($OutDir, [StringComparison]::OrdinalIgnoreCase)) { Remove-Item -LiteralPath $Work -Recurse -Force -ErrorAction SilentlyContinue }
    }
}

$runAfter = Get-RunEntry
$runNote = 'unchanged'
if ($runAfter -ne $runBefore) {
    $runNote = 'CHANGED by the run, restored'
    if ($null -eq $runBefore) { Remove-ItemProperty -Path $RunKey -Name 'OxiYapper' -ErrorAction SilentlyContinue }
    else { Set-ItemProperty -Path $RunKey -Name 'OxiYapper' -Value $runBefore }
    Write-Warning "HKCU Run\OxiYapper changed during the run; restored to $runBefore"
}

# Summary
$keys = [ordered]@{}
foreach ($r in $all) { foreach ($k in $r.metrics.Keys) { $keys[$k] = $true } }
$stats = [ordered]@{}
foreach ($k in $keys.Keys) {
    $s = Get-Stat ($all | ForEach-Object { $_.metrics[$k] })
    if ($null -ne $s) { $stats[$k] = $s }
}
$summary = [ordered]@{
    label = $Label
    exe = $Exe
    exe_bytes = $exeItem.Length
    exe_modified = $exeItem.LastWriteTime.ToString('s')
    exe_sha256 = (Get-FileHash -LiteralPath $Exe -Algorithm SHA256).Hash
    model = $Model
    wav = $Wav
    runs_requested = $Runs
    runs_with_error = @($all | Where-Object { $_.error }).Count
    settle_s = $SettleSec
    idle_window_s = $IdleWindowSec
    warm_jobs_per_run = $Jobs
    started = $startedAt.ToString('s')
    finished = (Get-Date).ToString('s')
    machine_at_start = @($all | ForEach-Object { $_.machine_at_start })
    run_key_oxiyapper = $runNote
    metrics = $stats
}
$summary | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath (Join-Path $Results "$Label-summary.json") -Encoding Ascii

function Cell([string]$k) {
    if (-not $stats.Contains($k)) { return 'n/a' }
    $s = $stats[$k]
    if ($s.min -eq $s.max) { return "$($s.median)" }
    "$($s.median) ($($s.min)-$($s.max))"
}
$cols = [ordered]@{
    'idle private WS MB' = 'idle_private_ws_mb'
    'idle commit MB' = 'idle_commit_mb'
    'idle threads' = 'idle_threads'
    'idle modules' = 'idle_modules'
    'idle CPU ms/window' = 'idle_cpu_ms_per_window'
    'load ms' = 'load_ms_from_process_start'
    'worker private WS MB' = 'worker_private_ws_mb'
    'worker commit MB' = 'worker_commit_mb'
    'worker GPU MB' = 'worker_gpu_dedicated_mb'
    'warm job ms' = 'warm_total_ms'
    'warm engine ms' = 'warm_engine_ms'
    'cold first job ms' = 'cold_job_total_ms'
    'unload s' = 'unload_s_after_last_job'
    'after-unload private WS MB' = 'after_unload_private_ws_mb'
    'after-unload commit MB' = 'after_unload_commit_mb'
    'after-unload threads' = 'after_unload_threads'
    'after-unload modules' = 'after_unload_modules'
    'vulkan after unload' = 'after_unload_vulkan_in_daemon'
}
$md = New-Object System.Collections.Generic.List[string]
$md.Add("### $Label")
$md.Add('')
$md.Add("exe ``$Exe`` ($($exeItem.Length) bytes, sha256 $($summary.exe_sha256.Substring(0, 12))), $($all.Count) runs, $($summary.runs_with_error) with an error. Median (min-max).")
$md.Add('')
$md.Add('| ' + (($cols.Keys) -join ' | ') + ' |')
$md.Add('|' + ((1..$cols.Count | ForEach-Object { '---' }) -join '|') + '|')
$md.Add('| ' + ((@($cols.Values) | ForEach-Object { Cell $_ }) -join ' | ') + ' |')
$md.Add('')
$md.Add('| metric | median | min | max | values |')
$md.Add('|---|---|---|---|---|')
foreach ($k in $stats.Keys) {
    $s = $stats[$k]
    $md.Add("| $k | $($s.median) | $($s.min) | $($s.max) | $($s.values -join ', ') |")
}
$md | Set-Content -LiteralPath (Join-Path $Results "$Label.md") -Encoding Ascii

Say "Done. Results: $Results ($Label-summary.json, $Label.md). Run entry: $runNote."
if ($summary.runs_with_error -gt 0) { exit 1 }
