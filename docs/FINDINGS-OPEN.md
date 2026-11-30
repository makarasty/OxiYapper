# Open findings

Defects noticed outside the task at hand, not fixed yet. One line each: where, what is wrong, how it was seen.

- `src/daemon/whisper/tests.rs` ~:1498 `tiny_model_transcribes_jfk_through_the_worker`: fails whenever `OXI_TINY_MODEL` and `OXI_JFK_WAV` are set, because it never sets `Phase::Transcribing`, so the idle phase cancels the job at once (storing `Phase::Transcribing` before the Transcribe command makes it pass). Without the env it skips, so CI never sees it. Seen 2026-11-30 during R6.2.
- `history::tests::a_failed_merged_save_keeps_the_carried_part_as_failed`: failed once in a parallel `cargo test -p oxi-yapper` run, passed alone and in the next full run; possible flake. Seen 2026-11-30 during R6.2.
- `crates/oxi-whisper/src/worker.rs` Transcribe frame write: a write to a fully suspended whisper child (frozen by a debugger or a suspend tool) blocks the whisper thread, because a blocked pipe write cannot see a cancel; the load and cancel waits are bounded since 62576fd, this write is not. Seen 2026-11-30 during R6.2 review.
- CI `build-cuda` red since about 2026-11-20: `nvcc` `cudafe++` crashes (0xC0000005) with MSVC 14.52 on the windows-latest VS 18 image, CUDA 13.3.1. Outside `ci-ok`. Being fixed on branch `ci/cuda-msvc` (2026-11-30).
