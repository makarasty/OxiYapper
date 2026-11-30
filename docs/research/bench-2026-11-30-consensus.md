# Consensus bench, 2026-11-30 (R6.1, first run)

Numbers only. No phrase text, audio or dictionary words from the owner's recordings are in this file.

## Method

The owner chose "no reference text by hand: engines agree" (2026-11-30). The reference text of a recording is what several engines agree on word by word (ROVER, `oxi_core::rover`): the word lists of the engines (lower case, punctuation removed, yo folded to ye) are aligned one after the other by edit distance, each slot votes, a slot where gaps outnumber the leading word is dropped, a tie goes to the earlier engine in the `--models` order (the bench has no word confidences). A consensus word is **sure** when every engine gave it, **unsure** otherwise; unsure words are counted apart.

Each model is scored (word errors with substitutions, insertions, deletions; errors on words with a Latin letter, the English terms) against the consensus of the **other** models when there are at least 3 others, else against the consensus of **all** models, the scored one included. This run had 3 models, so each reference is the consensus of all 3.

Command (hidden `bench`, release, `--features vulkan`):

`OxiYapper bench <History dir> --history --models <turbo>,<large-v3>,<podlodka> --consensus --no-text --gpu auto --bands 2-5:17,5-15:17,15-60:16 --vram`

Each model is loaded once, runs a warm-up on the first record (not timed), runs all records, is unloaded; then the next. The text goes through the same text pipeline as dictation (no dictionary, no prompt, language auto as the records were made). `--no-text` prints no word of the recordings.

## Selection

History folder of the owner's app, read only, nothing copied. Records with status done and a text, newest first, per length band (upper end excluded): 2-5 s: 17, 5-15 s: 17, 15-60 s: 16. 50 records, 572 s of audio, 50 of 50 readable at 16 kHz, 1579 words in the consensus. Newest first means the records come from the last days of the History, not from all 6 days. The History held 184, 274 and 193 done records in those bands.

## Models

All three files hash-checked by the bench against the registry (name and SHA256) before loading: turbo and large-v3 from the owner's models folder, podlodka v1.2 f16 from the app data models folder. Vulkan, `--gpu auto` chose device 0 (the NVIDIA one) in both runs. Not a quiet box: the desktop used about 2.9 GB of graphics memory before each load.

## Result (run 1; run 2 gave the same error numbers)

| model | WER % | sub/ins/del | Latin errors / Latin words | p50 ms | p95 ms | VRAM over base after load |
|---|---|---|---|---|---|---|
| turbo | 5.00 | 38/13/28 | 2 / 6 | 316 | 872 | 1862 MiB |
| large-v3 | 4.94 | 52/12/14 | 2 / 6 | 1613 | 3683 | 3518 MiB |
| podlodka v1.2 f16 | 4.94 | 52/14/12 | 3 / 6 | 1261 | 3985 | 3608 MiB |

Unsure words: 162 of 1579 (10.3 %). Words all three gave: 1417.

## Run-to-run noise

The whole 50-record run was done twice, the same binary, one after the other.

- Word errors: identical in both runs for every model (WER, sub/ins/del, Latin errors, unsure words). Greedy decoding is deterministic here.
- Time: not stable. p50 / p95 ms, run 1 then run 2: turbo 316 / 872 then 346 / 1771; large-v3 1613 / 3683 then 981 / 3827; podlodka 1261 / 3985 then 974 / 3124. The GPU was shared with the desktop; read the times as within about a factor of 1.6 at p50 and 2 at p95. The ranking turbo (fast) against the two large models holds; large-v3 against podlodka does not.
- Load time (not in the table): turbo 4.2 and 6.5 s, large-v3 13.4 and 10.1 s, podlodka 38.1 and 96.2 s. The files were not in the file cache; this is disk and not the model.
- VRAM after the unload came back to within 0.2 GB of the base each time.

## What the numbers say, and do not

- With 3 models and the scored model inside its own reference, the WER is flattering and the three models cannot be told apart: 4.94 against 5.00 is 1 word of 1579. Do not rank by it.
- "Sure WER" is not a measure here. A sure word is one all 3 gave, including the scored model, so its error on a sure word is zero except for alignment artefacts (0.35 to 0.71 % in the runs). It becomes meaningful with at least 4 models, when the scored one is left out of its reference (R6.3, more engines).
- Latin words: only 6 words with a Latin letter among 1579, so the English-term error cannot be judged from this selection. Take a set that holds English terms (R6.1 asks for Russian with English terms).
- Known limit of the method: an error all engines share is not seen. Two of the three models are large-v3 family (large-v3 and the podlodka fine-tune of it), so they share more errors than three unrelated engines would.
- The delay after key-up, the peak RAM and a turbo q5_0 row are not in this run: no q5_0 file was on disk (nothing downloaded) and the bench does not yet measure key-up delay or process RAM.
