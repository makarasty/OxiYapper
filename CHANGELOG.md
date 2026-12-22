# Changelog

All notable changes to OxiYapper are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- First-run setup wizard: Welcome, Model, Hotkey, Microphone, Try it; skip at any time, open again with System > General > Run setup again.
- Packaging: the Windows zip now holds the C++ runtime DLLs next to the exe and starts on a clean Windows; a bare `OxiYapper-<version>-windows-x64.exe` is released too, with `SHA256SUMS` and build provenance. Every green commit on `main` becomes an automatic pre-release, and only the newest release is kept.
- Model > Speed > "Transcribe while I speak", off by default: pieces cut at pauses are transcribed during the recording. Off because on real dictations it changed words against transcribing the whole clip.
- The README has a Measured section: idle memory before and after, the model ranking on real Russian dictation, and facts about other local dictation apps, each with how to reproduce it.
- Vulkan is loaded on demand: without a Vulkan driver the exe still starts and runs the model on the CPU. A CPU with AVX2 is required.
- Self-update: once a day (and on Check now in System > Updates) OxiYapper looks for a newer release on GitHub, pre-releases included; with "Install updates automatically" on (default) it downloads the exe, checks it against `SHA256SUMS`, swaps it in when you are not dictating and restarts. A read-only folder or the switch off offers the download page instead.

### Changed

- Whisper runs in a child process of the same exe that ends when the model unloads, so the tray app returns to its idle size (no Vulkan loader or GPU driver left in it), and a GPU failure no longer takes down the hotkey. The settings window's GPU list comes from a short-lived child too.
- The idle app gives its own memory pages back to Windows five seconds after start-up, a dictation, a model unload or a closed settings window: Task Manager's Memory for it falls from about 3.2 MB to about 1 MB.
- Run the model on: Auto now reads the free graphics memory before each load (a game may hold most of it) and loads on the graphics card, the compact file, or the processor, and says which; it never falls to the integrated card when a discrete one exists. When Windows reports the memory short while a model is loaded, the model is freed once you are not dictating, and it returns to the card when memory frees up. The memory readers live in the Whisper child, so the idle app does not load them.
- Dependencies updated (`cargo update`, ureq 3.6, earshot 2.0 voice detection); Rust 1.95 is the minimum.
- The dictation language is Auto by default; the Recommended mark in the model gallery follows it.
- Windows 10 and 11 (64-bit) only. Linux and macOS archives are no longer released and the CUDA build is dropped; they may return once there is a way to test them.
- The README covers the wizard, Auto, updates, the two network uses (model download and update check) and the new download files.

### Fixed

- A typo in `config.toml` no longer deletes old recordings, puts dictations into Win+V or turns update checks back on: until the file reads again, no limit prunes the history and the updater keeps its last settings. If the typo is there when the app starts, new dictations are not saved either, because the file may have turned saving off.
- Editing, restoring or transcribing a recording again cannot lose the earlier text when the disk is full or the PC goes down in the middle.
- An update waits for a running file transcription, Test comparison or model download instead of cutting it off.
- Type mode stops when you switch to another window, so the rest of a long dictation does not land there; a paste follows the window that is in front at the moment of the paste.
- Starting the settings a second time raises the open window; the two no longer push each other offline.
- The player no longer waits for ever for the word times of a recording of two hours and more.
- The app scan finds programs whose folder has a comma in its name.

### Security

- A DLL dropped beside the bare exe (in Downloads, say) is no longer loaded in place of the Windows one; the C++ runtime files are the one exception.
- The start check of an update runs exactly the file whose SHA256 was checked.
- Custom sounds refuse network paths written with mixed slashes.

## [0.1.0] - not released yet

First public version. Windows 10 and 11 only; macOS and Linux builds compile but do not dictate yet.

### Added

- Push-to-talk and toggle dictation on a global hotkey (default Ctrl+Win), double tap to lock recording, optional Esc cancel, a hold gap that continues the same dictation, and a visual keyboard to pick any chord.
- Local transcription with whisper.cpp: Vulkan and CUDA builds, choice of the device the model runs on with CPU fallback, background load on key press, unload after idle or right away, optional load at start.
- Model gallery: Whisper large-v3 turbo, large-v3, a Russian large-v3 (podlodka), their compact files, Distil-Whisper English, small and base; downloads pinned to a Hugging Face commit, resumable and checked by SHA256; a Recommended mark from the graphics memory, system memory, free disk and language; your own `.bin` file; a model per dictation language.
- Paste through the clipboard with your own copy restored, a Type mode for games, terminals and remote desktop, Win+V history control, admin-window detection, optional Enter after paste, line joining for classic consoles, and per-app rules (mode, speed, language, model, text options).
- Audio pipeline: microphone picker that follows the Windows default, boost, loudness levelling, silence trimming, RNNoise noise reduction (light / medium / strong / auto), low-rumble filter, stereo side, speech sensitivity and edge presets, settings per microphone, a 3-second mic check, and suggestions from your recent recordings.
- Text: dictionary in the Whisper prompt with a token budget, replacements, filler-word removal, phrase shortcuts, punctuation from pauses, voice commands (new line, new paragraph, delete the last sentence), style switches, holding back unsure words, and suggestions learned from past dictations and edits. Everything that changes the text is off by default.
- Overlay pill with a live meter that never takes focus, positions, hide over fullscreen apps; start, stop, ready, cancel and error sounds with your own files.
- History: audio and text saved while recording (survives a crash), retention by age and size, player, search, export, transcribe again, transcribe an audio file (wav, ogg, mp3, m4a, flac); documented entry format (`docs/HISTORY-FORMAT.md`).
- Test page: a three-step wizard that compares models and settings on your own recordings and offers the best one.
- Settings window: Home stats (dictations, words, speaking time and speed), light and dark theme, accent colours, search across every setting (Ctrl+F), tray icon with state colours, autostart at sign-in, portable mode.
- Write each dictation to a daily text or Markdown file.
- Release workflow with SHA256SUMS and build provenance (see Unreleased for what it builds now).

[Unreleased]: https://github.com/makarasty/OxiYapper/commits/main
[0.1.0]: https://github.com/makarasty/OxiYapper/releases
