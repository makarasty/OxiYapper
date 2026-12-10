# Open findings

Defects noticed outside the task at hand, not fixed yet. One line each: where, what is wrong, how it was seen.

- `earshot` held at 1.2: 2.0 (new, smaller model) scores the 300 Hz test tones as silence, so 6 `audio::pipeline::signals` tests fail. The bump needs voice-like synthetic test signals and `HOLD_FRAMES`/thresholds in `crates/oxi-core/src/audio/trim.rs` re-measured on real speech; Dependabot ignores its major until then. Seen 2026-12-01 during the dependency update.
- `crates/oxi-settings/ui/pages/history.slint`:675 (inside the TextView at :857): Slint 1.19 warns that the "Always replace with" TextField exposes text to a screen reader under the enclosing `accessible-role: text-input` TextView. Slint suggests `accessible-role: none` on it, but that would hide the replacement field itself from a screen reader (it holds the replacement words, not the transcript, so nothing is read twice). A build warning only. Checked 2026-12-10 against `i-slint-compiler` 1.19.1 `passes/check_nested_text_inputs.rs`: the lint looks at roles, never at the text. Closing it means moving the floating bar out of the TextView's accessible element, which needs a screen reader to verify; not done.
- `crates/oxi-settings/ui/pages/history.slint` ~:380 carries a `shortcut:` comment in `track()`; it is a note about a known limit, not a why. Found 2026-12-10, not touched.
