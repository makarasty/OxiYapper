# Quality bench with an independent reference, 2026-12-10 (R7.5)

Numbers only. No phrase text, audio, id list or dictionary word from the owner's recordings is in this file. The transcripts and logs stay in the private bench folder (`OXI_BENCH_DIR`, `gold-2026-12-10`).

The 2026-11-30 bench (`bench-2026-11-30-consensus.md`) scored each whisper model against the majority of three whisper-family models, the scored one included. This file replaces that reference with the consensus of engines that are not the scored model, ideally not whisper at all, and ranks the models on it.

## Method

- Selection (`scripts/gold-select.py`, read only): the method of the 2026-11-30 bench, records with status done, a text and a wav, newest first per length band, 2-5 s: 17, 5-15 s: 17, 15-60 s: 16 (50 records); then, because that set held only 4 reference words with a Latin letter, 34 more records of 2-60 s, newest first, that hold at least two words with a Latin letter in their stored text, until the whole set holds 130 such words in the stored text. The stored text only steers the choice; it is never a reference. Result: 84 records, 1270 s of audio, all readable at 16 kHz. The ids are fixed in a list in the private folder and every run reads them with `--ids`, so reruns use the same set. The records are from 5 days (2026-11-13 to 2026-11-16 and 2026-11-30): the newest days have few finished records.
- Cloud transcripts (`scripts/cloud-ref.py`, Python stdlib, run with `python -I`): each recording is sent to each provider once, the text is cached in a file per record and engine, a rerun sends nothing. It is a developer script outside the app: AGENTS rule 5 limits the app's network calls, this script is run by hand with the owner's permission to upload these recordings for the benchmark (SPEC round 6, owner 2026-12-10). No paid feature is switched on, the Deepgram request carries `mip_opt_out=true` (no training on the audio), no key terms or vocabulary are given to any engine.
- Scoring (`OxiYapper bench`, hidden): the ROVER consensus of `oxi_core::rover` as in the 2026-11-30 file (words lower case, punctuation removed, yo folded; a word with a strict majority of the voters is scored; a slot without one is unsure and counted apart; the scorer ignores punctuation and case). New options of this run: `--ids <file>` (the fixed record set), `--engine-texts <dir>` (adds every `<id>.<engine>.txt` found there as an engine of the alignment), `--ref a,b,c` (the engines whose consensus is the reference of every other engine; an engine that is in the list is scored against the others of it), `--combos a+b,...` (a virtual engine that is the ROVER of the named engines, scored like any other, never a voter; the bench refuses a member that is a `--ref` voter, fewer than two or repeated `--ref` names, `--ids` without `--consensus`, and an `--engine-texts` engine named like a model).
- Local models are loaded once per run, one after the other, greedy decoding, language auto, no dictionary and no prompt, the text pipeline of dictation, a warm-up on the first record that is not timed. Each model file is hash-checked against the registry by the bench before it loads. Vulkan, `--gpu auto`, the NVIDIA device, flash attention as the app loads it.
- The local engines marked "ONNX" (GigaAM, Parakeet) were run by another agent outside this bench; only their transcripts are read here (`local-*` files). Their times are that agent's figures on the same GPU through ONNX Runtime CUDA, not the app's runtime.

## Engines

| engine | what it is | date |
|---|---|---|
| turbo f16, turbo q5_0 | whisper large-v3-turbo, `ggml-large-v3-turbo.bin` and `-q5_0.bin` (registry pins, whisper.cpp) | local files |
| large-v3 | `ggml-large-v3.bin` (registry pin) | local file |
| podlodka f16, q8_0 | `ggml-large-v3-russian-ties-podlodka-v1.2` f16 and q8_0 (registry pins) | local files |
| tiny | `ggml-tiny.bin` | local file |
| assemblyai | model `assemblyai-stt-3-7`, language code ru, disfluencies off, `/v2/transcript` | 2026-12-10 |
| deepgram | Nova-3, `language=ru`, smart format, punctuation, `mip_opt_out` | 2026-12-10 |
| deepgram-multi | Nova-3, `language=multi` (code switching), the same options | 2026-12-10 |
| groq | `whisper-large-v3` on Groq, temperature 0, language detected, no prompt | 2026-12-10 |
| gigaam-v4, gigaam-v4-e2e, gigaam-multilingual-v2, gigaam-multilingual-v2-e2e, parakeet-tdt-v3 | local ONNX engines, transcripts from another agent | 2026-12-10 |

Why two Deepgram rows: in a first test on 3 short clips `language=multi` called two of them another language and returned a text of a different script or nothing, while `language=ru` returned the word count the History had. So `deepgram` (ru) is the Deepgram voter, `deepgram-multi` is scored but never votes.

Gemini (`gemini-3.5-transcribe`) is not in this run: the key in the private file is refused by Google on every request (HTTP 401, "the bound service account is deleted or disabled"), so there are no Gemini texts and the planned fourth cloud voter is missing. `scripts/cloud-ref.py` has the request written from the docs and untested; with a new key it fills the missing files and the tables are one rerun away. Groq's per-minute limit stopped the first pass after 20 records (the script took that 429 for a daily quota; its test is narrower now) and a rerun fetched the other 64; every engine above has 84 of 84 records.

## The references

- **A** (cloud): the consensus of assemblyai, deepgram and groq. Each local model is scored against all three; each of the three is scored against the other two, which is a weak reference (two voters, so every slot they split is unsure: 11-12 % unsure words in their rows against 2.7 % in the others; their WER is over fewer words and not comparable with the other rows). Groq is whisper large-v3, so reference A shares large-v3's errors, which favours large-v3 and the combinations that contain it.
- **N** (no whisper in the vote): the consensus of assemblyai, deepgram and local parakeet-tdt-v3. A local engine is the third voter because Gemini is missing. Nothing in this reference is a whisper model.
- **B** (leave one out, 14 voters): every engine, local and cloud, scored against the consensus of all the others. It is the least biased towards any one family but it counts weak voters (tiny, deepgram-multi) and the 15 engines are not independent (6 are whisper-family).

The run-to-run check: each reference was run twice with the same command, and the word errors (scored and unsure words, WER, sub/ins/del, Latin errors) were A: identical, B: identical, N: identical between the two runs for every engine (greedy decoding is deterministic here). Times are the median over the six runs, with the range of the p50. The GPU was shared with other agents' benchmarks during all runs (the desktop and other jobs used 2.2-6.9 GB of graphics memory before each load), so the times are indicative only; the same model's p50 moved by up to a factor of 2 between runs.

Commands (Windows, `OxiYapper.exe` is a `--profile profiling --features vulkan` build):

```
OxiYapper bench <History dir> --history --models <6 model files> --consensus --no-text --gpu auto --vram --ids <ids.txt> --engine-texts <engines dir>  [reference options]
  B: (none)
  A: --ref assemblyai,deepgram,groq --combos <the combinations of table C>
  N: --ref assemblyai,deepgram,local-parakeet-tdt-v3 --combos <the combinations of table C without parakeet>
```

## Table A: reference = the cloud consensus

reference of each engine: ROVER of assemblyai, deepgram, groq (the scored one left out)

| engine | scored words | WER % | sub/ins/del | Latin errors / Latin words | unsure words | decode p50 / p95 ms | VRAM over base |
|---|---|---|---|---|---|---|---|
| turbo f16 | 3345 | 5.35 | 110/20/49 | 9 / 102 | 94 (2.7 %) | 406 / 1016 (p50 range 396-682) | 1816 MiB |
| turbo q5_0 | 3345 | 5.35 | 108/17/54 | 8 / 102 | 94 (2.7 %) | 384 / 897 (p50 range 361-600) | 809 MiB |
| large-v3 | 3345 | 5.11 | 95/27/49 | 10 / 102 | 94 (2.7 %) | 1294 / 3592 (p50 range 1150-1632) | 3514 MiB |
| podlodka f16 | 3345 | 5.23 | 111/28/36 | 15 / 102 | 94 (2.7 %) | 1304 / 3704 (p50 range 1246-1389) | 3487 MiB |
| podlodka q8_0 | 3345 | 5.26 | 112/28/36 | 15 / 102 | 94 (2.7 %) | 1090 / 3184 (p50 range 1059-1149) | 2128 MiB |
| tiny | 3345 | 40.72 | 1015/173/174 | 82 / 102 | 94 (2.7 %) | 214 / 663 (p50 range 198-253) | 216 MiB |
| assemblyai | 3074 | 3.19 | 70/19/9 | 10 / 60 | 419 (12.0 %) | - | - |
| deepgram | 3144 | 5.41 | 102/21/47 | 36 / 87 | 364 (10.4 %) | - | - |
| deepgram-multi | 3345 | 11.15 | 250/49/74 | 24 / 102 | 94 (2.7 %) | - | - |
| groq | 3122 | 4.61 | 83/17/44 | 10 / 59 | 386 (11.0 %) | - | - |
| gigaam-multilingual-v2 | 3345 | 6.13 | 143/22/40 | 40 / 102 | 94 (2.7 %) | 329 / 1360 (ONNX, not the app's runtime) | - |
| gigaam-multilingual-v2-e2e | 3345 | 5.71 | 134/19/38 | 33 / 102 | 94 (2.7 %) | 214 / 891 (ONNX, not the app's runtime) | - |
| gigaam-v4 | 3345 | 6.64 | 133/23/66 | 39 / 102 | 94 (2.7 %) | 113 / 547 (ONNX, not the app's runtime) | - |
| gigaam-v4-e2e | 3345 | 6.16 | 131/21/54 | 40 / 102 | 94 (2.7 %) | 231 / 1072 (ONNX, not the app's runtime) | - |
| parakeet-tdt-v3 | 3345 | 6.94 | 158/37/37 | 34 / 102 | 94 (2.7 %) | 1281 / 3786 (ONNX, not the app's runtime) | - |

## Table N: reference with no whisper voter

reference of each engine: ROVER of assemblyai, deepgram, local-parakeet-tdt-v3 (the scored one left out)

| engine | scored words | WER % | sub/ins/del | Latin errors / Latin words | unsure words | decode p50 / p95 ms | VRAM over base |
|---|---|---|---|---|---|---|---|
| turbo f16 | 3335 | 6.24 | 122/27/59 | 13 / 85 | 112 (3.2 %) | 406 / 1016 (p50 range 396-682) | 1817 MiB |
| turbo q5_0 | 3335 | 6.33 | 123/24/64 | 12 / 85 | 112 (3.2 %) | 384 / 897 (p50 range 361-600) | 808 MiB |
| large-v3 | 3335 | 6.93 | 135/34/62 | 13 / 85 | 112 (3.2 %) | 1294 / 3592 (p50 range 1150-1632) | 3500 MiB |
| podlodka f16 | 3335 | 5.85 | 124/29/42 | 12 / 85 | 112 (3.2 %) | 1304 / 3704 (p50 range 1246-1389) | 3491 MiB |
| podlodka q8_0 | 3335 | 5.94 | 125/30/43 | 12 / 85 | 112 (3.2 %) | 1090 / 3184 (p50 range 1059-1149) | 2128 MiB |
| tiny | 3335 | 40.60 | 1013/171/170 | 70 / 85 | 112 (3.2 %) | 214 / 663 (p50 range 198-253) | 215 MiB |
| assemblyai | 3107 | 4.02 | 82/23/20 | 9 / 55 | 404 (11.5 %) | - | - |
| deepgram | 3123 | 4.23 | 82/16/34 | 19 / 66 | 406 (11.5 %) | - | - |
| deepgram-multi | 3335 | 11.39 | 251/54/75 | 20 / 85 | 112 (3.2 %) | - | - |
| groq | 3335 | 6.81 | 137/30/60 | 15 / 85 | 112 (3.2 %) | - | - |
| gigaam-multilingual-v2 | 3335 | 6.39 | 149/22/42 | 30 / 85 | 112 (3.2 %) | 329 / 1360 (ONNX, not the app's runtime) | - |
| gigaam-multilingual-v2-e2e | 3335 | 5.88 | 134/21/41 | 24 / 85 | 112 (3.2 %) | 214 / 891 (ONNX, not the app's runtime) | - |
| gigaam-v4 | 3335 | 6.66 | 132/25/65 | 30 / 85 | 112 (3.2 %) | 113 / 547 (ONNX, not the app's runtime) | - |
| gigaam-v4-e2e | 3335 | 6.45 | 140/21/54 | 30 / 85 | 112 (3.2 %) | 231 / 1072 (ONNX, not the app's runtime) | - |
| parakeet-tdt-v3 | 3122 | 4.55 | 90/26/26 | 13 / 59 | 386 (11.0 %) | 1281 / 3786 (ONNX, not the app's runtime) | - |

## Table B: leave one out over all engines

reference of each model: ROVER of the other 14 models

| engine | scored words | WER % | sub/ins/del | Latin errors / Latin words | unsure words | decode p50 / p95 ms | VRAM over base |
|---|---|---|---|---|---|---|---|
| turbo f16 | 3267 | 3.95 | 67/25/37 | 6 / 87 | 155 (4.5 %) | 406 / 1016 (p50 range 396-682) | 1817 MiB |
| turbo q5_0 | 3267 | 4.04 | 70/19/43 | 6 / 87 | 157 (4.6 %) | 384 / 897 (p50 range 361-600) | 809 MiB |
| large-v3 | 3260 | 4.57 | 73/32/44 | 10 / 86 | 161 (4.7 %) | 1294 / 3592 (p50 range 1150-1632) | 3509 MiB |
| podlodka f16 | 3257 | 3.81 | 68/29/27 | 3 / 86 | 160 (4.7 %) | 1304 / 3704 (p50 range 1246-1389) | 3491 MiB |
| podlodka q8_0 | 3256 | 3.84 | 68/29/28 | 3 / 86 | 161 (4.7 %) | 1090 / 3184 (p50 range 1059-1149) | 2121 MiB |
| tiny | 3283 | 39.99 | 980/171/162 | 71 / 92 | 138 (4.0 %) | 214 / 663 (p50 range 198-253) | 215 MiB |
| assemblyai | 3259 | 4.45 | 92/41/12 | 9 / 87 | 159 (4.7 %) | - | - |
| deepgram | 3260 | 5.64 | 106/35/43 | 32 / 86 | 163 (4.8 %) | - | - |
| deepgram-multi | 3270 | 10.03 | 215/50/63 | 15 / 92 | 149 (4.4 %) | - | - |
| groq | 3261 | 4.51 | 75/28/44 | 15 / 86 | 157 (4.6 %) | - | - |
| gigaam-multilingual-v2 | 3264 | 4.41 | 101/18/25 | 27 / 90 | 159 (4.6 %) | 329 / 1360 (ONNX, not the app's runtime) | - |
| gigaam-multilingual-v2-e2e | 3262 | 3.95 | 92/16/21 | 24 / 91 | 161 (4.7 %) | 214 / 891 (ONNX, not the app's runtime) | - |
| gigaam-v4 | 3262 | 4.69 | 90/19/44 | 25 / 89 | 161 (4.7 %) | 113 / 547 (ONNX, not the app's runtime) | - |
| gigaam-v4-e2e | 3263 | 4.41 | 89/19/36 | 25 / 90 | 161 (4.7 %) | 231 / 1072 (ONNX, not the app's runtime) | - |
| parakeet-tdt-v3 | 3265 | 6.00 | 123/45/28 | 28 / 90 | 155 (4.5 %) | 1281 / 3786 (ONNX, not the app's runtime) | - |

## Table C: combinations of local engines (ROVER)

Each combination is the ROVER of its members (token-probability tie-break among whisper members that all give one; else the member that sorts first by name), scored against reference A and against reference N (the combinations that contain parakeet are not scored against N, a voter of N is a member). "Extra decode time" is the sum of the members' decode p50 and p95 (median over the runs, or the ONNX figures for GigaAM and Parakeet): the members are decoded one after the other here, so this is the delay of running them all, not what running them in parallel would cost; their models would also all sit in graphics memory at once.

| combination | WER % vs A | sub/ins/del vs A | Latin errors vs A | WER % vs N | best member alone (A / N) | extra decode time p50 / p95 ms (sum of members) |
|---|---|---|---|---|---|---|
| large-v3 + podlodka f16 + turbo f16 | 3.56 | 67/17/35 | 4 / 102 | 5.10 | 5.11 / 5.85 | 3004 / 8312 |
| podlodka f16 + turbo f16 | 4.45 | 95/40/14 | 13 / 102 | 5.13 | 5.23 / 5.85 | 1710 / 4720 |
| podlodka f16 + gigaam-v4 | 5.17 | 112/47/14 | 15 / 102 | 5.70 | 5.23 / 5.85 | 1416 / 4251 (members' ONNX figures mixed in) |
| turbo f16 + gigaam-v4 | 4.99 | 113/37/17 | 9 / 102 | 5.61 | 5.35 / 6.24 | 520 / 1562 (members' ONNX figures mixed in) |
| podlodka f16 + turbo f16 + gigaam-v4 | 3.56 | 77/16/26 | 10 / 102 | 4.35 | 5.23 / 5.85 | 1823 / 5266 (members' ONNX figures mixed in) |
| large-v3 + podlodka f16 + gigaam-v4 | 3.47 | 71/17/28 | 10 / 102 | 4.59 | 5.11 / 5.85 | 2710 / 7844 (members' ONNX figures mixed in) |
| podlodka f16 + turbo f16 + parakeet-tdt-v3 | 3.92 | 93/18/20 | 8 / 102 | n/a (a voter of N is a member) | 5.23 / - | 2991 / 8506 (members' ONNX figures mixed in) |
| podlodka f16 + gigaam-v4 + parakeet-tdt-v3 | 3.47 | 75/15/26 | 14 / 102 | n/a (a voter of N is a member) | 5.23 / - | 2698 / 8037 (members' ONNX figures mixed in) |

## What the numbers say, and do not

Single local models (about 3340 scored words; the run-to-run noise is zero, the sampling noise is not measured):

- The whisper models are close and their order depends on the reference. Against the cloud reference (A) all five are within 0.24 points, 8 words: large-v3 5.11, podlodka f16 5.23, podlodka q8_0 5.26, turbo f16 5.35, turbo q5_0 5.35. A has Groq as a voter, and Groq is whisper large-v3, so large-v3 is helped there. Against the reference with no whisper voter (N) the order is podlodka f16 5.85, podlodka q8_0 5.94, turbo f16 6.24, turbo q5_0 6.33, large-v3 6.93 (podlodka 13 words ahead of turbo, 36 ahead of large-v3). Leave one out (B): podlodka f16 3.81, q8_0 3.84, turbo f16 3.95, q5_0 4.04, large-v3 4.57. So podlodka is first or second in all three, turbo is within 4-13 words of it, large-v3 is last in two of three and its lead in A is the shared-error effect. The 2026-11-30 order (podlodka, then large-v3, then turbo) is not confirmed for large-v3 against turbo; podlodka first is confirmed in N and B and within 8 words in A.
- The quantised files cost nothing measurable: turbo q5_0 against f16 differs by 0.00, 0.09 and 0.09 points (at most 3 words) in A, N and B and takes 809 MiB of graphics memory over the base against 1817; podlodka q8_0 against f16 differs by 0.03, 0.09 and 0.03 points (at most 3 words) and takes 2128 MiB against 3487.
- Speed: turbo is about 3 times faster than the large models on this shared GPU (p50 about 400 ms against 1100-1300 ms; the ranges of one model overlap between runs, the factor does not).
- English terms: 85-102 reference words have a Latin letter. The whisper models make 3-15 errors on them and GigaAM and Parakeet 24-40. The whisper order flips between references (podlodka has the fewest in B, 3, and the most in A, 15), so the difference between the whisper models on English terms is not settled by this set; the gap to the non-whisper engines is. Deepgram in Russian mode writes English terms in Cyrillic (32-36 Latin errors of about 87); its multi mode is wrong on short clips (10-11 % WER).
- Cloud: AssemblyAI is the best cloud engine here (B 4.45, in the range of the local whisper models). Groq (whisper-large-v3) matches the local large-v3 (B 4.51 against 4.57), a check that the files and the scorer treat the same model the same way. Tiny is not usable (about 40 %).

Combinations (table C):

- Pairs do little. The ROVER of two engines has no majority: a slot where one engine gave a word and the other none keeps the word (insertions go up and deletions down: podlodka + turbo has 40 insertions and 14 deletions against 28 and 36 for podlodka alone), and a split slot goes to the higher token probability or to engine order. podlodka + turbo is 0.8 points better than podlodka alone against A and 0.7 against N (about 25 words); the pairs with GigaAM gain 0.1-0.4 points against A and 0.2-0.6 against N over their better member.
- Triples help in both independent references. podlodka + turbo + gigaam-v4: 3.56 against A and 4.35 against N, against 5.23 and 5.85 for podlodka alone: 1.5-1.7 points, about 50 words of 3340, in both. podlodka + large-v3 + gigaam-v4: 3.47 and 4.59. The whisper-only triple (podlodka, turbo, large-v3) is 3.56 against A but only 5.10 against N (0.75 points over podlodka): most of its lead in A is the errors it shares with the Groq voter. So the combination that holds up has an engine from another family (GigaAM v4), which makes different errors: two whisper models and GigaAM beat three whisper models.
- Sampling noise is not measured. A rough guide: two systems that differ on about 140 of 3340 words have a paired standard error of about 12 words if the words were independent (they are not, they come in records), so 50 words is about four such errors. It is a guide, not a test.
- Cost of podlodka + turbo + gigaam-v4: the three decoded one after the other add about 1.8 s p50 (5.3 s p95 on this busy box) against 1.3 s for podlodka alone, and all three models sit in memory (3.5 + 1.8 GiB over the base, plus GigaAM). The R6.4 done-when asks for the best combination to beat the best single engine by more than the noise, within the delay budget, as a setting that is off by default. On this set the margin is there. The combination in the app, GigaAM's runtime in the app and the delay budget are not built and not measured here.

Not shown by this bench: delay after key-up, peak RAM, any text the owner would call better, an error all engines share.

## Limits

- 84 records, about 3300 reference words, 85-102 of them with a Latin letter; no significance test was run. A difference of a few words is noise in the choice of records, not in the run: reruns are identical.
- An error every engine shares is not seen. Reference A contains whisper large-v3 (Groq); reference N contains a local engine and two cloud engines whose own biases are unknown; no reference is a person's transcript.
- The scorer ignores punctuation and case, and numbers are compared as the engines write them (digits against words count as errors).
- Two-voter references (a cloud engine scored against the other two) are weak; do not rank cloud engines from table A alone.
- The fourth cloud voter (Gemini) is missing; with it the references would be sturdier. The cloud engines may change their models without notice; the texts here are of 2026-12-10.
- Times and VRAM are from one shared box; ONNX figures are another agent's, through another runtime.
