# OxiYapper roadmap

Each milestone fits one agent session and ends with checks anyone can run. Windows first: it is the owner's daily driver and v0.x must replace the owner's current dictation tool there. Then macOS, then Linux.

"Parallel with" means the milestones touch different crates or modules and can run in separate sessions at once. Every milestone ends with the CI gates green (`docs/ARCHITECTURE.md` section 14) and the docs it changes updated.

Owner data rule for every milestone: the 8 reference phrases, the owner's dictionary and replacements live in a private folder outside the repo, passed by path (`OXI_BENCH_DIR`). Nothing from it is ever committed, pasted into a test, or used as a fixture.

## M0 - Workspace and gates

Workspace (`oxi-core`, `oxi-whisper`, app at the root), lints, `deny.toml`, `_typos.toml`, `rustfmt.toml`, nextest config, CI gates, CONTRIBUTING, AGENTS.

Done when: `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo build --release --features vulkan` pass on Windows and the exe prints the whisper system info; the first push to GitHub turns `ci-ok` green (owner pushes).
Status 2026-12-22: done; the code is in `main` and `ci-ok` is green on `98835dd`; releases are built from it.

## M1 - Core state machine and config

`oxi-core::machine` (phases, events, effects, timers, double tap, taps, Esc, queue of two jobs, watchdog key-up), `oxi-core::config` (schema v1, defaults, migrations framework, unknown keys kept, newer version read-only), `oxi-core::paths` (per-OS layout as pure functions of base dirs, portable marker).

Done when: table tests cover edge cases 1-12 of ARCHITECTURE section 11; the proptest invariants (no paste after Esc, one whisper job at a time, back to Idle) pass with 10 000 cases; a v1 fixture round-trips byte-identical.
Status 2026-12-22: built; the code is in `main` and `ci-ok` is green on `98835dd`; the manual and on-device checks of "Done when" are not recorded here.

## M2 - Text pipeline and dictionary budget

Parallel with M1 and M3. `oxi-core::text` (newline strip, trim, hallucination filter with a shipped default list, replace engine, trailing space, BOM/UTF-16 file reading), `oxi-core::dictionary` (whisper.cpp greedy tokenizer over the embedded multilingual vocab, first-lines-that-fit prompt builder).

Done when: proptest and insta suites from ARCHITECTURE section 13 pass; the token count of a synthetic 300-word list matches `whisper_tokenize` (checked in M3's regression job).
Status 2026-12-22: built; the code is in `main` and `ci-ok` is green on `98835dd`; the manual and on-device checks of "Done when" are not recorded here.

## M3 - Whisper worker and models

Parallel with M1 and M2. `oxi-whisper`: load/unload, device list and choice by name, CPU fallback, transcribe with language and prompt, segment `no_speech` probabilities exposed. `oxi-core::models` registry with commit-pinned URLs and SHA256. Download with Range resume and hash check. Hidden `OxiYapper bench <dir>` subcommand (wav in, text and timings out). CI: cache ggml-tiny.bin with a pinned SHA256 and run the jfk.wav WER test.

Done when: `bench` on jfk.wav prints the right sentence on CPU and on the RTX 4070 SUPER via Vulkan; the CI test job runs the WER test (WER under 0.2) instead of skipping; a corrupted model file is refused with a hash error.
Status 2026-12-22: built; the code is in `main` and `ci-ok` is green on `98835dd`; the manual and on-device checks of "Done when" are not recorded here.

## M4 - Audio pipeline

Parallel with M3. `oxi-platform` crate appears with `Capture` (cpal, rtrb ring, level atomic, device list, device-lost event). `oxi-core::audio`: mono, gain, 48 kHz RNNoise path, streaming 16 kHz resample, trim with speech gate, normalise. Crash-safe wav writer (`.part` + rename).

Done when: DSP unit tests on synthetic signals pass; `OxiYapper bench --record 5 out.wav` (debug flag) records from the default mic on Windows and the wav plays back at 16 kHz mono; unplugging a USB mic mid-recording keeps the captured part.
Status 2026-12-22: built; the code is in `main` and `ci-ok` is green on `98835dd`; the manual and on-device checks of "Done when" are not recorded here.

## M5 - Measurement: Vulkan vs CUDA, audio defaults, reference phrases

Needs M3 and M4. On the owner's machine, through `bench` on the private phrases:
- Vulkan vs CUDA on the RTX 4070 SUPER: p50/p95 latency for turbo, large-v3 and podlodka, cold load time, VRAM after unload, `flash_attn` on/off, and whether GPU OOM aborts the process (decides the whisper child-process proposal, ARCHITECTURE section 8).
- Audio defaults: normalise, trim, denoise, tail length, A/B on the same phrases.
- Results go into `docs/research/bench-<date>.md` as numbers only (no phrase text, no audio).

Done when: the document states keep or drop CUDA with the numbers; the CI CUDA job becomes blocking or is removed; defaults in `oxi-core::config` match the measured winners; **word edits against the owner's reference texts are not worse than the owner's bench** (owner decision 2026-11-06: defaults trim+normalise on; 25 vs 24 edits measured).
Status 2026-12-22: measured (`docs/research/bench-2026-11.md`); CUDA kept as a build-from-source option, its CI job is informational.

## M6 - Windows hotkey, tray, daemon wiring

Needs M1. Hook thread with `WH_KEYBOARD_LL`, chord tracking, VK 0xE8 Start suppression, Esc swallow, physical-state watchdog, reinstall on resume/unlock. Tray with three state icons. `src/daemon/` coordinator executing effects. Minimal clipboard paste (set + Ctrl+V, no restore yet). Single instance socket. Logs.

Done when: on the owner's PC, holding Ctrl+Win, speaking and releasing pastes text into Notepad; Start never opens; Esc cancels; a second launch exits and the first stays.
Status 2026-12-22: built; the code is in `main` and `ci-ok` is green on `98835dd`; the manual checks of "Done when" are not recorded here.

## M7 - Windows paste, all edge cases

Needs M6. Modifier wait, UIPI check, clipboard snapshot/restore with sequence number, cloud exclusion always and Win+V history exclusion by setting (default: kept in history), type mode only when chosen or the clipboard is locked, per-app rules, "Copy last text" tray item.

Done when: QA checklist paste rows pass on Windows (Notepad, browser, Windows Terminal, RDP, an elevated Notepad, a game chat in type mode); by default Win+V history shows the dictation (on top for now; "second, under the earlier copy" is deferred, see the Win+V probe in the deferred list below) while Ctrl+V returns the earlier copy (an earlier copy excluded from history stays excluded), and neither when the setting is off; the cloud clipboard never gets the text; platform smoke test for clipboard round trip runs in CI on Windows.
Status 2026-12-22: built; the code is in `main` and `ci-ok` is green on `98835dd`; the manual checks of "Done when" are not recorded here.

## M8 - Windows overlay

Parallel with M7. Layered no-activate click-through window, tiny-skia pill with live meter, positions, per-monitor DPI, hide over fullscreen.

Done when: the fullscreen game case passes (open chat, dictate, Enter sends the message, the game never loses focus); no flicker on show/hide recorded at 60 fps; two monitors with different DPI place the pill in the right corner of the foreground window's monitor.
Status 2026-12-22: built; the code is in `main` and `ci-ok` is green on `98835dd`; the manual checks of "Done when" are not recorded here.

## M9 - Settings UI, IPC, config watch

Needs M1; parallel with M6-M8. `oxi-settings` crate (Slint), IPC messages, config writer (temp + rename), daemon watcher, hotkey picker with visual keyboard and capture mode, mic picker with live meter, model page with download progress, dictionary token counter, replacements editor, overlay position pickers, About with the "Made with Slint" badge. Add the Slint licence exception to `deny.toml`.

Done when: Slint UI tests pass headless; changing the hotkey in settings takes effect in the daemon without restart; killing settings during hotkey capture restores the hotkey; a broken hand-edited config shows its line number.
Status 2026-12-22: built; the code is in `main` and `ci-ok` is green on `98835dd`; the manual checks of "Done when" are not recorded here.

## M10 - History, sounds, autostart, updates, first-run wizard

Needs M7 and M9. History save and retention, history view (play, copy, add to replacements), start/stop sounds, autostart with path re-registration, daily update check with badge and Install, first-run wizard (mic, model, hotkey).

Done when: retention test deletes oldest first and nothing else; autostart survives moving the portable folder after one manual start; update check offline produces no notification.
Status 2026-12-22: built (history, sounds, autostart, self-update, wizard); the manual checks of "Done when" are not recorded here.

## M11 - Windows release (owner switches)

Needs M5-M10. cargo-packager per-user NSIS installer (no admin) and portable zip with the `portable` marker, in `release.yml`. Full Windows QA checklist. Owner migration (SPEC round 4): copy the owner's dictionary into the local config, reuse the podlodka model already on disk after a SHA256 check, import the previous tool's history (its SQLite db + audio) through an import command; none of it enters the repo.

Done when: a tagged pre-release installs without admin on a clean Windows user, the full Windows QA checklist passes, and the owner uses OxiYapper as the only dictation tool for 3 days with no blocking bug.
Status 2026-12-22: partly. The portable zip and bare exe ship as pre-releases; there is no stable tag yet. The NSIS installer is dropped (SPEC round 3, owner 2026-11-15). No import command for the previous tool's history is in the code. The QA checklist and the 3 days of use are not recorded here.

## M12 - macOS

Needs M11. Hotkey (handy-keys event tap), paste (NSPasteboard, CGEvent, layout key code, secure input), non-activating NSPanel overlay, tray, permission checks in the wizard (Microphone, Accessibility, Input Monitoring), Metal build, .app and .dmg, bundle id fixed.

Done when: the macOS QA checklist passes on Apple Silicon; the 8 reference phrases give the bench text with Metal.
Status 2026-12-22: not started (`crates/oxi-platform/src/macos/mod.rs` is empty; CI only builds).

## M13 - Linux X11

Parallel with M12. evdev hotkey with the `input` group check, XTest paste with terminal rules, override-redirect overlay with empty input shape, ksni tray, Vulkan build, AppImage and .deb.

Done when: the Linux QA checklist passes on an X11 session (Ubuntu LTS); missing `/dev/input` access shows the instructions instead of failing silently.
Status 2026-12-22: not started (`crates/oxi-platform/src/linux/mod.rs` is empty; CI only builds).

## M14 - Linux Wayland

Needs M13. Spike first, then build: GlobalShortcuts portal hotkey, RemoteDesktop portal keyboard, wtype/ydotool fallbacks, wlr-layer-shell overlay, GNOME behaviour without layer-shell. Close the OPEN item in SPEC.md with what was measured.

Done when: dictation pastes on GNOME Wayland and KDE Wayland, or the unsupported path says "press Ctrl+V" with the text on the clipboard; SPEC.md has no Wayland OPEN item left.
Status 2026-12-22: not started.

## M15 - v1.0

Needs M11-M14. Full QA checklist on all three OSes, README with install and permissions per OS, CHANGELOG, SECURITY contact verified, release notes, tag `v1.0.0`.

Done when: every QA row passes on Windows, macOS and Linux X11; CI `ci-ok` is green on the tag; the release has artifacts, SHA256SUMS and attestations for every target.
Status 2026-12-22: not started.

## Round 6 (2026-11-30): idle footprint and quality

Order below. SPEC "Decided in round 6" is the owner's goal. Facts gathered on 2026-11-30 (chat "OxiYapper: idle footprint, quality, plan"): the owner's history holds 741 dictations, 149 min, all podlodka, from 2026-11-11 to 11-16, and only 1 was edited by hand, so there are no reference texts yet. The visible error rate on the owner's text is about the same for OxiYapper and the Claude app's dictation (0.68 vs 0.47 clear errors per 100 words, a difference that does not count with 16 vs 20 errors). The top error kind in both is English terms (Claude, main, worktree, edge cases, nginx, issues). The Claude app's dictation is probably Deepgram Nova-3 with key terms, but that is not confirmed.

### R6.1 - Gold set and scoring bench
Make a reference set without the owner's time (owner 2026-11-30: «Без меня: согласие движков»): 40-60 of the owner's recordings (short, medium and long, Russian with English terms); the reference text of each is what the strongest engines agree on word by word (ROVER over at least 3 engines, cloud ones included once their keys exist); a word they disagree on is marked unsure and scored apart. Known limit: an error all engines share is not seen. `OxiYapper bench` scores any engine or setting on it: word errors, English-term errors, delay after key-up, peak RAM and graphics memory. Results only as numbers, in `docs/research/` (no phrase text).
Done when: the bench prints one table for turbo, turbo q5_0 and podlodka on the gold set, run twice with the same result.
Status 2026-12-22: done (`docs/research/bench-2026-11-30-consensus.md`, replaced by `bench-2026-12-10-quality.md`).

### R6.2 - Idle footprint
Measured 2026-11-30 (release Vulkan build, portable copy, RTX 4070 SUPER): idle daemon 20 MB working set, 61.5 MB private, 0.05 % of one core, no Vulkan DLL; turbo loaded on Vulkan 38-115 MB working set (peak 1.13 GB while uploading), +1.8 GiB graphics memory, 2.4-4.6 s to load from the OS cache; podlodka +3.5 GiB, 2.8-4.3 s; transcription of 3 / 10 / 30 s clips 0.3 / 0.5 / 1.0 s with turbo. After an unload the graphics memory comes back, but the process keeps +58 MB private, +10 threads and +30 DLLs (vulkan-1, both drivers, third-party Vulkan layers), because ggml-vulkan keeps its device until exit (`ggml-vulkan.cpp:1954`); opening settings also loads Vulkan into the daemon (`src/daemon/ipc.rs:1548`, `list_devices`). Fix (owner OK 2026-11-30), built: the whisper worker child process of ARCHITECTURE section 8, which exits on unload. Measured after, same script and machine (portable copy, test pipe, `preload_at_start` on, `idle_unload_minutes` 1, turbo on Vulkan), release Vulkan builds before and after: daemon private memory idle 61.8 / 61.5 MB, loaded 2374.6 / 61.6 MB, after unload 119.9 / 61.5 MB; modules idle 53 / 53, loaded 83 / 53, after unload 83 / 53; `vulkan-1.dll` in the daemon after unload yes / no; threads after unload 35 / 24. The child holds the model: 1.6-1.8 GB graphics memory, 1.7-2.4 GB private, and it is gone about a minute after the last job (the idle limit), 0.12-0.14 s from the drop of the client to the exit. The settings window no longer loads Vulkan into the daemon (a settings window open: 57 modules, none a graphics driver; before 83). Load from spawn to loaded, `Client::load` of turbo on Vulkan, warm file cache: 2.3 s once, then 1.25-1.33 s (4 runs); an 11 s clip transcribes in 0.20-0.22 s through the child. The first dictation after an idle unload pays this load, as before. Not measured yet: cold load from disk (bench hashes the file first, `src/bench.rs`), processor speed on a quiet machine.
Cut 2026-11-30 (after the owner saw ~150 MB in Task Manager, all of it the whisper child kept by `idle_unload_minutes = 0`): the child trims its working set after each reply when the model is on a GPU (private working set loaded 0.4 MB, after 10 jobs 0.6 MB, idle 1.6-2.0 MB, was 71-73 / 94-130 / 94-129 MB; interleaved A/B 6 rounds: no stable speed cost); the daemon's config watch blocks with no timeout (idle wakeups 31.7/s -> 0.24/s, CPU over 305 s 156 ms -> 0 ms, private working set 5.6 -> 4.5 MB). The 4.1 GB "commit" of the child is VRAM mapped into the process (ReBAR), not RAM.
Then cut: what stays loaded after an unload, the load time (q5_0 turbo is 547 MiB against 1.5 GB), cold load from disk. Residency setting with a recommendation: in RAM, in graphics memory only, freed at once, freed when a full-screen game runs (`SHQueryUserNotificationState`) or the graphics-memory budget runs low (`IDXGIAdapter3::QueryVideoMemoryInfo` and its budget-change event, no polling). Transcribe while the person is still speaking (VAD pieces), so key-up waits only for the last piece.
Done when: idle RAM and the key-up delay of each residency choice are measured before and after, in `docs/research/`; the settings row shows the recommendation.
Status 2026-12-22: partly. Built: the worker child, load at start, free after N minutes or at once, and freeing on a graphics-memory budget drop (R7.2). Not built: freeing when a full-screen game runs. Key-up delay per residency choice is not measured.

### R6.3 - More engines
A second local engine for Russian, GigaAM v3 (MIT, ONNX, punctuation in the e2e variant), and cloud engines behind one engine interface: Deepgram Nova-3 with the dictionary as key terms, Soniox, ElevenLabs Scribe, Gemini audio, Google Speech-to-Text, OpenAI. Each is scored on the gold set first. Key pools per provider and purpose (SPEC round 6): ordered, free first, a key at its quota hands over to the next; keys stored with Windows DPAPI, never logged. Turning a cloud engine on shows who receives the audio.
Done when: the gold-set table has a row per engine; a cloud engine off makes no network call (test); the key screen passes a blind test.
Status 2026-12-22: not built. The app has one engine, local whisper; cloud engines were used only by `scripts/cloud-ref.py` for the bench.

### R6.4 - Combining and correction
Several hypotheses (two engines, or two decodes) are merged by word voting (ROVER) or picked by a small model; correction by a local or cloud model limited to the dictionary terms and punctuation. The delay budget is a setting (default from measurements, owner accepts 1-2 s).
Done when: the best combination beats the best single engine on the gold set by a margin above the run-to-run noise, within its delay budget, and is a setting that is off by default.
Status 2026-12-22: not built in the app; measured offline only (R7.5).

### R6.5 - Self-tuning
Watches residency churn, load times, graphics-memory pressure, how often dictation is used and the error signals, at no measurable idle cost (no polling timers); recommends settings and changes them itself with a note and an undo. On by default, one switch turns it off. Text-changing settings wait for the SPEC OPEN item.
Done when: each rule has a pure test in `oxi-core`; idle processor time with it on equals that with it off.
Status 2026-12-22: not built.

### R6.6 - Smaller history audio
Store new recordings as FLAC (lossless, about half the size of wav); Opus as an option once the gold set shows it does not hurt recognition. Old wav entries are converted losslessly in the background. The documented entry format gains the new extension.
Done when: Transcribe again and the Test page read FLAC entries; the history size drops by the measured share.
Status 2026-12-22: not built; history audio is wav (`docs/HISTORY-FORMAT.md`).

### Deferred: dictionary from the owner's own text
Proposal: suggest dictionary words from the English terms the person types (a folder of their text), since the errors seen on 2026-11-30 are mostly terms. Needs the owner's OK.

## Round 7 (2026-12-10): near-zero idle, GPU-first quality

SPEC "Decided in round 7" is the goal. Baseline: the release Vulkan build of 2026-11-30 (R6.2 numbers above). Pieces R7.1-R7.4 touch different code and run in parallel; R7.5-R7.7 follow.

### R7.0 - Footprint harness and baseline
`scripts/bench-footprint.ps1`: runs a portable copy of a given exe in the project's git-ignored `tmp/`, measures idle (private working set, commit, threads, modules, processor time over 60 s), model load (time, child memory, graphics memory), a dictation's delay after key-up through a test path (no real keys), and after-unload; three runs, median and spread, JSON plus a markdown row.
Done when: the baseline exe and the new exe each have a row from the same command in `docs/research/`.
Status 2026-12-10: done; both rows, run one after the other, in `docs/research/bench-2026-12-10-footprint.md`.

### R7.1 - Idle daemon near 1 MB
Trim the daemon's working set once it is idle, find and cut what holds its ~60 MB commit, keep recording start as fast as before (measured).
Done when: R7.0 shows the idle private working set and commit before and after, and the start latency is not worse.
Status 2026-12-10: done; idle private working set 3.3 -> 0.9 MB, commit 6.1 -> 5.7 MB (the ~60 MB of R6.2 was not reproduced). Microphone open to first sample: median unchanged, best case 3.7 ms slower after a trim; a real key press through the live hook is not measured (no keyless path).

### R7.2 - Graphics-memory-aware placement
Before a load, read the OS graphics memory budget of the adapter (`IDXGIAdapter3::QueryVideoMemoryInfo`); a model that does not fit runs on the processor (or its compact twin on disk); a budget drop while a loaded model is idle frees it (budget-change event, no polling). Measured per-device speed decides when both fit. The pure rule is in `oxi-core` with tests.
Done when: the rule's tests pass; on this machine a forced small budget picks the processor and says why.
Status 2026-12-10: done; with two processes holding 10.5 of 12 GB the real child answered "graphics memory is short (1481 MiB free, the model needs 2371 MiB): running on the processor". Not tested with a real game; the way back to the card fires only if Windows raises a budget event when memory frees (not observed here), else at the next load.

### R7.3 - Transcribe while speaking
Pieces cut at pauses go to the worker during the recording; key-up waits only for the last piece. earshot 2.0 replaces 1.2 here (its VAD is the cutter). Scored on the consensus set against whole-clip decoding.
Done when: the bench shows key-up delay and word errors for both; it is on by default only if the word errors are not worse.
Status 2026-12-10: built behind "Transcribe while I speak" (Model > Speed), off by default: on the owner's History every piece rule that cut anything changed words against whole-clip decoding (against the three-model consensus turbo +1..+17, podlodka +2..+15 word errors of about 1540; key-up p95 moved only with 500 ms pauses), two runs identical (`docs/research/bench-2026-12-10-streaming.md`). earshot 2.0 is in. Open: a rule that changes no words (see FINDINGS-OPEN).

### R7.4 - Dependencies and legacy
Lockfile update, one decoder where two do the same job, MSRV, build warnings, the open test findings.
Done when: `cargo update` leaves nothing behind but dated holds, and the findings it covers are closed.
Status 2026-12-10: done; holds dated in `docs/research/stack-2026-11.md`.

### R7.5 - Honest quality reference
A gold set whose reference includes at least one engine outside the whisper large-v3 family (a free cloud tier, once the owner adds a key) and at least four models, so the scored one is left out of its own reference. Then: best default model for a free graphics card, compact twins, several passes combined (R6.4).
Done when: one table ranks the models and the combination on it, run twice with the same result.
Status 2026-12-10: the ranking and combinations are done (`docs/research/bench-2026-12-10-quality.md`, reruns identical). Open: the combination inside the app (R6.4; the triple podlodka + turbo + GigaAM-v4 cut errors by 1.5-1.7 points, GigaAM needs a runtime in the app), and the Gemini voter (its key was refused).

### R7.6 - Numbers in the README
The R7.0 and R7.5 tables, before against after, with the command that reproduces each; comparisons with other apps only where measured here or published by them, marked which.
Status 2026-12-10: done (README "Measured"); no other app publishes an idle memory figure, so the app table holds sourced facts only.

### R7.7 - Ship
Review, scoped checks, merge, push, CI green, prerelease, the owner's installed copy updated, scratch removed.
Status 2026-12-22: CI green on `98835dd` and pre-release `v0.1.0-pre.21` is built from it; the installed copy and scratch cannot be checked from the repo.

## Deferred from the UI-polish run (2026-11-10)

- Win+V "user copy on top" via `SetHistoryItemAsContent`: needs a probe on a separate Windows account or VM, never the owner's machine (live clipboard tests evict real Win+V entries).
- Known limitation, `crates/oxi-core/src/paste/mod.rs` ~:676/:735: the user copies Y, then a files or password entry, then dictates while Y is still registering under a stalled history service; Y can be missing from Win+V. Verify with the same probe. Same probe for the 3-4 s dictation when a WinRT history call times out (safe fallback).
- Test page wording: purpose and "sets" text; the shots had no history data (the "Run off" reason exists, `test.slint:399-400`).
- Done (`23ccddb`): one output stream serves every sound and closes 30 s after the last (`src/daemon/sound.rs`).
- Done (`55e48bf`): a History page opens only its own files. The folder is still listed per page (`history::list_from`).
- `regen_icons` (`crates/oxi-platform/tests/draw.rs:580`) does not write the window logo PNGs; the current PNGs match, risk only on the next mark change.
- Done (`55e48bf`): `SpeechHeard` also counts the earshot voice gate when trim is on (`crates/oxi-core/src/audio/pipeline.rs`, `Heard`).
- Own Lock (double-tap lock) sound role is missing (`crates/oxi-core/src/machine/state.rs:846` replays Start).
- Settings slider: 10 px start offset and the reserved Delete slot at 1920 wide; needs a pixel pass.
- Test page Record/Stop has no glyph on purpose (`test.slint:420` keeps one width); a Phosphor copy glyph is not vendored.
