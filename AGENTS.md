# Rules for AI agents

1. Read `docs/MAP.md` first; read `docs/SPEC.md` before behaviour changes, and only the ARCHITECTURE section and ROADMAP milestone you touch. SPEC is the owner's decisions and is binding; change it only when the owner says so. Work one ROADMAP milestone at a time and finish its "done when" checks.
2. Where things live:
   - `crates/oxi-core`: pure logic (state machine, config, text, dictionary, IPC types, model registry, audio DSP). No OS calls, no `-sys` crates, `#![forbid(unsafe_code)]`. Put every decision you can here, with tests.
   - `crates/oxi-platform`: OS code behind traits, one module per OS chosen by `cfg`.
   - `crates/oxi-whisper`: whisper-rs and the `vulkan`/`cuda`/`metal` features.
   - `crates/oxi-settings`: Slint UI.
   - `src/`: the binary and daemon wiring.
3. Commands (Windows: set `CARGO_TARGET_DIR=C:\t\oxi` and `LIBCLANG_PATH` first, see CONTRIBUTING):
   - fast loop: `cargo test -p oxi-core`
   - before finishing: run `sh scripts/changed-crates.sh` and the checks it prints (a clippy and test line per touched package), plus `cargo fmt --all --check`. Whole-workspace `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace` only before a merge or release.
   - local test gate is `cargo test` (`cargo-nextest` is not installed here); nextest is CI only.
   - GPU build: `cargo build --release --features vulkan`
4. Never commit owner data or models: no `.wav`, `.bin`, `.gguf`, dictation history, dictionary or replacement files from a real person, no reference phrase text. Bench data stays in the private folder passed as `OXI_BENCH_DIR`. Fixtures are synthetic.
5. No network calls outside the model download, update check and cloud engine modules; a cloud engine calls out only after the person turned it on (SPEC round 6). No telemetry. Dictated text and API keys never go into logs.
6. Every GitHub Action is pinned to a full commit SHA with a version comment; no `pull_request_target`; `permissions: contents: read` unless a job needs more.
7. New dependencies: add the version to `[workspace.dependencies]` in the root `Cargo.toml`; licence must pass `deny.toml`. Dependabot offers updates weekly, a week after their release; `audit.yml` checks the lockfile for advisories every Monday. A version held back gets a row with its removal condition in `docs/research/stack-2026-11.md`, "Holds and decisions".
8. Pedantic clippy is on. Fix the lint; an exception is `#[allow(lint, reason = "...")]`. No `unwrap`, `expect` or `panic!` outside tests: the release build aborts on a panic, so an error is a value. A setting that cannot be read is never replaced by a default that deletes, sends or shows something.
9. UI work obeys `docs/UI-RULES.md`.
10. Tests leave no trace on disk. Every temp folder a test makes is removed when it ends (a guard whose `Drop` deletes it, not a cleanup at the next start). Never create a file at a real model or recording size (`set_len` allocates real disk on NTFS): inject the size, or keep fakes to a few KB. In November 2026 leaked test folders with 2.9 GB fake models filled drive C with 357 GB.
11. Clean up after the task, not later. One build cache only: `C:\t\oxi` (no second target dir, no target dir in a worktree; a worktree build sets the same `CARGO_TARGET_DIR`). Scratch copies of the exe, portable data folders, bench outputs, decoded or converted audio and downloaded test models go in one scratch folder you delete before you report. The report names every path you created outside the repo and says it is gone, plus the current size of `C:\t\oxi`.