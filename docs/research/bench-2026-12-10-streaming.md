# Streaming bench and earshot 2.0, 2026-12-10 (ROADMAP R7.3)

Numbers only. No phrase text, audio or dictionary words from the owner's recordings are in this file.

## Question

Can whisper decode a dictation in pieces while it is spoken (cut at pauses found by the voice gate, each piece prompted with the text of the earlier ones), so that key-up waits only for the last piece, without more word errors than decoding the whole clip at key-up?

## Method

Hidden bench, `--consensus --pipeline --stream`: each History record goes through the capture pipeline in 20 ms windows as a dictation does (trim and normalise on, denoise off), so the cuts are the daemon's own (`oxi_core::audio::pieces`). Each model decodes the whole clip (`whole`) and, per piece rule `pause:min` (ms), the pieces in order, each prompted with `dictionary::piece_prompt` (no dictionary in the bench, so only the text of the earlier pieces), then the tail; the transcripts are joined and the text pipeline runs once. Greedy decoding, language auto as the records were made.

- **WER (all)**: against the ROVER consensus of the three models' whole-clip runs (the method of `bench-2026-11-30-consensus.md`); the scored model's own whole run votes, which favours `whole` a little.
- **WER (others)**: against the consensus of the other two models' whole-clip runs only (a word counts only where both agree), so `whole` and the streamed runs of a model meet the same judge.
- **words changed vs whole**: word edit distance between the streamed text and the same model's whole-clip text.
- **key-up delay**: whole: the decode time of the clip. Streamed: pieces start when the pipeline hands them out (input time) and run one at a time; the delay is how long after the end of the input the last piece is done, plus the decode of the tail.

Reference models changed against 2026-11-30: large-v3 is not in the app's model folders now, so the three are turbo, podlodka v1.2 f16 and tiny. Tiny is far weaker, so "WER (others)" of turbo and podlodka is mostly the agreement of the other large model with tiny (about 930 scored words of about 1540). A large-v3 file exists in another program's cache on this machine; it was not used (not one of the files this task may read).

Command (release-speed `--profile profiling --features vulkan` build, run from a scratch copy):

`OxiYapper bench <History> --history --models <turbo>,<podlodka>,<tiny> --consensus --pipeline --stream 500:3000,800:3000,800:6000,1200:6000,1200:10000 --no-text --gpu auto --bands 2-5:17,5-15:17,15-60:16`

Selection: 50 records, 572 434 ms of audio, newest first per band (as 2026-11-30, but the History has grown, so it is not the same 50). `--gpu auto` chose Vulkan0 (RTX 4070 SUPER) each time.

Machine load: not quiet. Other sessions built and used the GPU: before run 1 the GPU had 4517 MiB in use and 59 % load, free RAM 4.3 GB; before run 2 4506 MiB, 31 %, free RAM 14.4 GB; after run 2 3711 MiB, 83 %. Times are therefore noisy; word errors are not (below).

## Result

Run 1 and run 2 gave **identical word numbers** in every cell (WER, sub/ins/del, scored words, words changed, pieces). Times are run 2 (run 1 in brackets where it differs much).

| model | variant | WER % (all) | s/i/d | WER % (others) | s/i/d | words changed vs whole | pieces | key-up p50 ms | key-up p95 ms |
|---|---|---|---|---|---|---|---|---|---|
| turbo | whole | 1.75 | 16/0/10 | 3.21 | 17/1/12 | 0 | 0 | 386 (511) | 1069 (1643) |
| turbo | 500:3000 | 2.90 | 31/4/8 | 3.53 | 21/2/10 | 34 | 22 | 296 | 728 |
| turbo | 800:3000 | 2.02 | 17/3/10 | 3.31 | 17/2/12 | 8 | 5 | 355 | 1069 |
| turbo | 800:6000 | 1.95 | 17/2/10 | 3.31 | 17/2/12 | 7 | 4 | 355 | 1069 |
| turbo | 1200:6000 | 1.82 | 16/1/10 | 3.31 | 17/2/12 | 1 | 2 | 378 | 1069 |
| turbo | 1200:10000 | 1.82 | 16/1/10 | 3.31 | 17/2/12 | 1 | 1 | 386 | 1069 |
| podlodka | whole | 1.68 | 14/8/3 | 2.92 | 15/8/4 | 0 | 0 | 983 (1262) | 4195 (14345) |
| podlodka | 500:3000 | 2.70 | 23/11/6 | 3.67 | 20/8/6 | 34 | 22 | 775 | 3801 |
| podlodka | 800:3000 | 2.29 | 17/10/7 | 3.67 | 18/10/6 | 12 | 5 | 932 | 4195 |
| podlodka | 800:6000 | 2.29 | 17/10/7 | 3.67 | 18/10/6 | 12 | 4 | 978 | 4195 |
| podlodka | 1200:6000 | 1.82 | 14/9/4 | 3.13 | 15/9/5 | 2 | 2 | 979 | 4195 |
| podlodka | 1200:10000 | 1.82 | 14/9/4 | 3.13 | 15/9/5 | 2 | 1 | 983 | 4195 |
| tiny | whole | 39.76 | 454/57/79 | 40.94 | 454/57/79 | 0 | 0 | 260 | 2467 |
| tiny | 500:3000 | 41.44 | 466/72/77 | 42.40 | 463/71/77 | 245 | 22 | 141 | 571 |
| tiny | 800:3000 | 39.62 | 450/59/79 | 40.74 | 450/58/79 | 23 | 5 | 220 | 2467 |
| tiny | 800:6000 | 39.42 | 450/57/78 | 40.60 | 450/57/78 | 20 | 4 | 220 | 2467 |
| tiny | 1200:6000 | 39.76 | 454/57/79 | 40.94 | 454/57/79 | 1 | 2 | 271 | 2467 |
| tiny | 1200:10000 | 39.76 | 454/57/79 | 40.94 | 454/57/79 | 0 | 1 | 260 | 2467 |

Scored words: (all) about 1540 per model, (others) 936 for turbo, 926 for podlodka, 1441 for tiny.

## What the numbers say

- **Streaming is worse for turbo and podlodka at every rule that cuts anything**, by both judges. The curve: the shorter the pause, the more pieces and the more changed words (500 ms: 22 pieces, 34 words changed for both large models; 800 ms: 4-5 pieces, 7-12 words; 1200 ms: 1-2 pieces, 1-2 words). Even the mildest rule costs turbo one word and podlodka two against the other models. Decoding is deterministic, so this is not noise.
- **The delay gain on this set is small**, because the owner's dictations rarely pause: at 800 ms only 4-5 of the 50 records were cut at all, so the p95 does not move; only 500 ms moves it (turbo 1069 -> 728 ms, podlodka 4195 -> 3801 ms), at 34 changed words.
- So the daemon side is built behind "Transcribe while I speak" (Model > Speed) and is **off by default**; its piece rule is the least harmful one, 1200 ms pause after at least 6 s (`PieceRule::DEFAULT`). It does not yet free the delay budget for podlodka: that needs a piece rule that does not change words (open: try no prompt carry, a language fixed from the first piece, or cutting only at longer pauses of longer recordings, and a set with more long dictations).
- Tiny gains from 800:6000 (20 words changed, WER 39.76 -> 39.42); it is not a model anyone dictates with.
- Podlodka's p95 of 14.3 s in run 1 against 4.2 s in run 2 (same words) is the shared GPU, not the model.

## earshot 2.0 and the trim

earshot 2.0 scores a bare 300 Hz tone as silence, so the gate tests use a made-up voice (`oxi_core::audio::synthetic_voice`: a glottal pulse train through moving vowel formants, computed, no recording).

`HOLD_FRAMES` and the thresholds were re-measured on real speech by scoring all 743 recordings of the owner's History (8951 s) with earshot 1.2.2 and 2.0.0 side by side (a throwaway test, not committed; read only, numbers only). Voiced runs are frames at or over the threshold; "end v2-v1" is, for each 1.2 run, the frame distance to the nearest 2.0 run end within 40 frames.

| threshold | runs 1.2 / 2.0 | voiced s 1.2 / 2.0 | trimmed s 1.2 / 2.0 | no voice at all 1.2 / 2.0 | run end v2-v1 frames p10 / p25 / p50 / p75 / p90 | run start v2-v1 p10 / p50 / p90 |
|---|---|---|---|---|---|---|
| 0.35 (High) | 2904 / 4751 | 8530 / 8428 | 0.3 / 3.4 | 0 / 0 | -7 / -4 / -1 / 0 / 3 | -3 / 0 / 2 |
| 0.5 (Normal) | 4866 / 5960 | 8196 / 8163 | 7.1 / 14.4 | 0 / 0 | -5 / -2 / -1 / 1 / 3 | -3 / 0 / 2 |
| 0.65 (Low) | 9042 / 7879 | 7780 / 7898 | 55.8 / 35.6 | 0 / 0 | -12 / -2 / 0 / 2 / 17 | -16 / 0 / 11 |

- The voiced time of 2.0 is 99-102 % of 1.2's at each threshold, so the thresholds stay (0.65 / 0.5 / 0.35).
- At 0.5 the 2.0 run ends sit a median 1 frame (16 ms) earlier and its starts in the same place, so the hold 1.2 needed (6 frames) is 5 for 2.0. 2.0 splits speech into more runs at 0.5 (5960 against 4866), which costs at most about 1 % of the counted speech.
- The stored History recordings were already trimmed when saved, so a second trim cuts little: 7.1 s (1.2) and 14.4 s (2.0) of 8951 s at Normal; on the 50 bench records the 2.0 pipeline cut 1642 ms of 572 434 ms and found "nothing heard" in none.
- Word errors with the 2.0 trim (the `whole` rows above) against the stored clip without any trim, run the same day on the same 50 records (`--consensus` without `--pipeline`): turbo 1.75 % (16/0/10) against 1.74 % (14/1/11), podlodka 1.68 % (14/8/3) against 1.68 % (12/9/4), tiny 39.76 against 40.47 %. The two runs have different references (each is the consensus of its own three runs: 1490 scored words without trim), so this says "no visible change", not a ranking. A run with the earshot 1.2 trim was not made: it needs a second GPU build of the app, and the gate-only comparison above is what stands for it: 2.0 trims 7 s more of 8951 s than 1.2 at Normal and finds voice in every recording, as 1.2 does.
