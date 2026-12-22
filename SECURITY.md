# Security

## Supported versions

Only the newest build on [Releases](https://github.com/makarasty/OxiYapper/releases) gets fixes. There is no stable release yet, so that is the current pre-release. Fixes are not backported.

## Reporting a vulnerability

Use GitHub private vulnerability reporting: the "Report a vulnerability" button on the repository's Security tab. Do not put the details in a public issue. If the button is not there, open an issue that only asks for a private way to reach the maintainer.

## What the app does with your data

**Network.** Only the background app goes online, and only over HTTPS to a fixed list of Hugging Face and GitHub hosts, redirects included (`src/net/mod.rs`):

- downloading a model you pick, from a pinned Hugging Face commit, checked by SHA256;
- checking GitHub for a new version once a day, and downloading it.

The requests carry only the user agent `OxiYapper/<version>`. Audio and text are not sent anywhere. There is no telemetry and no crash upload.

**Updates** install by themselves unless you switch that off (System > Updates). The new exe is checked against the `SHA256SUMS` of the same release. This catches a damaged download, not a tampered release: the binaries are not code-signed, so you trust the GitHub repository. Each release file has a build provenance attestation you can check with `gh attestation verify <file> --repo makarasty/OxiYapper`.

**Files.** Settings are in `%APPDATA%\OxiYapper\`; models, history, usage counts and logs are in `%LOCALAPPDATA%\OxiYapper\`. A portable copy keeps them all in `data\` beside the exe. Nothing is encrypted. History (audio and text) is on by default, limited to 30 days and 2 GB, and can be turned off; you can move it to another folder, and write dictations to daily text files. Logs hold no dictated text unless you turn on "Log dictated text".

**Keyboard and clipboard.** A low-level keyboard hook watches for the hotkey. Keys are passed to the settings window only while you are setting a new hotkey there. Dictated text goes through the clipboard: it is kept out of the cloud clipboard, and stays in Windows clipboard history (Win+V) unless you turn that off.

**Trust boundaries.** The daemon and the settings window talk over a named pipe that only your Windows account can open; remote clients are refused. A program already running as you can reach that pipe and read your files, and the app does not defend against it. A custom model file you point the app at is loaded without a hash check, so use files you trust. Audio files you transcribe are decoded in a separate process.
