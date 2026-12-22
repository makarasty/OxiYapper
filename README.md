# OxiYapper

Hold a hotkey, speak, let go: your words appear in whatever field has focus. Speech recognition runs on your own computer with [whisper.cpp](https://github.com/ggml-org/whisper.cpp), on the graphics card when there is one.

[![ci](https://github.com/makarasty/OxiYapper/actions/workflows/ci.yml/badge.svg)](https://github.com/makarasty/OxiYapper/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/img/home-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="docs/img/home-light.png">
  <img alt="OxiYapper settings window, Home page" src="docs/img/home-dark.png">
</picture>

**Status: early (0.1).** Windows 10 and 11 (64-bit) only for now. Linux and macOS are not supported yet; they may come later, once there is a way to test them.

## What it does

**Dictation**
- Push-to-talk (hold the keys) or toggle (press to start, press to stop). In push-to-talk, a double tap locks recording on. Default hotkey: **Ctrl+Win**; any chord can be set on a clickable on-screen keyboard.
- Text is pasted with the clipboard, and your own clipboard content is put back afterwards. A Type mode types the text instead, for games, terminals and remote desktops. Per-app rules can change the mode, speed, language, model and text options for one program.
- A small overlay pill with a live volume meter shows that it is listening. It never takes focus, so it is safe over a fullscreen game. Start, stop and "text ready" sounds, with your own sound files allowed.
- Dictate in any of Whisper's 99 languages. The language is Auto by default (detected for each dictation); you can pin one. A different model can be set per language.

**Text**
- A dictionary of names and rare words that Whisper should spell right, with a counter for how much of it the model can take.
- Replacements (`heard => wanted`), filler-word removal, phrase shortcuts (say a short trigger, get a stored text), punctuation from pauses, and voice commands (new line, new paragraph, delete the last sentence). All off by default.
- Optional: no full stop at the end, small first letter, hold back words Whisper was unsure of.
- Suggestions learned from your past dictations and edits (words to add, habits to switch on). Nothing changes until you press Apply.
- Can also write each dictation to a daily text or Markdown file.

**Audio**
- Microphone picker, boost, loudness levelling, silence trimming, noise reduction (off / light / medium / strong / auto), a low-rumble filter, and settings kept per microphone.
- A 3-second microphone check that tells you if you are too quiet or too loud.

**History and testing**
- Each dictation is saved (audio + text) in a local folder you choose, kept 30 days or 2 GB by default; can be turned off. Play, copy, transcribe again, export, or transcribe an audio file (wav, ogg, mp3, m4a, flac). The format is documented in [docs/HISTORY-FORMAT.md](docs/HISTORY-FORMAT.md).
- A Test page compares models and settings on your own recent recordings and shows the error rate of each, so you can pick the best one for your voice.
- Home page with daily counts: dictations, words, speaking time and speed.

**Settings window**
- Light and dark theme, accent colours, and a search box (Ctrl+F) that finds any setting and highlights it (on the History page, Ctrl+F searches your recordings).
- Starts at sign-in by default; lives in the tray. A setup wizard on first run, and automatic updates.

## Privacy

- Your audio and text never leave your computer. Recognition is local.
- The app goes online for two things only:
  1. Downloading a model you pick (from Hugging Face, pinned to a fixed version and checked by SHA256).
  2. Checking for a new version once a day and downloading it (GitHub only). The requests carry no personal data, only the user agent `OxiYapper/<version>`. Both can be turned off in System > Updates.
- All network code is in one module with a fixed list of allowed hosts (Hugging Face and GitHub).
- No telemetry, no accounts, no crash uploads.
- By default, logs hold timings and errors, never what you said (System > History and files > Log dictated text turns that on for debugging).
- History, usage stats and settings are plain files on your disk (`%APPDATA%\OxiYapper\` and `%LOCALAPPDATA%\OxiYapper\`). History can be turned off in System > History and files.

## Download and install

Go to [Releases](https://github.com/makarasty/OxiYapper/releases). Changes on `main` that pass CI are published as a pre-release that replaces the previous one (right after a stable release, until the version number is bumped, none is published); a stable release, once there is one, stays beside it until the next. So there is at most one of each, and the pre-release is the newer. Pick a file:

| File | Pick it if |
|---|---|
| `OxiYapper-<version>-windows-x64.zip` | You are not sure. The exe plus the C++ runtime DLLs: unzip anywhere and run it, on a clean Windows too, nothing to install. |
| `OxiYapper-<version>-windows-x64.exe` | You want the bare exe. It needs the [Microsoft Visual C++ Redistributable](https://learn.microsoft.com/cpp/windows/latest-supported-vc-redist) (x64) installed. |
| `SHA256SUMS` | To check your download: `certutil -hashfile <file> SHA256` and compare. |

Each file also has build provenance, which you can check with `gh attestation verify <file> --repo makarasty/OxiYapper`.

**Windows SmartScreen.** The binaries are not code-signed yet, so Windows may show "Windows protected your PC" on first start. Click **More info**, then **Run anyway**.

**Portable mode.** The zip is portable: it holds an empty file named `portable` next to `OxiYapper.exe`, so settings, models and history stay in a `data` folder beside it. For the bare exe, put that file next to it yourself.

**Updates.** OxiYapper checks GitHub once a day and, when you are not dictating, installs a newer version by itself and restarts. Under System > Updates you can switch the check or the automatic install off, or press **Check now**. If the folder cannot be written to, or the install switch is off, you get the download page instead.

![System > Updates](docs/img/updates.png)

## First run

On the first start a short setup wizard opens: **Welcome**, **Model**, **Hotkey**, **Microphone** and **Try it**. Skip it at any time; to see it again, use System > General > **Run setup again**.

| | |
|---|---|
| ![Setup wizard, Welcome](docs/img/wizard-welcome.png) | ![Setup wizard, Model](docs/img/wizard-model.png) |

1. Start `OxiYapper.exe`. An icon appears in the tray (it may be under the `^` arrow).
2. In the wizard (or on the **Model** page) download the model marked **Recommended**; it is picked for your graphics card, memory and language. Whisper large-v3 turbo is a good default.
3. The language is **Auto**, detected for each dictation. To pin one, use **Model > Languages**.
4. Click into any text field, hold **Ctrl+Win**, speak, let go. The text appears.

The settings open from the tray icon (click it, or right-click and choose **Settings**), or by starting `OxiYapper.exe` again.

If nothing is pasted, the overlay or the tray icon says why (for example "No speech model. Open Settings to download one").

## Models

All are downloaded from Hugging Face inside the app. You can also use your own whisper.cpp `.bin` file.

| Model | Download | Memory to run | Languages | Speed | Good for |
|---|---|---|---|---|---|
| Whisper large-v3 turbo | 1.6 GB | 2.3 GB | 99 | Fast | Most people: fast and nearly as accurate as large-v3 |
| Whisper large-v3 | 3.1 GB | 3.9 GB | 99 | Slower | The most accurate; wants a strong graphics card |
| Whisper large-v3 Russian | 3.1 GB | 3.9 GB | Russian | Slower | Russian, the most accurate there |
| Whisper turbo compact | 0.57 GB | 1.3 GB | 99 | Fast | Turbo for a card with little memory, or no card |
| Whisper large-v3 compact | 1.1 GB | 2.1 GB | 99 | Medium | Close to large-v3 at half the memory |
| Whisper Russian compact | 1.7 GB | 2.7 GB | Russian | Medium | The Russian model, nearly twice as fast |
| Distil-Whisper English | 1.5 GB | 2.2 GB | English | Fast | English only, fast and accurate there |
| Whisper small | 0.49 GB | 0.9 GB | 99 | Fastest | A PC without a graphics card; less accurate |
| Whisper base | 0.15 GB | 0.4 GB | 99 | Fastest | A weak PC; the least accurate |

"Memory to run" is graphics memory on a graphics card, or system memory on the processor. Model > Speed > **Run the model on** picks the device (Auto, processor, or a listed graphics card). Auto looks at how much graphics memory is free right before each load (a game may hold most of it): it loads on the graphics card when the model fits, the compact file when only that fits and is downloaded, and the processor otherwise. When it takes the compact file or the processor, the Model page and the tray tooltip say why. When the memory frees up again, the model moves back to the card at its next load.

## Measured

Every number here comes from a script in this repository and can be rerun. The machine: Windows 11, RTX 4070 SUPER (12 GB), 32 GB RAM, busy with other work during the runs. Details, spread and limits are in the linked files.

**Memory while waiting for the hotkey.** OxiYapper sits in the tray all day, so this is what it costs you most of the time. Whisper runs in a separate process that exists only while a model is loaded and quits after the idle timeout (5 minutes by default), taking its memory and the graphics driver with it.

| OxiYapper, idle in the tray | 2026-11-30 build | now | |
|---|---|---|---|
| Task Manager "Memory" (private working set) | 3.3 MB | **0.9 MB** | -73 % |
| the same after a model was loaded and unloaded | 3.8 MB | **0.9 MB** | -76 % |
| processor time over a minute | 0 ms | 0 ms | |
| model load (turbo, process start to ready) | 1.30 s | 1.29 s | same |
| 11 s clip, request to text (turbo, warm, graphics card) | 378 ms | 377 ms | same |
| graphics memory while turbo is loaded | 1821 MB | 1821 MB | same |

Median of 3 runs of each build, one after the other in the same hour. Reproduce with [`scripts/bench-footprint.ps1`](scripts/bench-footprint.ps1) (command and all metrics: [docs/research/bench-2026-12-10-footprint.md](docs/research/bench-2026-12-10-footprint.md)).

**Which model writes Russian dictation best.** 84 real dictations (21 minutes, Russian with English terms, 3,300 scored words), scored by word error rate (WER, lower is better) against the agreement of engines that are not the scored model. Reference "cloud": AssemblyAI, Deepgram and Groq. Reference "no Whisper": AssemblyAI, Deepgram and NVIDIA Parakeet, so no Whisper model votes.

| Model | WER, cloud reference | WER, no-Whisper reference | Decode time, median clip | Graphics memory |
|---|---|---|---|---|
| Whisper large-v3 Russian (podlodka) | 5.23 % | **5.85 %** | 1.3 s | 3.5 GB |
| Whisper Russian compact | 5.26 % | 5.94 % | 1.1 s | 2.1 GB |
| Whisper large-v3 turbo | 5.35 % | 6.24 % | **0.41 s** | 1.8 GB |
| Whisper turbo compact | 5.35 % | 6.33 % | **0.38 s** | **0.8 GB** |
| Whisper large-v3 | 5.11 % | 6.93 % | 1.3 s | 3.5 GB |

What this shows: the Russian model makes the fewest errors when no Whisper model is in the reference; turbo is about 3 times faster and close behind; the compact files lose nothing measurable at about half the graphics memory. large-v3 looks best only against the cloud reference, which contains Groq's copy of large-v3 itself. The recordings are the developer's own and are not published, so the exact figures cannot be rerun by others, but the method can be run on yours: the app's Test page compares models on your own History, and the full bench, scripts and every table are in [docs/research/bench-2026-12-10-quality.md](docs/research/bench-2026-12-10-quality.md).

**Other local dictation apps for Windows.** Facts from their own repositories and pages on 2026-12-10 (the OpenWhispr idle cell on 2026-12-22); none of these apps was installed or measured here, and none of them publishes an idle memory figure, so there is no memory comparison.

| App | Recognition | Graphics card on Windows | Built with | Model freed when idle |
|---|---|---|---|---|
| OxiYapper | local, whisper.cpp | Vulkan (any vendor), Auto by free memory | Rust + Slint | yes, the whole process exits (5 min default) |
| [Handy](https://github.com/cjpais/Handy) | local, whisper.cpp (transcribe-cpp), Parakeet | Vulkan | Tauri | yes, 5 min default ([settings.rs](https://github.com/cjpais/Handy/blob/main/src-tauri/src/settings.rs)) |
| [Buzz](https://github.com/chidiwilliams/buzz) | local, whisper.cpp / faster-whisper; or OpenAI API | CUDA, Vulkan | Python + Qt | not stated; a file and live transcriber, no dictation hotkey |
| [OpenWhispr](https://github.com/OpenWhispr/openwhispr) | local whisper.cpp / Parakeet, or cloud | Vulkan, CUDA | Electron | optional, off by default, 15 min ([whisperServer.js](https://github.com/OpenWhispr/openwhispr/blob/main/src/helpers/whisperServer.js)) |
| [WhisperWriter](https://github.com/savbell/whisper-writer) | local faster-whisper, or OpenAI API | CUDA only | Python + Qt | no, loaded at start ([main.py](https://github.com/savbell/whisper-writer/blob/main/src/main.py)) |

## System requirements

- Windows 10 or 11, 64-bit, on a CPU with AVX2 (most CPUs of the last decade).
- The zip needs nothing else. The bare exe needs the [Microsoft Visual C++ Redistributable](https://learn.microsoft.com/cpp/windows/latest-supported-vc-redist) (x64); most PCs already have it.
- A graphics card is optional. With an up-to-date driver that provides Vulkan (NVIDIA, AMD, Intel) the model runs on the card. Without Vulkan, OxiYapper still starts and runs on the processor, only slower.
- A microphone, and disk space and memory for the model you pick (table above).

## FAQ and troubleshooting

**Ctrl+Win does nothing.** Check that the tray icon is there. Another dictation tool on the same keys can take them first; quit it or change the hotkey on the Hotkey page.

**Text does not appear in one program.** Programs running as administrator do not accept input from normal ones; the overlay then says "Admin window: press Ctrl+V" and the text is on the clipboard. For games, remote desktops and some terminals, set Paste mode to Type, for all apps or in a per-app rule.

**It is slow.** Check Model > Speed: "Run the model on" should show your graphics card. If it says the processor, try a compact or small model, and update the graphics driver (it provides Vulkan).

**Wrong words for names and terms.** Add them to Text > Dictionary, or fix them with Text > Replacements.

**The last word is cut.** Audio > Recording > "Don't cut my words": pick Careful.

**Where are my files?** System > History and files shows the folders and opens them. Logs are in `%LOCALAPPDATA%\OxiYapper\data\logs\`.

**How do I remove it?** Turn off "Start at sign-in" (System > General), quit from the tray, then delete the folder you unzipped (in portable mode that holds everything) and `%APPDATA%\OxiYapper` and `%LOCALAPPDATA%\OxiYapper`. If you chose your own history folder or a folder for daily text files, those files stay there until you delete them.

## Gallery

| | |
|---|---|
| ![Model gallery](docs/img/models.png) | ![History](docs/img/history.png) |
| ![Test page](docs/img/test.png) | ![Paste settings](docs/img/paste.png) |
| ![Sound cards](docs/img/audio.png) | ![Settings search](docs/img/search.png) |

## Building from source

See [CONTRIBUTING.md](CONTRIBUTING.md). Report security issues as described in [SECURITY.md](SECURITY.md). Changes per version are in [CHANGELOG.md](CHANGELOG.md).

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT) at your option.

Built with [whisper.cpp](https://github.com/ggml-org/whisper.cpp) and [Slint](https://slint.dev).
