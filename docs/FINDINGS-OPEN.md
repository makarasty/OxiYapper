# Open findings

Defects noticed outside the task at hand, not fixed yet. One line each: where, what is wrong, how it was seen.

- `src/daemon/whisper/tests.rs` ~:1498 `tiny_model_transcribes_jfk_through_the_worker`: fails whenever `OXI_TINY_MODEL` and `OXI_JFK_WAV` are set, because it never sets `Phase::Transcribing`, so the idle phase cancels the job at once (storing `Phase::Transcribing` before the Transcribe command makes it pass). Without the env it skips, so CI never sees it. Seen 2026-11-30 during R6.2.
- A coordinator test leaves `%TEMP%\oxi-dhist-coord-carry-off-<pid>` folders (4 KB each; three found 2026-11-30), against AGENTS rule 10. Not traced to the test yet.
- `history::tests::a_failed_merged_save_keeps_the_carried_part_as_failed`: failed once in a parallel `cargo test -p oxi-yapper` run, passed alone and in the next full run; possible flake. Seen 2026-11-30 during R6.2.
- `crates/oxi-whisper/src/worker.rs` Transcribe frame write: a write to a fully suspended whisper child (frozen by a debugger or a suspend tool) blocks the whisper thread, because a blocked pipe write cannot see a cancel; the load and cancel waits are bounded since 62576fd, this write is not. Seen 2026-11-30 during R6.2 review.
- `earshot` held at 1.2: 2.0 (new, smaller model) scores the 300 Hz test tones as silence, so 6 `audio::pipeline::signals` tests fail. The bump needs voice-like synthetic test signals and `HOLD_FRAMES`/thresholds in `crates/oxi-core/src/audio/trim.rs` re-measured on real speech; Dependabot ignores its major until then. Seen 2026-12-01 during the dependency update.
- `crates/oxi-settings/ui/pages/history.slint`:675 (inside the TextView at :857): Slint 1.19 warns that this element gives a screen reader the same text as its enclosing `accessible-role: text-input` TextView, so the text is read twice; Slint suggests `accessible-role: none` on it. A build warning only. Seen 2026-12-01 during the dependency update.
