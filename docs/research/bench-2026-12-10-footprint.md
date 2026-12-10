# Footprint baseline, 2026-12-10 (R7.0)

Numbers only. The harness is `scripts/bench-footprint.ps1`; every R7 piece reruns it on its own exe with the same arguments and adds a row here.

## Method

Command (from the repo root, Windows PowerShell 5.1, 64-bit):

```
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\bench-footprint.ps1 `
  -Exe tmp\footprint\baseline-exe\OxiYapper.exe -Label baseline -Runs 3 `
  -Model C:\Users\mky\Desktop\LiveProjects\OxiYapper\models\ggml-large-v3-turbo.bin `
  -Wav C:\Users\mky\Desktop\LiveProjects\OxiYapper\models\jfk.wav
```

The sounds-off row used the same command with `-Label baseline-sounds-off -Runs 1 -SoundsOff`.

Baseline exe: the release Vulkan build of 2026-11-30 22:00, 103 511 552 bytes, SHA-256 `E93365FEBD69...` (a byte copy of `C:\t\oxi\release\OxiYapper.exe`; the same hash as the owner's installed copy, checked). The model is `ggml-large-v3-turbo.bin` (custom path), the clip `jfk.wav` (11 s). RTX 4070 SUPER.

What a run does, each in a fresh portable copy (`portable` marker, data beside the exe, its own pipe through `OXI_PIPE_SUFFIX`, so no autostart write and no update check):

- A, `preload_at_start` off: wait until 20 s after process start, read the daemon (private working set from `Win32_PerfFormattedData_PerfProc_Process.WorkingSetPrivate`, commit = `PrivateMemorySize64`, working set, threads, modules, `vulkan-1.dll`), wait a 60 s window, read again (processor time = the difference). No pipe connection is open in this window. Then connect to the pipe, ask for the device list (so the settings-connection GPU scan child is done), send one `TranscribeFile`: that is a first dictation after an idle unload (model load + decode + transcribe).
- B, `preload_at_start` on, `idle_unload_minutes` 1: connect as soon as the pipe is up, wait for the `Status` push with `loaded: true` (time from process start), read daemon and worker, graphics memory of the worker (`\GPU Process Memory(*)\Dedicated Usage`, because `nvidia-smi` prints `[N/A]` per process under WDDM), three more `TranscribeFile` jobs (warm), close the pipe, wait for the worker to exit, wait 5 s, read the daemon.

Config of the copy: hotkey chord `F24` (so no stray key of the owner starts a dictation into a real window), history on (`TranscribeFile` refuses with history off, `file_run` in `src/daemon/ipc.rs`), sounds and overlay at their defaults (on), autostart, update check and auto update off, `[ui] first_run_done = true`.

The delay figure is not the key-up path. No keyless path exists that includes the recording; `TranscribeFile` (the settings pipe request, History page "Transcribe a file") runs the daemon's real worker, coordinator slot and text pipeline on a wav. `warm job ms` is request to `FileResult`: it adds the decode child process, the cut at pauses and the history save. `warm engine ms` is the first progress push to `FileResult`: it still holds the history save. Neither holds the recording, audio processing, paste or sounds.

## Machine at the time

The box was busy (20-30 Claude chats, browsers, another agent's OxiYapper copy from `tmp\r71` running at times), so loads and delays move a lot. At the start of each run of the baseline row:

| run | free RAM | processor load | processes | graphics memory used (all apps) | other OxiYapper running |
|---|---|---|---|---|---|
| 1 | 7.8 / 31.2 GB | 93 % | 398 | 2210 MiB | none |
| 2 | 3.1 / 31.2 GB | 100 % | 439 | 2329 MiB | none |
| 3 | 5.2 / 31.2 GB | 91 % | 422 | 3565 MiB | none |

The owner's installed OxiYapper was not running. `HKCU\...\Run\OxiYapper` before and after: `"C:\Users\mky\Desktop\LiveProjects\OxiYapper\OxiYapper.exe"`, unchanged.

## Baseline row

Median (min-max) over 3 runs.

| metric | baseline |
|---|---|
| idle daemon, private working set (Task Manager "Memory") | 3.3 MB (3.2-3.4) |
| idle daemon, commit (private bytes) | 6.2 MB (5.9-6.2) |
| idle daemon, working set (with shared) | 18.4 MB (17.2-18.5) |
| idle daemon, threads / modules | 23 (22-23) / 51 |
| `vulkan-1.dll` in the idle daemon | no |
| idle processor time over a 60 s window | 0 ms in 3 of 3 |
| pipe ready after process start | 69 ms (35-99) |
| preload: process start to `loaded` | 2363 ms (2056-11979) |
| daemon after the load: private WS / commit / threads / modules | 3.6 MB / 6.5 MB / 25 / 55 |
| worker loaded: private WS | 0.4 MB (0.4-1.4) |
| worker loaded: commit | 2315 MB (2315-2315) |
| worker loaded: working set / threads / modules | 0.7 MB (0.6-3.7) / 18 (16-18) / 81 |
| worker graphics memory (dedicated usage) | 1821.3 MB (3 of 3 the same) |
| graphics memory used on the card, change at load, all apps | 1666 MiB (433-1788), other apps move it |
| warm job, request to result | 878 ms (440-1001); runs 1-3 gave 878 / 924 / 623, 552 / 431 / 440, 1022 / 715 / 1001 |
| warm job, first progress to result | 575 ms (316-748) |
| first job after an idle start (load + decode + transcribe) | 17445 ms (5267-28652) |
| worker private WS after the jobs | 0.3 MB |
| worker exit after the pipe closed (`idle_unload_minutes` 1) | 52 s (47-54.4) |
| daemon after unload: private WS / commit | 3.7 MB (3.6-3.8) / 6.5 MB (6.4-6.5) |
| daemon after unload: threads / modules | 23 / 55 |
| `vulkan-1.dll` in the daemon after unload | no |

One run with sounds off (`baseline-sounds-off`): idle private WS 3.4 MB, commit 6.2 MB, threads 23, modules 51, load 2329 ms, first job 5826 ms, warm job 677 ms. The default sounds add nothing visible to the idle daemon.

Full per-metric values: `tmp/footprint/results/baseline.md`, `baseline-summary.json` and `baseline-run1..3.json` (kept in the working tree, git-ignored).

## Round 7 result, same command, same hour (R7.6)

Both exes were run one after the other at 22:26-22:42 with the same command (`-Runs 3`, turbo, `jfk.wav`), so the machine state is the same for both; the morning baseline above had the processor at 91-100 % and is not comparable for times.

- before: the 2026-11-30 release build, SHA-256 `E93365FEBD69...` (a copy of the owner's installed exe, label `baseline-rerun`);
- after: `main` at `6fc2f0b` (round 7 merged: idle trim, graphics-memory placement, streaming off, dependency update), `cargo build --release --locked --features vulkan`, 102 529 024 bytes, SHA-256 `27CA3BA601D0...` (label `r7-final`). `dxgi.dll`, `pdh.dll` and `vulkan-1.dll` are delay-loaded (`llvm-readobj --coff-imports`).

Median (min-max) over 3 runs.

| metric | before | after | change |
|---|---|---|---|
| idle daemon, private working set (Task Manager "Memory") | 3.3 MB (3.3-3.4) | 0.9 MB (0.9-0.9) | -73 % |
| idle daemon, commit | 6.1 MB (6.0-6.2) | 5.7 MB (5.7-5.8) | -0.4 MB |
| idle daemon, working set with shared pages | 18.4 MB | 15.7 MB | -2.7 MB |
| idle daemon, threads / modules | 23 / 51 | 25 / 46 | +2 threads (hook-event relay, trim), -5 modules |
| idle processor time over 60 s | 0 ms | 0 ms | same |
| daemon after the model unloads, private WS | 3.8 MB (3.8-3.9) | 0.9 MB (0.9-0.9) | -76 % |
| preload, process start to `loaded` | 1297 ms (1293-1301) | 1293 ms (1292-1349) | same |
| worker graphics memory (turbo) | 1821.3 MB | 1821.3 MB | same |
| warm job, request to result (11 s clip) | 378 ms (374-378) | 377 ms (376-378) | same |
| first job after an idle start (load + decode) | 1622 ms (1621-1624) | 1620 ms (1614-2184) | same |
| worker exit after the pipe closed | 55.1 s | 55.1 s | same |

So round 7 cut the idle memory to about a quarter and did not make loading or transcribing slower on a free graphics card. Not in this table: the first key press after a trim (no keyless path; R7.1 measured the hot paths apart: microphone open to first sample median 17.5 ms warm against 17.1 ms after a trim, best case 3.7 ms slower), and the full-card case of R7.2 (two other processes holding 10.5 of 12 GB on the RTX: the first R7.2 rule fell to the integrated card, 37 s per 11 s clip; Auto now loads the compact file on the card when it is on disk and fits, else runs on the processor as SPEC says and tells why; turbo on the processor took 89 s for the same clip on this busy box against 0.36 s on the free card, so on a loaded machine the compact file is the practical fallback).

Reproduce: the two commands of the Method section with `-Exe <before exe> -Label baseline-rerun` and `-Exe <after exe> -Label r7-final`, one after the other.

## Against R6.2 (ROADMAP)

| item | R6.2 (2026-11-30) | here | note |
|---|---|---|---|
| idle working set | 20 MB | 18.4 MB | same |
| idle private working set | 5.6 -> 4.5 MB after the config-watch cut | 3.3 MB | same order; this run has no history entries |
| idle "private" memory | 61.5 MB | 6.2 MB (commit) | not reproduced. Two readings agree on 6.0 MB for this exe (`PrivateMemorySize64` and the WMI `PrivateBytes`). The 61.5 MB figure may be from before the later trims or from the owner's config (741 history entries, overlay, a real dictionary); sounds are not the cause (sounds off: 6.2 MB). Not found out. |
| threads / modules after unload | 24 / 53 (after the child) | 23 / 55 | two more modules here |
| `vulkan-1.dll` in the daemon | none | none | same |
| worker graphics memory | 1.6-1.8 GB | 1821.3 MB | same |
| worker private WS, loaded / after jobs | 0.4 / 0.6 MB | 0.4 / 0.3 MB | same |
| worker commit | 4.1 GB (VRAM mapped) in the Cut note, 1.7-2.4 GB private in the table | 2315 MB | matches the table figure |
| load, spawn to loaded | 1.25-1.33 s (`Client::load`, warm cache) | 2.06-2.4 s, one run 12 s | here: process start to `loaded` seen over the pipe, polled every 100 ms, and the settings connection's GPU scan child runs at the same time as the load; the 12 s run had the processor at 91-100 % |
| 11 s clip | 0.20-0.22 s through the child | 0.44-1.0 s request to result, 0.32-0.75 s engine part | other path: decode child, cut, history save are inside; not the same figure |
| worker exit after the last job | about a minute (the limit) | 47-54 s after the pipe closed | measured from the pipe close after the last job; the limit's own start point was not read |

## What this harness cannot measure

- The key-up delay of a real dictation (recording, audio processing, paste). Only the worker and coordinator path on a wav is timed. A test-only path in `src/` would be needed for the rest; none was added.
- A cold load from disk: the model file was read by earlier runs, so the OS file cache state was not controlled; the first-job column mixes whatever cache state it met with the machine load (5.3 s to 28.7 s).
- Load time without the pipe: with no keyless path to see "loaded", the harness connects, and the connection starts a GPU scan child (`settings_connected` in `src/daemon/ipc.rs`). That child is a disturbance in the load time; the first-job figure in A waits for it before sending.
- Graphics memory per process through `nvidia-smi`: `[N/A]` on this driver model; the OS counter is used.
