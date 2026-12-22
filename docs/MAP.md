# Docs map

One line per doc: when to read it.

- `README.md`: what the app does, how to install and use it, the measured numbers.
- `CONTRIBUTING.md`: before building, testing or committing; build prerequisites, the Windows target-dir rule, test commands, commit format.
- `AGENTS.md`: the rules for AI agents working in this repository.
- `CHANGELOG.md`: what changed in each version.
- `SECURITY.md`: when you find or are told about a vulnerability; what the app does with data and whom it trusts.
- `docs/SPEC.md`: before any change that touches behaviour; the owner's decisions, binding, wins every conflict. OPEN items are not decided yet.
- `docs/ARCHITECTURE.md`: before adding a crate, thread, IPC message, file on disk or pipeline step; section 13 for tests, section 14 for the CI gates.
- `docs/ROADMAP.md`: before starting work, to find the current milestone and its "done when" checks.
- `docs/UI-RULES.md`: before any UI change; the owner's permanent interface rules.
- `docs/DESIGN-SYSTEM.md`: before touching `crates/oxi-settings/ui` or the overlay's look; tokens, components and numbered checks.
- `docs/HISTORY-FORMAT.md`: before changing what a saved recording holds, or reading the history from another tool.
- `docs/RELEASING.md`: before a release, or a change to the release workflows or the update checker (asset names and tags are a contract).
- `docs/SECRETS.md`: before touching a workflow, signing or anything that needs a token.
- `docs/FINDINGS-OPEN.md`: known defects not fixed yet; add to it what you notice and do not fix.
- `docs/research/stack-2026-11.md`: before adding or bumping a dependency; why each crate was picked, its known traps, dated version holds.
- `docs/research/bench-2026-11.md`: for the Vulkan against CUDA, audio default and reference phrase numbers (M5).
- `docs/research/bench-2026-11-30-consensus.md`: the first consensus bench of the Whisper models; its reference was replaced by the next file.
- `docs/research/bench-2026-12-10-quality.md`: before changing the default or recommended model, or combining engines.
- `docs/research/bench-2026-12-10-footprint.md`: before changing memory use or load time; how to run `scripts/bench-footprint.ps1`.
- `docs/research/bench-2026-12-10-streaming.md`: before touching "Transcribe while I speak" or the earshot voice gate.
- `crates/oxi-settings/ui/icons/SOURCE.md`: before adding or changing an icon.
