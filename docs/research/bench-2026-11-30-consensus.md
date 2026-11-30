# Consensus bench, 2026-11-30 (R6.1, first run)

Numbers only. No phrase text, audio or dictionary words from the owner's recordings are in this file.

This file replaces the first version of the same day, whose table was biased by the order of `--models` (see "What changed").

## Method

The owner chose "no reference text by hand: engines agree" (2026-11-30). The reference text of a recording is what several engines agree on word by word (ROVER, `oxi_core::rover`):

- The word lists of the engines (lower case, punctuation removed, yo folded to ye) are aligned one after the other by edit distance, each slot votes. A slot where gaps outnumber its leading word is dropped.
- A word with a strict majority of the engines (more than half) is a reference word and is scored. A slot without one (a 1/1/1 split with 3 engines) is **unsure**: it is counted (column "unsure words") and left out of the word error rate for every model. A tie there is settled by whisper's lowest token probability of the word, else by engine order, but only to have a word to align on: no model is scored on it, so no model wins it by its place in the list.
- The models join the alignment in the order of their file names, not of `--models`, so the command-line order changes no number (checked below).
- Each model is scored (substitutions, insertions, deletions; errors on words with a Latin letter, the English terms) against the consensus of the **other** models when there are at least 3 others, else against the consensus of **all** models, the scored one included. This run had 3 models, so each reference is the consensus of all 3.

Command (hidden `bench`, release, `--features vulkan`):

`OxiYapper bench <History dir> --history --models <turbo>,<large-v3>,<podlodka> --consensus --no-text --gpu auto --bands 2-5:17,5-15:17,15-60:16 --vram`

Each model is loaded once, runs a warm-up on the first record (not timed), runs all records, is unloaded; then the next. The text goes through the same text pipeline as dictation (no dictionary, no prompt, language auto as the records were made). `--no-text` prints no word of the recordings.

## Selection

History folder of the owner's app, read only, nothing copied. Records with status done and a text, newest first, per length band (upper end excluded): 2-5 s: 17, 5-15 s: 17, 15-60 s: 16. 50 records, 572 s of audio, 50 of 50 readable at 16 kHz. Newest first means the records come from the last days of the History, not from all 6 days. The History held 184, 274 and 193 done records in those bands.

## Models

All three files hash-checked by the bench against the registry (name and SHA256) before loading: turbo and large-v3 from the owner's models folder, podlodka v1.2 f16 from the app data models folder. Vulkan, `--gpu auto` chose device 0 (the NVIDIA one) in every run. Not a quiet box: the desktop used about 2.7 GB of graphics memory before each load.

## Result

| model | scored words | WER % | sub/ins/del | Latin errors / Latin words | p50 ms | p95 ms | VRAM over base after load |
|---|---|---|---|---|---|---|---|
| turbo | 1543 | 4.60 | 38/13/20 | 0 / 4 | 273 | 717 | 1829 MiB |
| large-v3 | 1543 | 3.24 | 33/12/5 | 2 / 4 | 777 | 2074 | 3501 MiB |
| podlodka v1.2 f16 | 1543 | 2.92 | 26/13/6 | 1 / 4 | 721 | 2556 | 3499 MiB |

Unsure words (no strict majority): 32 of 1575 reference words (2.0 %), the same for every model. Times are of the first of three runs.

## Run-to-run noise and order

Three full 50-record runs of the final binary: two with the models in the order turbo, large-v3, podlodka, one reversed (podlodka, large-v3, turbo).

- Word errors: **identical in all three runs** for every model (WER, sub/ins/del, Latin errors, scored and unsure words). Greedy decoding is deterministic here, and reversing the model list changes nothing.
- Times are not stable (the GPU is shared with the desktop). p50 / p95 ms over the three runs: turbo 273-300 / 617-717; large-v3 739-813 / 2074-2482; podlodka 721-755 / 2535-3034. The gap between turbo and the two large models is far outside this; large-v3 against podlodka is inside it.
- Load times with a warm file cache: turbo 1.0-1.6 s, large-v3 1.9-2.1 s, podlodka 2.0-4.3 s. (The first version of this file had 4-96 s from a cold cache.)
- VRAM after the unload came back to within 0.1 GB of the base each time.

## What changed since the first version of this file

The first version scored 5.00 / 4.94 / 4.94 % (turbo / large-v3 / podlodka) and said the models could not be told apart. That table was wrong in a systematic way: a tied slot went to the model listed first (turbo) and was scored for it, so turbo was favoured by its place in the list (38 substitutions against 52 for the others). Slots without a strict majority are now scored for nobody. The alignment order is now fixed by file name; in a first fixed-order attempt reversing the list moved the WER by up to 0.26 points (the progressive alignment depends on the order), which is why the order is now sorted.

## What the numbers say, and do not

- The ranking podlodka (2.92) < large-v3 (3.24) < turbo (4.60) holds in every run and under list reversal. The differences are 5 words (podlodka against large-v3) and 21 words (large-v3 against turbo) of 1543. No significance test was run; 5 words is small, 21 is larger, and 50 records is a small sample.
- Turbo makes 20 deletions against 5 and 6: it drops words the two large models agree on. Its substitutions are also the most.
- The reference is the consensus of 3 models including the scored one, and two of the three are large-v3 and its fine-tune, which agree with each other more than with turbo. Where the two agree they are the majority and turbo is the one outvoted. So turbo is penalised more than an unrelated reference would penalise it, and podlodka against large-v3 is not a fair contest. Do not read these numbers as an accuracy ranking; read them as how far each model is from the majority of this set.
- Latin words: only 4 reference words with a Latin letter among 1543, so the English-term error cannot be judged from this selection. Take a set that holds English terms (R6.1 asks for Russian with English terms).
- Known limit of the method: an error all engines share is not seen.
- Not in this run: turbo q5_0 (no file on disk, nothing downloaded), delay after key-up, peak RAM. The bench does not measure the last two yet. A fair reference needs at least 4 models, so that the scored one is left out of its own reference, and ideally an engine outside the whisper large-v3 family (R6.3).
