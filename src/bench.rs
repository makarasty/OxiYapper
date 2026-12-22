//! Hidden `OxiYapper bench <dir> --model <path> [--gpu <name|cpu|auto>] [--lang auto|<code>]
//! [--prompt-file <f>]`: every `*.wav` in `<dir>` through the audio pipeline, whisper and the
//! text pipeline. Prints text and timings; never touches the hotkey or the clipboard.
//!
//! Hidden A/B flags (not in the usage text): `--no-trim`, `--no-normalize`, `--denoise`,
//! `--cut-end-ms <n>` (drop the last n ms of each clip, a shorter release tail) and `--vram`
//! (print `nvidia-smi` memory before load, after load, after the run and after unload).
//!
//! Accuracy guard of `audio_ctx` (arch-plan 7.3): `--history` reads `<dir>` as a History folder
//! (read only; records with status done, `--min-s`/`--max-s`/`--limit` pick them, the stored wav
//! goes in unprocessed) and `--ctx both` runs each record with `Full` and with `Fit` against the
//! stored text. `--no-text` prints no transcript, only counts, timings and error rates.
//!
//! Consensus score (R6.1): `--history --models <a>,<b>,<c> --consensus` runs each model over the same
//! records (loaded once, unloaded before the next) and scores it against the ROVER consensus of the
//! other models (of all of them when fewer than 3 others): word errors on words with a strict
//! majority (the rest are counted as unsure, scored for nobody),
//! Latin-word errors, times. `--bands 2-5:17,5-15:17` takes the newest records of each length band
//! (seconds, upper end excluded). With `--no-text` only numbers are printed.
//!
//! Independent reference (R7.5): `--ids <file>` takes exactly the records named there (`day/start`,
//! one per line) instead of `--bands`; `--engine-texts <dir>` adds every `<id with / as _>.<engine>.txt`
//! engine found there (cloud or other local engines, no timings) to the alignment; `--ref a,b,c`
//! names the engines whose consensus is the reference of every other engine (an engine in the list
//! is scored against the rest of it); `--combos a+b,a+b+c` adds virtual engines, the ROVER of the
//! named engines, scored like any other and never a voter of `--ref`.
//!
//! Word times: `--history --timings live|tokens|turbo|large-v3|tiny` scores the times of the records (whisper's token
//! timestamps, or DTW with that preset) against the voice gate. Numbers only (arch-plan 8.2).
//!
//! `OxiYapper bench --record <seconds> <out.wav>` records the default microphone instead. The
//! clip is raw: 16 kHz mono through the capture pipeline with trim and normalise off.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use oxi_core::audio::{self, PieceRule};
use oxi_core::config::{Audio, AudioCtx};
use oxi_core::device::DeviceChoice;
use oxi_core::dictionary;
use oxi_core::history::{self, Meta, Status};
use oxi_core::rover::{self, Agreed, Heard};
use oxi_core::strings;
use oxi_core::text::Outcome;
use oxi_core::tuning;
use oxi_core::types::{Language, Millis};
use oxi_platform::capture::{Capture, CaptureEvent, CpalCapture, LevelMeter};
use oxi_platform::wav::{read_wav_mono_f32, write_wav};
use oxi_whisper::{Engine, Timing, dtw_preset};

use crate::pipeline::{self, TextAssets};

/// Usage text; a `Display` constant so `{USAGE}` still works while the name comes from `APP_NAME`.
struct Usage;
const USAGE: Usage = Usage;

impl std::fmt::Display for Usage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = oxi_core::APP_NAME;
        write!(
            f,
            "usage: {name} bench <dir> --model <path> [--gpu <name|cpu|auto>] \
             [--lang auto|<code>] [--prompt-file <file>]\n       \
             {name} bench --record <seconds> <out.wav>  (raw 16 kHz mono: no trim, no normalise)"
        )
    }
}

#[derive(Debug)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "one bool per command-line flag"
)]
struct Args {
    dir: PathBuf,
    model: PathBuf,
    gpu: DeviceChoice,
    lang: Language,
    prompt_file: Option<PathBuf>,
    audio: Audio,
    cut_end_ms: u32,
    vram: bool,
    no_text: bool,
    history: bool,
    ctx: Ctx,
    /// Seconds of audio a `--history` record may have: at least, at most.
    min_s: u64,
    max_s: u64,
    limit: usize,
    /// `--timings`: score word times of the History records instead of transcribing them.
    timings: Option<BenchTiming>,
    /// `--models a,b,c`: the engines of a `--consensus` run, in the fixed order that settles ties.
    models: Vec<PathBuf>,
    consensus: bool,
    /// `--bands 2-5:17,5-15:17`: seconds `min-max` (max excluded) and how many records of each, in
    /// place of `--min-s`/`--max-s`/`--limit`.
    bands: Vec<Band>,
    /// `--pipeline`: a `--consensus` run sends each record through the capture pipeline (trim,
    /// normalise) as a dictation would, not the stored wav as it is.
    pipeline: bool,
    /// `--stream 800:6000,...`: piece rules (pause ms, shortest piece ms) a `--pipeline` run also
    /// decodes each record by, piece after piece (ROADMAP R7.3).
    stream: Vec<PieceRule>,
    /// `--ids`: a file of record ids that replaces the bands.
    ids: Option<PathBuf>,
    /// `--engine-texts`: a folder of `<id>.<engine>.txt` transcripts of other engines.
    engine_texts: Option<PathBuf>,
    /// `--ref`: names of the engines that are the reference; empty means all the others.
    reference: Vec<String>,
    /// `--combos`: groups of engine names, each becoming one virtual engine.
    combos: Vec<Vec<String>>,
}

/// A length band of a `--bands` selection: seconds from, seconds to (excluded), records.
type Band = (u64, u64, usize);

/// What `--timings` scores.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BenchTiming {
    /// Token times on the normal engine (flash attention as the app loads it).
    Live,
    /// A timing engine of its own ([`Engine::load_timing`]).
    Method(Timing),
}

/// Which `audio_ctx` runs: `both` is the accuracy guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ctx {
    Full,
    Fit,
    Both,
}

#[allow(clippy::too_many_lines, reason = "one arm per command-line flag")]
fn parse_args(args: &[String]) -> Result<Args> {
    let (mut dir, mut model, mut prompt_file) = (None, None, None);
    let (mut gpu, mut lang) = (DeviceChoice::Auto, Language::AUTO);
    let (mut audio, mut cut_end_ms, mut vram) = (Audio::default(), 0, false);
    let (mut no_text, mut history) = (false, false);
    let (mut ctx, mut min_s, mut max_s, mut limit) = (Ctx::Full, 0, u64::MAX, 20);
    let mut timings = None;
    let (mut models, mut consensus, mut bands) = (Vec::new(), false, Vec::new());
    let (mut pipeline, mut stream) = (false, Vec::new());
    let (mut ids, mut engine_texts) = (None, None);
    let (mut reference, mut combos): (Vec<String>, Vec<Vec<String>>) = (Vec::new(), Vec::new());
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--no-trim" => audio.trim = false,
            "--no-normalize" => audio.normalize = false,
            "--denoise" => audio.denoise = true,
            "--vram" => vram = true,
            "--no-text" => no_text = true,
            "--history" => history = true,
            "--consensus" => consensus = true,
            "--pipeline" => pipeline = true,
            "--model" | "--prompt-file" | "--gpu" | "--lang" | "--cut-end-ms" | "--ctx"
            | "--min-s" | "--max-s" | "--limit" | "--timings" | "--models" | "--bands"
            | "--stream" | "--ids" | "--engine-texts" | "--ref" | "--combos" => {
                let value = it
                    .next()
                    .with_context(|| format!("{arg} needs a value\n{USAGE}"))?;
                match arg.as_str() {
                    "--model" => model = Some(PathBuf::from(value)),
                    "--prompt-file" => prompt_file = Some(PathBuf::from(value)),
                    "--gpu" => gpu = DeviceChoice::from(value.clone()),
                    "--cut-end-ms" => cut_end_ms = value.parse().context("--cut-end-ms")?,
                    "--min-s" => min_s = value.parse().context("--min-s")?,
                    "--max-s" => max_s = value.parse().context("--max-s")?,
                    "--limit" => limit = value.parse().context("--limit")?,
                    "--timings" => timings = Some(parse_timing(value)?),
                    "--models" => models = value.split(',').map(PathBuf::from).collect(),
                    "--bands" => bands = parse_bands(value)?,
                    "--stream" => stream = parse_stream(value)?,
                    "--ids" => ids = Some(PathBuf::from(value)),
                    "--engine-texts" => engine_texts = Some(PathBuf::from(value)),
                    "--ref" => reference = value.split(',').map(str::to_owned).collect(),
                    "--combos" => {
                        combos = value
                            .split(',')
                            .map(|c| c.split('+').map(str::to_owned).collect())
                            .collect();
                    }
                    "--ctx" => {
                        ctx = match value.as_str() {
                            "full" => Ctx::Full,
                            "fit" => Ctx::Fit,
                            "both" => Ctx::Both,
                            _ => bail!("--ctx is full, fit or both\n{USAGE}"),
                        }
                    }
                    _ => lang = value.parse().context("--lang")?,
                }
            }
            flag if flag.starts_with("--") => bail!("unknown option {flag}\n{USAGE}"),
            _ if dir.is_none() => dir = Some(PathBuf::from(arg)),
            _ => bail!("unexpected argument {arg:?}\n{USAGE}"),
        }
    }
    if !models.is_empty() && !consensus {
        bail!("--models needs --consensus\n{USAGE}");
    }
    if consensus && (!history || models.len() < 2) {
        bail!("--consensus needs --history and --models with at least two models\n{USAGE}");
    }
    if (!bands.is_empty() || ids.is_some()) && !history {
        bail!("--bands and --ids need --history\n{USAGE}");
    }
    if (ids.is_some() || engine_texts.is_some() || !reference.is_empty() || !combos.is_empty())
        && !consensus
    {
        // Without it a `--ids` record has no stored text and every score would be against nothing.
        bail!("--ids, --engine-texts, --ref and --combos need --consensus\n{USAGE}");
    }
    if !combos.is_empty() && reference.is_empty() {
        bail!("--combos needs --ref, or the combinations would vote in the reference\n{USAGE}");
    }
    if combos.iter().any(|c| c.len() < 2) {
        bail!("--combos is <engine>+<engine>[+...],...\n{USAGE}");
    }
    // Checked here, before a run of minutes, not when the table is made.
    let distinct: std::collections::BTreeSet<&String> = reference.iter().collect();
    if !reference.is_empty() && (reference.len() < 2 || distinct.len() != reference.len()) {
        bail!("--ref needs at least two different engines, one vote is no consensus\n{USAGE}");
    }
    if let Some(n) = combos.iter().flatten().find(|n| distinct.contains(n)) {
        bail!("--combos: {n:?} is a --ref voter, the combination would vote for itself\n{USAGE}");
    }
    pipeline |= !stream.is_empty();
    if pipeline && !consensus {
        bail!("--pipeline and --stream need --consensus\n{USAGE}");
    }
    Ok(Args {
        dir: dir.with_context(|| format!("no directory given\n{USAGE}"))?,
        // Known limit: no default model, the models dir needs the platform paths (M4); add then.
        // A `--models` run has no single model; the first stands in for the shared checks.
        model: model
            .or_else(|| models.first().cloned())
            .with_context(|| format!("--model is required\n{USAGE}"))?,
        gpu,
        lang,
        prompt_file,
        audio,
        cut_end_ms,
        vram,
        no_text,
        history,
        ctx,
        min_s,
        max_s,
        limit,
        timings,
        models,
        consensus,
        bands,
        pipeline,
        stream,
        ids,
        engine_texts,
        reference,
        combos,
    })
}

/// `800:6000,500:3000`: pause ms and shortest piece ms of each piece rule.
fn parse_stream(value: &str) -> Result<Vec<PieceRule>> {
    let rule = |s: &str| -> Option<PieceRule> {
        let (pause, min) = s.split_once(':')?;
        Some(PieceRule {
            pause: Millis(pause.parse().ok().filter(|&p| p > 0)?),
            min_piece: Millis(min.parse().ok()?),
        })
    };
    value
        .split(',')
        .map(|s| rule(s).with_context(|| format!("--stream is <pause ms>:<min ms>,..., not {s:?}")))
        .collect()
}

/// `2-5:17,5-15:17`: seconds from-to (to excluded) and a record count, one band after the other.
fn parse_bands(value: &str) -> Result<Vec<Band>> {
    let band = |s: &str| -> Option<Band> {
        let (range, limit) = s.split_once(':')?;
        let (lo, hi) = range.split_once('-')?;
        let (lo, hi) = (lo.parse().ok()?, hi.parse().ok()?);
        (lo < hi).then_some((lo, hi, limit.parse().ok()?))
    };
    value
        .split(',')
        .map(|s| band(s).with_context(|| format!("--bands is <from>-<to>:<count>,..., not {s:?}")))
        .collect()
}

/// MiB of GPU memory in use, from `nvidia-smi`; `None` when the tool is missing.
fn vram_mib() -> Option<u32> {
    // By bare name Windows would run an `nvidia-smi.exe` dropped beside this exe first.
    let tool = if cfg!(windows) {
        PathBuf::from(std::env::var_os("SystemRoot")?).join(r"System32\nvidia-smi.exe")
    } else {
        PathBuf::from("nvidia-smi")
    };
    let out = std::process::Command::new(tool)
        .args(["--query-gpu=memory.used", "--format=csv,noheader,nounits"])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()?
        .trim()
        .parse()
        .ok()
}

fn print_vram(args: &Args, when: &str) {
    if args.vram {
        println!("vram {when}: {} MiB", vram_mib().map_or(-1, i64::from));
    }
}

/// Nearest-rank percentile of an ascending slice, `pct` in 1..=100; 0 for an empty slice.
fn percentile(sorted: &[u128], pct: usize) -> u128 {
    match sorted.len() {
        0 => 0,
        n => sorted[(n * pct).div_ceil(100).max(1) - 1],
    }
}

fn wav_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .with_context(|| format!("read {}", dir.display()))?
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("wav")))
        .collect();
    files.sort();
    Ok(files)
}

/// A `--history` record: the stored wav (already processed when the app saved it) and its text.
struct Record {
    /// `day/start`, the id of HISTORY-FORMAT.md.
    id: String,
    wav: PathBuf,
    reference: String,
}

/// The records a `--history` run takes: the `--bands`, else the newest `--limit` of
/// `--min-s..=--max-s` seconds. Errors when nothing matches.
fn select_records(args: &Args) -> Result<Vec<Record>> {
    if let Some(ids) = &args.ids {
        return records_by_id(&args.dir, ids);
    }
    let mut out = Vec::new();
    if args.bands.is_empty() {
        let range = args.min_s.saturating_mul(1000)..=args.max_s.saturating_mul(1000);
        out = history_records(&args.dir, &range, args.limit)?;
    }
    for &(from, to, limit) in &args.bands {
        // `to` is left out of the band so no record falls in two.
        let range = from.saturating_mul(1000)..=to.saturating_mul(1000) - 1;
        out.extend(history_records(&args.dir, &range, limit)?);
    }
    if out.is_empty() {
        bail!("no matching done records in {}", args.dir.display());
    }
    Ok(out)
}

/// The records named in `ids` (one id a line), in that order, so every later run takes the same
/// set. Read only; a missing wav is an error, the set must not shrink unseen.
fn records_by_id(dir: &Path, ids: &Path) -> Result<Vec<Record>> {
    let text = fs::read_to_string(ids).with_context(|| format!("read {}", ids.display()))?;
    text.lines()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(|id| {
            let wav = dir.join(format!("{id}.wav"));
            if !wav.is_file() {
                bail!("--ids: no {}", wav.display());
            }
            Ok(Record {
                id: id.to_owned(),
                wav,
                reference: String::new(),
            })
        })
        .collect()
}

/// Newest-first records of the History folder `dir` that finished (`done`), have text and last
/// `range` milliseconds, at most `limit`. Read only: json and txt are read in place, nothing is
/// copied.
fn history_records(dir: &Path, range: &RangeInclusive<u64>, limit: usize) -> Result<Vec<Record>> {
    let mut days: Vec<PathBuf> = fs::read_dir(dir)
        .with_context(|| format!("read {}", dir.display()))?
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| {
            p.is_dir()
                && history::day_dir(&p.file_name().unwrap_or_default().to_string_lossy()).is_some()
        })
        .collect();
    days.sort_unstable_by(|a, b| b.cmp(a));
    let mut out = Vec::new();
    for day in days {
        let mut jsons: Vec<PathBuf> = fs::read_dir(&day)?
            .filter_map(|e| Some(e.ok()?.path()))
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .collect();
        jsons.sort_unstable_by(|a, b| b.cmp(a));
        for json in jsons {
            if out.len() >= limit {
                return Ok(out);
            }
            let Some(meta) = fs::read_to_string(&json)
                .ok()
                .and_then(|t| Meta::from_json(&t).ok())
            else {
                continue;
            };
            let Ok(reference) = fs::read_to_string(json.with_extension("txt")) else {
                continue;
            };
            let wav = json.with_extension("wav");
            if meta.status == Status::Done
                && range.contains(&meta.duration_ms)
                && !reference.trim().is_empty()
                && wav.is_file()
            {
                let id = format!(
                    "{}/{}",
                    day.file_name().unwrap_or_default().to_string_lossy(),
                    json.file_stem().unwrap_or_default().to_string_lossy()
                );
                out.push(Record { id, wav, reference });
            }
        }
    }
    Ok(out)
}

/// Lower case, letters and digits only, single spaces: what the error rates compare.
fn normalized(s: &str) -> String {
    let kept: String = s
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    kept.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn edit_distance(a: &[char], b: &[char]) -> usize {
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut diag = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let next = (row[j + 1] + 1)
                .min(row[j] + 1)
                .min(diag + usize::from(ca != cb));
            diag = row[j + 1];
            row[j + 1] = next;
        }
    }
    row[b.len()]
}

/// Character error rate of `hyp` against `reference`, after [`normalized`]; 1.0 for a missing
/// hypothesis, 0.0 when both are empty.
#[allow(
    clippy::cast_precision_loss,
    reason = "text lengths are far below 2^52"
)]
fn cer(reference: &str, hyp: &str) -> f64 {
    let (r, h): (Vec<char>, Vec<char>) = (
        normalized(reference).chars().collect(),
        normalized(hyp).chars().collect(),
    );
    if r.is_empty() {
        return f64::from(u8::from(!h.is_empty()));
    }
    edit_distance(&r, &h) as f64 / r.len() as f64
}

fn bag(s: &str) -> HashMap<String, usize> {
    let mut bag = HashMap::new();
    for w in normalized(s).split_whitespace() {
        *bag.entry(w.to_owned()).or_insert(0) += 1;
    }
    bag
}

fn take(bag: &mut HashMap<String, usize>, word: &str) -> bool {
    bag.get_mut(word).is_some_and(|n| {
        *n > 0 && {
            *n -= 1;
            true
        }
    })
}

/// Words of `reference` that `full` got and `fit` did not (the guard allows at most one a record).
fn lost_words(reference: &str, full: &str, fit: &str) -> usize {
    let (mut full, mut fit) = (bag(full), bag(fit));
    normalized(reference)
        .split_whitespace()
        .filter(|w| take(&mut full, w) && !take(&mut fit, w))
        .count()
}

/// An outcome as printed: its text, or only its length under `--no-text`; "nothing heard" is
/// never mistaken for a text of the same length.
fn shown(outcome: &Outcome, no_text: bool) -> String {
    match outcome {
        Outcome::NothingHeard => "(nothing heard)".to_owned(),
        Outcome::Text(t) if no_text => format!("({} chars)", t.chars().count()),
        Outcome::Text(t) => t.clone(),
    }
}

/// One record through `engine` under `ctx`: milliseconds and what whisper made of it.
fn run_transcript(
    engine: &mut Engine,
    ctx: AudioCtx,
    clip: &[f32],
    args: &Args,
    assets: &TextAssets,
) -> Result<(u128, oxi_whisper::Transcript)> {
    engine.set_bench_fit_ctx(ctx == AudioCtx::Fit);
    let started = Instant::now();
    let transcript = engine.transcribe(clip, args.lang, &assets.prompt)?;
    Ok((started.elapsed().as_millis(), transcript))
}

/// One record through `engine` under `ctx`: milliseconds and the text after the text pipeline.
fn run_ctx(
    engine: &mut Engine,
    ctx: AudioCtx,
    clip: &[f32],
    args: &Args,
    assets: &TextAssets,
) -> Result<(u128, String)> {
    let (ms, transcript) = run_transcript(engine, ctx, clip, args, assets)?;
    let text = match pipeline::finish(&transcript, assets, false) {
        Outcome::Text(t) => t,
        Outcome::NothingHeard => String::new(),
    };
    Ok((ms, text))
}

/// The accuracy guard: every record under `Full` and/or `Fit`, error rates against the stored
/// text. Prints numbers per record (the text too, unless `--no-text`) and the totals.
#[allow(clippy::cast_precision_loss, reason = "record counts are tiny")]
fn run_history(args: &Args, engine: &mut Engine, assets: &TextAssets) -> Result<()> {
    let records = select_records(args)?;
    let modes: &[AudioCtx] = match args.ctx {
        Ctx::Full => &[AudioCtx::Full],
        Ctx::Fit => &[AudioCtx::Fit],
        Ctx::Both => &[AudioCtx::Full, AudioCtx::Fit],
    };
    // A first run pays one-off costs (kernels, buffers); keep it out of the timings.
    // The first readable record; an unreadable one is reported by the loop below.
    if let Some((mono, _)) = records.iter().find_map(|r| read_wav_mono_f32(&r.wav).ok()) {
        run_ctx(engine, AudioCtx::Full, &mono, args, assets)?;
    }
    let mut times = vec![Vec::new(); modes.len()];
    let mut errors = vec![Vec::new(); modes.len()];
    let mut worst_lost = 0;
    for (n, rec) in records.iter().enumerate() {
        let (mono, rate) = match read_wav_mono_f32(&rec.wav) {
            Ok(wav) => wav,
            Err(e) => {
                println!("#{n}\terror: {:#}", anyhow::Error::from(e));
                continue;
            }
        };
        if rate != audio::SAMPLE_RATE {
            println!("#{n}\tskipped: {rate} Hz");
            continue;
        }
        let mut line = format!("#{n}\taudio {} ms", mono.len() / 16);
        let mut texts = Vec::new();
        for (m, &ctx) in modes.iter().enumerate() {
            let (ms, text) = run_ctx(engine, ctx, &mono, args, assets)?;
            let e = cer(&rec.reference, &text);
            times[m].push(ms);
            errors[m].push(e);
            let _ = write!(line, "\t{ctx:?} {ms} ms cer {e:.3}");
            texts.push(text);
        }
        if let [full, fit] = &texts[..] {
            let lost = lost_words(&rec.reference, full, fit);
            worst_lost = worst_lost.max(lost);
            let _ = write!(line, "\tlost {lost}");
        }
        if !args.no_text {
            let _ = write!(line, "\t{}", texts.last().map_or("", String::as_str));
        }
        println!("{line}");
    }
    for (m, &ctx) in modes.iter().enumerate() {
        times[m].sort_unstable();
        let mean = errors[m].iter().sum::<f64>() / errors[m].len().max(1) as f64;
        println!(
            "{ctx:?}: files {}\tp50 {} ms\tp95 {} ms\tmean cer {mean:.4}",
            times[m].len(),
            percentile(&times[m], 50),
            percentile(&times[m], 95),
        );
    }
    println!("worst lost words in one record: {worst_lost}");
    Ok(())
}

/// What one `--consensus` run found, per model in `--models` order: the normalised words of each
/// record and the milliseconds each took.
struct Runs {
    names: Vec<String>,
    words: Vec<Vec<Vec<Heard>>>,
    /// Empty for an engine that was not run here (its texts were read, a virtual combination of
    /// engines has the sums of its members').
    times: Vec<Vec<u128>>,
    /// `--ref`: indices of the engines that make the reference; empty means all of them.
    reference: Vec<usize>,
}

/// The words the text pipeline left of `transcript`, normalised, each with the lowest token
/// probability whisper gave it (`None` for a word the pipeline made, such as a replacement).
fn heard_words(transcript: &oxi_whisper::Transcript, assets: &TextAssets) -> Vec<Heard> {
    let Outcome::Text(text) = pipeline::finish(transcript, assets, false) else {
        return Vec::new();
    };
    let pool: Vec<(String, f32)> = transcript
        .segments
        .iter()
        .flat_map(|s| &s.words)
        .flat_map(|w| tuning::words(&w.text).into_iter().map(|t| (t, w.p)))
        .collect();
    let mut at = 0;
    tuning::words(&text)
        .into_iter()
        .map(|word| {
            let hit = pool[at..].iter().position(|(t, _)| *t == word);
            let p = hit.map(|k| pool[at + k].1);
            at += hit.map_or(0, |k| k + 1);
            Heard { word, p }
        })
        .collect()
}

/// The reference of record `rec` for model `m`: the consensus of the `--ref` engines without `m`, or
/// without `--ref` of the other models when at least [`MIN_OTHERS`] remain, else of all of them.
/// The models join the alignment in the order of their names, not of `--models`, so the order on
/// the command line changes no score.
fn reference_for(runs: &Runs, m: usize, rec: usize) -> Vec<Agreed> {
    let leave_out = !runs.reference.is_empty() || runs.names.len() > MIN_OTHERS;
    let mut order: Vec<usize> = if runs.reference.is_empty() {
        (0..runs.names.len()).collect()
    } else {
        runs.reference.clone()
    };
    order.retain(|&k| !leave_out || k != m);
    order.sort_by(|&a, &b| runs.names[a].cmp(&runs.names[b]));
    let seqs: Vec<Vec<Heard>> = order.iter().map(|&k| runs.words[k][rec].clone()).collect();
    rover::consensus(&seqs)
}

/// Fewest other models whose agreement stands as the reference of one model; below it the model
/// is scored against all of them, itself included.
const MIN_OTHERS: usize = 3;

/// The table of a `--consensus` run: a note on the reference, then a line per model. Numbers only.
#[allow(clippy::cast_precision_loss, reason = "counts are tiny")]
fn consensus_table(runs: &Runs) -> Vec<String> {
    let n = runs.names.len();
    let mut out = vec![if !runs.reference.is_empty() {
        let mut names: Vec<&str> = runs
            .reference
            .iter()
            .map(|&k| runs.names[k].as_str())
            .collect();
        names.sort_unstable();
        format!(
            "reference of each engine: ROVER of {} (the scored one left out)",
            names.join(", ")
        )
    } else if n > MIN_OTHERS {
        format!(
            "reference of each model: ROVER of the other {} models",
            n - 1
        )
    } else {
        format!(
            "reference of each model: ROVER of all {n} models, itself included (fewer than \
             {MIN_OTHERS} others), so scores are flattering"
        )
    }];
    out.push(
        "reference words without a strict majority of the models are unsure: scored apart, never in WER"
            .to_owned(),
    );
    out.push(
        "model\trecords\tscored words\tunsure words\tWER %\tsub/ins/del\t\
         Latin errors\tLatin words\tp50 ms\tp95 ms"
            .to_owned(),
    );
    for (m, name) in runs.names.iter().enumerate() {
        let mut total = rover::Scored::default();
        for (rec, hyp) in runs.words[m].iter().enumerate() {
            let hyp: Vec<String> = hyp.iter().map(|h| h.word.clone()).collect();
            let s = rover::score(&reference_for(runs, m, rec), &hyp);
            total.main.add(&s.main);
            total.unsure.add(&s.unsure);
        }
        let mut times = runs.times[m].clone();
        times.sort_unstable();
        let (p50, p95) = if times.is_empty() {
            ("-".to_owned(), "-".to_owned())
        } else {
            (
                percentile(&times, 50).to_string(),
                percentile(&times, 95).to_string(),
            )
        };
        let all = total.main.words + total.unsure.words;
        out.push(format!(
            "{name}\t{}\t{}\t{} ({:.1} %)\t{:.2}\t{}/{}/{}\t{}\t{}\t{p50}\t{p95}",
            runs.words[m].len(),
            total.main.words,
            total.unsure.words,
            100.0 * total.unsure.words as f64 / all.max(1) as f64,
            100.0 * total.main.rate(),
            total.main.sub,
            total.main.ins,
            total.main.del,
            total.main.latin_errors,
            total.main.latin_words,
        ));
    }
    out
}

/// Every engine that has a `<id with / as _>.<engine>.txt` in `dir` for some of `ids`: its name and
/// its normalised words per record. An engine with a text missing for any id is named and left
/// out, so no engine is scored on a shorter set than the others.
fn external_engines(dir: &Path, ids: &[String]) -> Result<Vec<(String, Vec<Vec<Heard>>)>> {
    let stem = |id: &str| id.replace('/', "_");
    let mut names = std::collections::BTreeSet::new();
    for entry in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let file = entry?.file_name().to_string_lossy().into_owned();
        names.extend(ids.iter().find_map(|id| {
            let rest = file.strip_prefix(&format!("{}.", stem(id)))?;
            rest.strip_suffix(".txt").map(str::to_owned)
        }));
    }
    let mut out = Vec::new();
    for name in names {
        let texts: Vec<Option<String>> = ids
            .iter()
            .map(|id| fs::read_to_string(dir.join(format!("{}.{name}.txt", stem(id)))).ok())
            .collect();
        let missing = texts.iter().filter(|t| t.is_none()).count();
        if missing > 0 {
            println!("{name}: {missing} of {} texts missing, left out", ids.len());
            continue;
        }
        out.push((
            name,
            texts.iter().flatten().map(|t| rover::heard(t)).collect(),
        ));
    }
    Ok(out)
}

/// Adds the engines read from `--engine-texts` after the models; a name two engines share would
/// give two rows with one name, so it is an error that names both sources.
fn add_external(runs: &mut Runs, engines: Vec<(String, Vec<Vec<Heard>>)>) -> Result<()> {
    for (name, words) in engines {
        if runs.names.contains(&name) {
            bail!("--engine-texts: engine {name:?} has the name of a model given in --models");
        }
        runs.names.push(name);
        runs.words.push(words);
        runs.times.push(Vec::new());
    }
    Ok(())
}

/// `--ref`: the engines of `names` become the reference voters.
fn set_reference(runs: &mut Runs, names: &[String]) -> Result<()> {
    runs.reference = names
        .iter()
        .map(|n| {
            runs.names
                .iter()
                .position(|x| x == n)
                .with_context(|| format!("--ref: no engine {n:?}"))
        })
        .collect::<Result<_>>()?;
    Ok(())
}

/// The engine of each `combos` group: the ROVER of its members, named `a+b`, with the sum of the
/// members' times per record (none when a member was not run here). A word with a confidence
/// from every voter settles a tie, else the member that sorts first by name. A member that is a
/// `--ref` voter is an error: the combination would be scored against a reference holding it.
fn add_combos(runs: &mut Runs, combos: &[Vec<String>]) -> Result<()> {
    for combo in combos {
        let mut members = combo
            .iter()
            .map(|n| {
                let at = runs
                    .names
                    .iter()
                    .position(|x| x == n)
                    .with_context(|| format!("--combos: no engine {n:?}"))?;
                if runs.reference.contains(&at) {
                    bail!(
                        "--combos: {n:?} is a --ref voter, the combination would vote for itself"
                    );
                }
                Ok(at)
            })
            .collect::<Result<Vec<usize>>>()?;
        members.sort_by(|&a, &b| runs.names[a].cmp(&runs.names[b]));
        let records = runs.words[members[0]].len();
        let words = (0..records)
            .map(|rec| {
                let seqs: Vec<Vec<Heard>> = members
                    .iter()
                    .map(|&k| runs.words[k][rec].clone())
                    .collect();
                rover::consensus(&seqs)
                    .into_iter()
                    .map(|a| Heard {
                        word: a.word,
                        p: None,
                    })
                    .collect()
            })
            .collect();
        let times = if members.iter().any(|&k| runs.times[k].is_empty()) {
            Vec::new()
        } else {
            (0..records)
                .map(|rec| members.iter().map(|&k| runs.times[k][rec]).sum())
                .collect()
        };
        let name = members
            .iter()
            .map(|&k| runs.names[k].as_str())
            .collect::<Vec<_>>()
            .join("+");
        runs.names.push(name);
        runs.words.push(words);
        runs.times.push(times);
    }
    Ok(())
}

/// `--models a,b,c --consensus`: every model, one after the other (loaded once, unloaded before
/// the next), over the same History records; each model is scored against the ROVER consensus
/// of the others. With `--no-text` nothing printed is a word of the recordings.
fn run_consensus(args: &Args, assets: &TextAssets) -> Result<()> {
    if !args.history || args.models.len() < 2 {
        bail!("--consensus needs --history and --models with at least two models\n{USAGE}");
    }
    let records = select_records(args)?;
    // Read once: a model run costs minutes, a wav read milliseconds, but memory is the same.
    let (ids, clips): (Vec<String>, Vec<Vec<f32>>) = records
        .iter()
        .filter_map(|r| Some((r.id.clone(), read_wav_mono_f32(&r.wav).ok()?)))
        .filter(|(_, (_, rate))| *rate == audio::SAMPLE_RATE)
        .map(|(id, (mono, _))| (id, mono))
        .unzip();
    println!(
        "records {} selected, {} readable at {} Hz; audio {:.0} s",
        records.len(),
        clips.len(),
        audio::SAMPLE_RATE,
        clips.iter().map(Vec::len).sum::<usize>() as f64 / f64::from(audio::SAMPLE_RATE)
    );
    if clips.is_empty() {
        bail!("no readable records");
    }
    let mut runs = Runs {
        names: Vec::new(),
        words: Vec::new(),
        times: Vec::new(),
        reference: Vec::new(),
    };
    for model in &args.models {
        pipeline::verify_hash(model)?;
        print_vram(args, "before load");
        let started = Instant::now();
        let mut engine = Engine::load(model, &args.gpu)?;
        let name = model
            .file_stem()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        println!(
            "{name}: loaded in {} ms on {}",
            started.elapsed().as_millis(),
            engine.info().device.as_deref().unwrap_or("CPU")
        );
        print_vram(args, "after load");
        // The first run pays one-off costs (kernels, buffers); keep it out of the timings.
        run_transcript(&mut engine, AudioCtx::Full, &clips[0], args, assets)?;
        let (mut words, mut times) = (Vec::new(), Vec::new());
        for clip in &clips {
            let (ms, transcript) = run_transcript(&mut engine, AudioCtx::Full, clip, args, assets)?;
            times.push(ms);
            words.push(heard_words(&transcript, assets));
        }
        print_vram(args, "after run");
        drop(engine);
        print_vram(args, "after unload");
        runs.names.push(name);
        runs.words.push(words);
        runs.times.push(times);
    }
    if let Some(dir) = &args.engine_texts {
        add_external(&mut runs, external_engines(dir, &ids)?)?;
    }
    set_reference(&mut runs, &args.reference)?;
    add_combos(&mut runs, &args.combos)?;
    for line in consensus_table(&runs) {
        println!("{line}");
    }
    println!("limit: an error every model makes is not seen");
    if !args.no_text {
        for rec in 0..clips.len() {
            let text: Vec<String> = rover::consensus(
                &runs
                    .words
                    .iter()
                    .map(|w| w[rec].clone())
                    .collect::<Vec<_>>(),
            )
            .iter()
            .map(|a| {
                if a.majority() {
                    a.word.clone()
                } else {
                    format!("[{}]", a.word)
                }
            })
            .collect();
            println!("#{rec}\t{}", text.join(" "));
        }
    }
    Ok(())
}

/// One record as the capture pipeline gives it at key-up, and, with a piece rule, the pieces it
/// handed out while recording (each with the input ms at which it went) and the tail.
struct Cut {
    whole: Vec<f32>,
    pieces: Vec<(Vec<f32>, u64)>,
    tail: Option<Vec<f32>>,
}

/// `mono` (16 kHz) through a [`audio::Pipeline`] in 20 ms windows as capture feeds it; `None`
/// when the pipeline finds nothing to send to whisper (nothing heard).
fn cut_record(mono: &[f32], opts: &Audio, rule: Option<PieceRule>) -> Option<Cut> {
    let opts = Audio {
        pieces: rule,
        ..opts.clone()
    };
    let mut p = audio::Pipeline::new(audio::SAMPLE_RATE, &opts).ok()?;
    let (mut pieces, mut pushed) = (Vec::new(), 0);
    for window in mono.chunks(audio::CHUNK_SAMPLES) {
        p.push(window).ok()?;
        pushed += window.len();
        while let Some(piece) = p.take_piece() {
            pieces.push((piece, pushed as u64 / 16));
        }
    }
    let f = p.finish_with_stats().ok()?;
    Some(Cut {
        whole: f.samples,
        pieces,
        tail: f.tail,
    })
}

/// The pieces of `cut` decoded in order, each prompted with the dictionary prompt and the text of
/// the pieces before it ([`dictionary::piece_prompt`]), then the tail: the joined transcript, the
/// ms each piece took and the ms of the tail (0 when it is empty).
fn decode_pieces(
    engine: &mut Engine,
    cut: &Cut,
    args: &Args,
    assets: &TextAssets,
) -> Result<(oxi_whisper::Transcript, Vec<u128>, u128)> {
    let mut joined = oxi_whisper::Transcript::default();
    let mut took = Vec::new();
    let mut tail_ms = 0;
    let tail = cut.tail.as_deref().unwrap_or_default();
    let parts = cut.pieces.iter().map(|(p, _)| p.as_slice()).chain([tail]);
    for (k, clip) in parts.enumerate() {
        if clip.is_empty() {
            continue;
        }
        let before: String = joined.segments.iter().map(|s| s.text.as_str()).collect();
        let prompt = dictionary::piece_prompt(&assets.prompt, &before);
        let started = Instant::now();
        let t = engine.transcribe(clip, args.lang, &prompt)?;
        let ms = started.elapsed().as_millis();
        if k < cut.pieces.len() {
            took.push(ms);
        } else {
            tail_ms = ms;
        }
        joined.segments.extend(t.segments);
    }
    Ok((joined, took, tail_ms))
}

/// Ms from key-up (`end_ms` of input) to the text, when piece `k` can start once it is handed
/// out (`ready`) and the one before it is done, one at a time, and the tail goes last.
fn key_up_delay(ready: &[u64], took: &[u128], end_ms: u64, tail_ms: u128) -> u128 {
    let free = ready
        .iter()
        .zip(took)
        .fold(0_u128, |free, (&r, &d)| free.max(u128::from(r)) + d);
    free.saturating_sub(u128::from(end_ms)) + tail_ms
}

/// What one `--pipeline` run found per model and variant (0 the whole clip, then each `--stream`
/// rule): the words of each record, the key-up delay of each, and how many pieces went out.
struct StreamRuns {
    names: Vec<String>,
    words: Vec<Vec<Vec<Vec<Heard>>>>,
    delays: Vec<Vec<Vec<u128>>>,
    pieces: Vec<Vec<usize>>,
}

impl StreamRuns {
    /// ROVER of the whole-clip runs of the models `keep` lets in, in name order.
    fn reference(&self, rec: usize, keep: impl Fn(usize) -> bool) -> Vec<Agreed> {
        let mut order: Vec<usize> = (0..self.names.len()).filter(|&k| keep(k)).collect();
        order.sort_by(|&a, &b| self.names[a].cmp(&self.names[b]));
        let seqs: Vec<Vec<Heard>> = order
            .iter()
            .map(|&k| self.words[k][0][rec].clone())
            .collect();
        rover::consensus(&seqs)
    }
}

/// The table of a `--pipeline` run, numbers only: per model and variant the word errors against
/// the ROVER of all models' whole-clip runs, against that of the other models only (the scored
/// model has no vote, so its whole and streamed runs meet the same judge), the words that differ
/// from its own whole-clip run, the pieces and the key-up delay.
#[allow(clippy::cast_precision_loss, reason = "counts are tiny")]
fn stream_table(runs: &StreamRuns, rules: &[PieceRule]) -> Vec<String> {
    let mut out = vec![
        "model\tvariant\tWER % (all)\tsub/ins/del\tWER % (others)\tsub/ins/del\tscored (others)\t\
         words changed vs whole\tpieces\tkey-up p50 ms\tkey-up p95 ms"
            .to_owned(),
    ];
    let words = |h: &[Heard]| h.iter().map(|h| h.word.clone()).collect::<Vec<_>>();
    for (m, name) in runs.names.iter().enumerate() {
        for v in 0..=rules.len() {
            let (mut all, mut others, mut changed) =
                (rover::Wer::default(), rover::Wer::default(), 0);
            for (rec, hyp) in runs.words[m][v].iter().enumerate() {
                let hyp = words(hyp);
                all.add(&rover::score(&runs.reference(rec, |_| true), &hyp).main);
                others.add(&rover::score(&runs.reference(rec, |k| k != m), &hyp).main);
                changed += rover::wer(&words(&runs.words[m][0][rec]), &hyp).errors();
            }
            let mut delays = runs.delays[m][v].clone();
            delays.sort_unstable();
            let variant = rules.get(v.wrapping_sub(1)).map_or_else(
                || "whole".to_owned(),
                |r| format!("stream {}:{}", r.pause.0, r.min_piece.0),
            );
            out.push(format!(
                "{name}\t{variant}\t{:.2}\t{}/{}/{}\t{:.2}\t{}/{}/{}\t{}\t{changed}\t{}\t{}\t{}",
                100.0 * all.rate(),
                all.sub,
                all.ins,
                all.del,
                100.0 * others.rate(),
                others.sub,
                others.ins,
                others.del,
                others.words,
                runs.pieces[m][v],
                percentile(&delays, 50),
                percentile(&delays, 95),
            ));
        }
    }
    out
}

/// `--consensus --pipeline [--stream ...]`: each record through the capture pipeline as a
/// dictation is (trim and normalise as `args.audio` says), each model decodes the whole clip and,
/// per piece rule, the pieces one by one as streaming would; numbers only.
fn run_stream(args: &Args, assets: &TextAssets) -> Result<()> {
    let records = select_records(args)?;
    let clips: Vec<Vec<f32>> = records
        .iter()
        .filter_map(|r| read_wav_mono_f32(&r.wav).ok())
        .filter(|(_, rate)| *rate == audio::SAMPLE_RATE)
        .map(|(mono, _)| mono)
        .collect();
    if clips.is_empty() {
        bail!("no readable records");
    }
    let audio_ms: usize = clips.iter().map(Vec::len).sum::<usize>() / 16;
    let whole: Vec<Option<Cut>> = clips
        .iter()
        .map(|c| cut_record(c, &args.audio, None))
        .collect();
    let kept_ms: usize = whole.iter().flatten().map(|c| c.whole.len()).sum::<usize>() / 16;
    println!(
        "records {} selected, {} readable; audio {audio_ms} ms; trim cut {} ms; nothing heard {}",
        records.len(),
        clips.len(),
        audio_ms - kept_ms,
        whole.iter().filter(|c| c.is_none()).count()
    );
    let mut runs = StreamRuns {
        names: Vec::new(),
        words: Vec::new(),
        delays: Vec::new(),
        pieces: Vec::new(),
    };
    for model in &args.models {
        pipeline::verify_hash(model)?;
        let started = Instant::now();
        let mut engine = Engine::load(model, &args.gpu)?;
        let name = model
            .file_stem()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        println!(
            "{name}: loaded in {} ms on {}",
            started.elapsed().as_millis(),
            engine.info().device.as_deref().unwrap_or("CPU")
        );
        // The first run pays one-off costs (kernels, buffers); keep it out of the timings.
        run_transcript(&mut engine, AudioCtx::Full, &clips[0], args, assets)?;
        let variants = args.stream.len() + 1;
        let mut words = vec![Vec::new(); variants];
        let mut delays = vec![Vec::new(); variants];
        let mut pieces = vec![0; variants];
        for (clip, cut) in clips.iter().zip(&whole) {
            let Some(cut) = cut else {
                for v in 0..variants {
                    words[v].push(Vec::new());
                    delays[v].push(0);
                }
                continue;
            };
            let (ms, t) = run_transcript(&mut engine, AudioCtx::Full, &cut.whole, args, assets)?;
            let whole_words = heard_words(&t, assets);
            words[0].push(whole_words.clone());
            delays[0].push(ms);
            for (v, rule) in args.stream.iter().enumerate() {
                let streamed = cut_record(clip, &args.audio, Some(*rule));
                match streamed.filter(|s| !s.pieces.is_empty()) {
                    // No piece went out: key-up sends the whole clip, as above.
                    None => {
                        words[v + 1].push(whole_words.clone());
                        delays[v + 1].push(ms);
                    }
                    Some(s) => {
                        let (t, took, tail_ms) = decode_pieces(&mut engine, &s, args, assets)?;
                        let ready: Vec<u64> = s.pieces.iter().map(|p| p.1).collect();
                        let end_ms = clip.len() as u64 / 16;
                        words[v + 1].push(heard_words(&t, assets));
                        delays[v + 1].push(key_up_delay(&ready, &took, end_ms, tail_ms));
                        pieces[v + 1] += s.pieces.len();
                    }
                }
            }
        }
        drop(engine);
        runs.names.push(name);
        runs.words.push(words);
        runs.delays.push(delays);
        runs.pieces.push(pieces);
    }
    for line in stream_table(&runs, &args.stream) {
        println!("{line}");
    }
    println!("limit: an error every model makes is not seen");
    Ok(())
}

/// `live`, `tokens`, or a registry model id (`turbo`, `large-v3`, `tiny`) for its DTW preset.
fn parse_timing(value: &str) -> Result<BenchTiming> {
    match value {
        "live" => return Ok(BenchTiming::Live),
        "tokens" => return Ok(BenchTiming::Method(Timing::Tokens)),
        _ => {}
    }
    dtw_preset(value)
        .map(|preset| BenchTiming::Method(Timing::Dtw(preset)))
        .with_context(|| {
            format!("--timings is live, tokens, turbo, large-v3 or tiny, not {value:?}")
        })
}

/// A word's start and end in ms.
type Span = (u64, u64);

/// Longest a word may last from its start by the capped variant: a base plus a rate per letter.
const CAP_BASE_MS: u64 = 150;
const CAP_PER_CHAR_MS: u64 = 70;

/// What the timing check adds up over the records.
#[derive(Default)]
struct TimingStats {
    words: usize,
    /// `t0 <= t1 <= next t0`.
    monotone: usize,
    /// `t1` inside the clip.
    inside: usize,
    word_ms: u64,
    voiced_ms: u64,
    /// Distance from each edge of a gate pause (400 ms or more, between two voiced runs) to the
    /// nearest word boundary.
    edges: Vec<u64>,
}

/// Ms of `a` that lie inside `runs` (both sorted, `runs` not overlapping).
fn overlap_ms(a: Span, runs: &[Span]) -> u64 {
    runs.iter()
        .map(|r| a.1.min(r.1).saturating_sub(a.0.max(r.0)))
        .sum()
}

impl TimingStats {
    /// Scores the words of one clip of `clip_ms` against the gate's voiced `runs` (in ms).
    fn add(&mut self, words: &[Span], clip_ms: u64, runs: &[Span]) {
        for (i, w) in words.iter().enumerate() {
            self.words += 1;
            let next = words.get(i + 1).map_or(u64::MAX, |n| n.0);
            self.monotone += usize::from(w.0 <= w.1 && w.1 <= next);
            self.inside += usize::from(w.1 <= clip_ms);
            self.word_ms += w.1.saturating_sub(w.0);
            self.voiced_ms += overlap_ms(*w, runs);
        }
        for pair in runs.windows(2) {
            if pair[1].0 - pair[0].1 < 400 {
                continue;
            }
            for edge in [pair[0].1, pair[1].0] {
                let near = words.iter().flat_map(|w| [w.0, w.1]);
                self.edges.extend(near.map(|b| b.abs_diff(edge)).min());
            }
        }
    }

    /// One line: shares in percent, then the pause-edge median and 90th percentile.
    #[allow(clippy::cast_precision_loss, reason = "counts are tiny")]
    fn line(&mut self) -> String {
        let pct = |a: usize, b: usize| 100.0 * a as f64 / b.max(1) as f64;
        self.edges.sort_unstable();
        let edges: Vec<u128> = self.edges.iter().map(|&e| u128::from(e)).collect();
        format!(
            "words {}\tmonotone {:.1} %\tinside {:.1} %\tvoiced {:.1} %\tpause edges {}: p50 {} ms p90 {} ms",
            self.words,
            pct(self.monotone, self.words),
            pct(self.inside, self.words),
            100.0 * self.voiced_ms as f64 / self.word_ms.max(1) as f64,
            edges.len(),
            percentile(&edges, 50),
            percentile(&edges, 90),
        )
    }
}

/// Word spans in ms of a transcript; words with no time are left out (counted in the second value).
fn word_spans(t: &oxi_whisper::Transcript) -> (Vec<(Span, usize)>, usize) {
    let mut out = Vec::new();
    let mut missing = 0;
    for w in t.segments.iter().flat_map(|s| &s.words) {
        match (w.t0, w.t1) {
            (Some(a), Some(b)) => out.push(((a.0, b.0), w.text.chars().count())),
            _ => missing += 1,
        }
    }
    (out, missing)
}

/// Each word ends at most [`CAP_BASE_MS`] plus [`CAP_PER_CHAR_MS`] a letter after its start.
fn capped(words: &[(Span, usize)]) -> Vec<Span> {
    words
        .iter()
        .map(|&((a, b), n)| (a, b.min(a + CAP_BASE_MS + CAP_PER_CHAR_MS * n as u64)))
        .collect()
}

/// `--timings`: word times of the History records, by one method, scored against the gate. Read
/// only; numbers only, no text is printed.
fn run_timings(args: &Args, timing: BenchTiming) -> Result<()> {
    let records = select_records(args)?;
    let started = Instant::now();
    let mut engine = match timing {
        BenchTiming::Live => {
            let mut engine = Engine::load(&args.model, &args.gpu)?;
            engine.set_token_times(true);
            engine
        }
        BenchTiming::Method(method) => Engine::load_timing(&args.model, &args.gpu, method)?,
    };
    println!(
        "{timing:?}: loaded in {} ms on {}",
        started.elapsed().as_millis(),
        engine.info().device.as_deref().unwrap_or("CPU")
    );
    let (mut raw, mut cap) = (TimingStats::default(), TimingStats::default());
    let (mut times, mut missing, mut audio_ms) = (Vec::new(), 0, 0);
    for (n, rec) in records.iter().enumerate() {
        let Ok((mono, rate)) = read_wav_mono_f32(&rec.wav) else {
            continue;
        };
        if rate != audio::SAMPLE_RATE {
            continue;
        }
        let clip_ms = mono.len() as u64 / 16;
        let runs: Vec<Span> = audio::voiced_runs(&mono, args.audio.vad_sensitivity)
            .iter()
            .map(|r| (r.start as u64 / 16, r.end as u64 / 16))
            .collect();
        let at = Instant::now();
        let t = engine.transcribe(&mono, args.lang, "")?;
        let ms = at.elapsed().as_millis();
        let (words, miss) = word_spans(&t);
        missing += miss;
        raw.add(
            &words.iter().map(|w| w.0).collect::<Vec<_>>(),
            clip_ms,
            &runs,
        );
        cap.add(&capped(&words), clip_ms, &runs);
        times.push(ms);
        audio_ms += clip_ms;
        println!(
            "#{n}\taudio {clip_ms} ms\trun {ms} ms\twords {}\twithout time {miss}",
            words.len()
        );
    }
    times.sort_unstable();
    println!(
        "records {}\taudio {audio_ms} ms\tp50 {} ms\tp95 {} ms\twords without time {missing}",
        times.len(),
        percentile(&times, 50),
        percentile(&times, 95)
    );
    println!("raw\t{}", raw.line());
    println!("capped\t{}", cap.line());
    Ok(())
}

/// `--record <seconds> <out.wav>`: the whole argument list, nothing else. Seconds are capped
/// at the config recording limit; the path is checked before the microphone opens.
fn parse_record(args: &[String]) -> Result<(Duration, PathBuf)> {
    let [_, secs, out] = args else {
        bail!("--record takes <seconds> <out.wav>\n{USAGE}");
    };
    let max = Audio::default().max_seconds;
    let len = secs
        .parse()
        .ok()
        .filter(|s: &f64| *s > 0.0)
        .and_then(|s| Duration::try_from_secs_f64(s).ok())
        .with_context(|| format!("--record: seconds must be a positive number, got {secs:?}"))?;
    if len > Duration::from_secs(max.into()) {
        bail!("--record: at most {max} s, got {secs}");
    }
    let out = PathBuf::from(out);
    // write_wav accepts only a lowercase extension.
    if out.extension().is_none_or(|e| e != "wav") {
        bail!("--record: {} must end in .wav (lowercase)", out.display());
    }
    Ok((len, out))
}

fn record(args: &[String]) -> Result<()> {
    let (len, out) = parse_record(args)?;
    // Raw clip: the gate would cut silence and normalising would change levels.
    let opts = Audio {
        trim: false,
        normalize: false,
        ..Audio::default()
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let capture = CpalCapture::open(&opts, LevelMeter::default(), move |e| {
        let _ = tx.send(e);
    })?;
    println!(
        "recording {:.1} s from the default microphone",
        len.as_secs_f64()
    );
    // Any event ends the wait: a lost device keeps its part, a failure surfaces from `finish`.
    if let Ok(CaptureEvent::DeviceLost) = rx.recv_timeout(len) {
        eprintln!("warning: microphone lost, keeping what was captured");
    }
    let clip = capture.finish()?;
    write_wav(&out, &clip)?;
    println!(
        "{}: {} samples at {} Hz",
        out.display(),
        clip.len(),
        audio::SAMPLE_RATE
    );
    Ok(())
}

pub fn run(args: &[String]) -> Result<()> {
    if args.first().is_some_and(|a| a == "--record") {
        return record(args);
    }
    let args = parse_args(args)?;
    if args.timings.is_some() && !args.history {
        bail!("--timings needs --history");
    }
    let files = if args.history {
        Vec::new()
    } else {
        wav_files(&args.dir)?
    };
    if files.is_empty() && !args.history {
        bail!("no .wav files in {}", args.dir.display());
    }
    let assets = match &args.prompt_file {
        // Strict, unlike the daemon: a prompt file named on the command line must exist.
        Some(p) => TextAssets::with_dictionary(
            &pipeline::read_text(p)?.with_context(|| format!("read {}: not found", p.display()))?,
        ),
        None => TextAssets::default(),
    };

    if args.consensus && args.pipeline {
        return run_stream(&args, &assets);
    }
    if args.consensus {
        return run_consensus(&args, &assets);
    }
    pipeline::verify_hash(&args.model)?;
    if let Some(timing) = args.timings {
        return run_timings(&args, timing);
    }
    print_vram(&args, "before load");
    let started = Instant::now();
    let mut engine = Engine::load(&args.model, &args.gpu)?;
    let load_ms = started.elapsed().as_millis();
    print_vram(&args, "after load");
    let info = engine.info();
    println!("device: {}", info.device.as_deref().unwrap_or("CPU"));
    if let Some(w) = &info.warning {
        println!("warning: {}", strings::engine_warning(w));
    }
    if args.history {
        let ran = run_history(&args, &mut engine, &assets);
        print_vram(&args, "after run");
        return ran;
    }
    if args.ctx == Ctx::Both {
        bail!("--ctx both needs --history");
    }
    if args.ctx == Ctx::Fit {
        engine.set_bench_fit_ctx(true);
    }

    let (mut times, mut heard) = (Vec::new(), 0_usize);
    for path in &files {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let (mono, rate) = match read_wav_mono_f32(path) {
            Ok(wav) => wav,
            Err(e) => {
                // `{:#}` of an anyhow error prints the cause, which `WavError` keeps in `source`.
                println!("{name}\terror: {:#}", anyhow::Error::from(e));
                continue;
            }
        };
        let keep = mono
            .len()
            .saturating_sub(audio::samples_for(Millis(args.cut_end_ms.into()), rate));
        let clip = match audio::process(&mono[..keep], rate, &args.audio) {
            Ok(clip) => clip,
            Err(e) => {
                println!("{name}\tskipped: {e}");
                continue;
            }
        };
        let started = Instant::now();
        let transcript = engine.transcribe(&clip, args.lang, &assets.prompt)?;
        let ms = started.elapsed().as_millis();
        times.push(ms);
        let outcome = pipeline::finish(&transcript, &assets, false);
        heard += usize::from(matches!(outcome, Outcome::Text(_)));
        let text = shown(&outcome, args.no_text);
        println!("{name}\t{text}\tload {load_ms} ms\ttranscribe {ms} ms");
    }
    print_vram(&args, "after run");
    drop(engine);
    print_vram(&args, "after unload");
    if heard == 0 {
        bail!(
            "no file produced a transcript: {} skipped (unreadable, silent or nothing heard)",
            files.len()
        );
    }
    times.sort_unstable();
    println!(
        "files {}\tp50 {} ms\tp95 {} ms",
        times.len(),
        percentile(&times, 50),
        percentile(&times, 95)
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strs(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn no_text_never_hides_a_silent_file_behind_a_char_count() {
        let heard = Outcome::Text("(nothing heard)".to_owned());
        assert_eq!(shown(&heard, true), "(15 chars)");
        assert_eq!(shown(&Outcome::NothingHeard, true), "(nothing heard)");
        assert_eq!(shown(&heard, false), "(nothing heard)");
    }

    #[test]
    fn parses_flags_in_any_order() {
        let a = parse_args(&strs(&[
            "--lang",
            "ru",
            "dir",
            "--gpu",
            "Vulkan0",
            "--model",
            "m.bin",
            "--prompt-file",
            "p.txt",
        ]))
        .unwrap();
        assert_eq!(a.dir, PathBuf::from("dir"));
        assert_eq!(a.model, PathBuf::from("m.bin"));
        assert_eq!(a.gpu, DeviceChoice::Named("Vulkan0".into()));
        assert_eq!(a.lang, Language::RU);
        assert_eq!(a.prompt_file, Some(PathBuf::from("p.txt")));
        let a = parse_args(&strs(&["d", "--model", "m", "--gpu", "cpu"])).unwrap();
        assert_eq!((a.gpu, a.lang), (DeviceChoice::Cpu, Language::AUTO));
    }

    #[test]
    fn hidden_ab_flags_change_the_audio_options() {
        let a = parse_args(&strs(&["d", "--model", "m"])).unwrap();
        assert_eq!(
            (a.audio.clone(), a.cut_end_ms, a.vram),
            (Audio::default(), 0, false)
        );
        let a = parse_args(&strs(&[
            "d",
            "--model",
            "m",
            "--no-trim",
            "--no-normalize",
            "--denoise",
            "--vram",
            "--cut-end-ms",
            "300",
        ]))
        .unwrap();
        assert!(!a.audio.trim && !a.audio.normalize && a.audio.denoise && a.vram);
        assert_eq!(a.cut_end_ms, 300);
        assert!(parse_args(&strs(&["d", "--model", "m", "--cut-end-ms", "x"])).is_err());
    }

    #[test]
    fn rejects_bad_args() {
        for bad in [
            &["--model", "m"][..],
            &["d"],
            &["d", "--model"],
            &["d", "--model", "m", "--lang", "xx"],
            &["d", "--model", "m", "--bogus"],
            &["d", "e", "--model", "m"],
        ] {
            assert!(parse_args(&strs(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn record_args_need_positive_seconds_and_a_path() {
        let (len, out) = parse_record(&strs(&["--record", "2.5", "a.wav"])).unwrap();
        assert_eq!(
            (len, out),
            (Duration::from_millis(2500), PathBuf::from("a.wav"))
        );
        for bad in [
            &["--record"][..],
            &["--record", "3"],
            &["--record", "0", "a.wav"],
            &["--record", "-1", "a.wav"],
            &["--record", "x", "a.wav"],
            &["--record", "3", "a.wav", "b.wav"],
            &["--record", "1e30", "a.wav"],
            &["--record", "inf", "a.wav"],
            &["--record", "NaN", "a.wav"],
            &["--record", "3600.5", "a.wav"],
            &["--record", "3", "a.WAV"],
            &["--record", "3", "a.txt"],
            &["--record", "3", "a"],
        ] {
            assert!(parse_record(&strs(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn record_seconds_up_to_the_config_limit() {
        let (len, _) = parse_record(&strs(&["--record", "600", "a.wav"])).unwrap();
        assert_eq!(len, Duration::from_secs(600));
    }

    #[test]
    fn usage_has_no_space_runs_mid_line() {
        for line in USAGE.to_string().lines() {
            assert!(!line.trim_start().contains("   "), "{line:?}");
        }
    }

    #[test]
    fn guard_flags_parse_and_error_rates_ignore_case_and_punctuation() {
        let a = parse_args(&strs(&[
            "d",
            "--model",
            "m",
            "--history",
            "--ctx",
            "both",
            "--no-text",
            "--max-s",
            "6",
            "--limit",
            "12",
        ]))
        .unwrap();
        assert!(a.history && a.no_text && a.ctx == Ctx::Both);
        assert_eq!((a.min_s, a.max_s, a.limit), (0, 6, 12));
        assert!(parse_args(&strs(&["d", "--model", "m", "--ctx", "half"])).is_err());
        assert!(cer("Hello, World!", "hello world").abs() < f64::EPSILON);
        assert!((cer("abcd", "abxd") - 0.25).abs() < 1e-9);
        assert!((cer("abc", "") - 1.0).abs() < 1e-9);
        assert_eq!(lost_words("a b c b", "a b c b", "a c b"), 1);
        assert_eq!(lost_words("a b", "a", "a b"), 0);
    }

    #[test]
    fn percentiles_use_nearest_rank() {
        assert_eq!(percentile(&[], 50), 0);
        assert_eq!(percentile(&[7], 95), 7);
        let v: Vec<u128> = (1..=10).collect();
        assert_eq!((percentile(&v, 50), percentile(&v, 95)), (5, 10));
    }

    #[test]
    fn timing_stats_count_order_clip_voice_and_pause_edges() {
        let mut s = TimingStats::default();
        // Voice 0..900 and 1800..2300 with a 900 ms pause between; the words follow it exactly.
        s.add(
            &[(0, 500), (500, 900), (1800, 2300)],
            2400,
            &[(0, 900), (1800, 2300)],
        );
        assert_eq!((s.words, s.monotone, s.inside), (3, 3, 3));
        assert_eq!(s.voiced_ms, s.word_ms);
        assert_eq!(s.edges, [0, 0]);
        // A word that runs into the next one, and one past the end of the clip.
        let mut s = TimingStats::default();
        s.add(&[(0, 600), (500, 3000)], 2400, &[]);
        assert_eq!((s.monotone, s.inside, s.voiced_ms), (1, 1, 0));
        assert_eq!(s.edges.len(), 0);
    }

    #[test]
    fn the_capped_variant_cuts_only_long_words() {
        let words = [((0, 5000), 3), ((6000, 6200), 3)];
        assert_eq!(capped(&words), [(0, 360), (6000, 6200)]);
    }

    #[test]
    fn consensus_flags_parse_and_bands_leave_out_their_upper_end() {
        let a = parse_args(&strs(&[
            "d",
            "--history",
            "--consensus",
            "--models",
            "a.bin,b.bin,c.bin",
            "--bands",
            "2-5:17,5-15:3",
        ]))
        .unwrap();
        assert!(a.consensus);
        assert_eq!(a.models.len(), 3);
        assert_eq!(a.model, PathBuf::from("a.bin"));
        assert_eq!(a.bands, [(2, 5, 17), (5, 15, 3)]);
        for bad in ["5-2:1", "2-5", "x-5:1", "2-5:x"] {
            assert!(parse_bands(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn consensus_flags_need_each_other() {
        let ok = ["d", "--history", "--consensus", "--models", "a,b"];
        assert!(parse_args(&strs(&ok)).is_ok());
        for bad in [
            // Not a History folder: must say so, not "no .wav files".
            &["d", "--consensus", "--models", "a,b"][..],
            &["d", "--history", "--models", "a,b"],
            &["d", "--history", "--consensus"],
            &["d", "--history", "--consensus", "--models", "a"],
            &["d", "--model", "m", "--bands", "2-5:1"],
        ] {
            assert!(parse_args(&strs(bad)).is_err(), "{bad:?}");
        }
        let e = parse_args(&strs(&["d", "--consensus", "--models", "a,b"])).unwrap_err();
        assert!(e.to_string().contains("--consensus needs --history"), "{e}");
        assert!(
            parse_args(&strs(&[
                "d",
                "--model",
                "m",
                "--history",
                "--bands",
                "2-5:1"
            ]))
            .is_ok()
        );
    }

    fn runs_named(sets: &[(&str, &[&str])]) -> Runs {
        Runs {
            names: sets.iter().map(|(n, _)| (*n).to_owned()).collect(),
            words: sets
                .iter()
                .map(|(_, s)| {
                    vec![
                        s.iter()
                            .map(|w| Heard {
                                word: (*w).to_owned(),
                                p: None,
                            })
                            .collect(),
                    ]
                })
                .collect(),
            times: vec![vec![10, 20]; sets.len()],
            reference: Vec::new(),
        }
    }

    fn runs(sets: &[&[&str]]) -> Runs {
        let named: Vec<(String, &[&str])> = sets
            .iter()
            .enumerate()
            .map(|(i, s)| (format!("m{i}"), *s))
            .collect();
        runs_named(
            &named
                .iter()
                .map(|(n, s)| (n.as_str(), *s))
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn consensus_table_scores_each_model_against_the_others_and_says_which() {
        let same: &[&str] = &["a", "b", "docker"];
        // Three models: the reference is all three, so the odd one is outvoted but not alone.
        let t = consensus_table(&runs(&[same, same, &["a", "b", "podman"]]));
        assert!(t[0].contains("all 3 models"), "{}", t[0]);
        assert!(t[3].contains("\t0.00\t0/0/0\t"), "{}", t[3]);
        assert!(t[5].contains("\t33.33\t1/0/0\t"), "{}", t[5]);
        // Four models: each is scored against the other three.
        let t = consensus_table(&runs(&[same, same, same, &["a", "b", "podman"]]));
        assert!(t[0].contains("other 3 models"), "{}", t[0]);
        assert!(t[3].contains("\t0.00\t0/0/0\t"), "{}", t[3]);
        assert!(t[6].contains("\t33.33\t1/0/0\t"), "{}", t[6]);
        assert!(t[6].contains("\t1\t3\t"), "Latin errors 1 of 3: {}", t[6]);
    }

    /// A row of the table without the model name, by name.
    fn row<'a>(table: &'a [String], name: &str) -> &'a str {
        let line = table[2..]
            .iter()
            .find(|l| l.starts_with(&format!("{name}\t")))
            .unwrap();
        &line[name.len()..]
    }

    #[test]
    fn the_order_of_the_models_changes_no_score() {
        // Slot 2 is a three-way split, slot 3 a 2-1 vote: no model may win either by its place.
        let (a, b, c): (&[&str], &[&str], &[&str]) = (
            &["x", "one", "p", "docker"],
            &["x", "two", "p", "docker"],
            &["x", "three", "q", "podman"],
        );
        let fwd = consensus_table(&runs_named(&[("a", a), ("b", b), ("c", c)]));
        for order in [
            [("c", c), ("b", b), ("a", a)],
            [("b", b), ("c", c), ("a", a)],
        ] {
            let swapped = consensus_table(&runs_named(&order));
            for name in ["a", "b", "c"] {
                assert_eq!(row(&fwd, name), row(&swapped, name), "{name} {order:?}");
            }
        }
        // The three-way split is unsure for everyone and costs nobody a word error there.
        assert!(
            row(&fwd, "a").contains("\t1 (25.0 %)\t0.00\t0/0/0\t"),
            "{}",
            row(&fwd, "a")
        );
        assert!(
            row(&fwd, "c").contains("\t1 (25.0 %)\t66.67\t2/0/0\t"),
            "{}",
            row(&fwd, "c")
        );
    }

    #[test]
    fn independent_reference_flags_parse_and_need_each_other() {
        let base = ["d", "--history", "--consensus", "--models", "a,b"];
        let with = |extra: &[&str]| parse_args(&strs(&[&base[..], extra].concat()));
        let a = with(&[
            "--ids",
            "i.txt",
            "--engine-texts",
            "t",
            "--ref",
            "x,y,z",
            "--combos",
            "a+b,a+b+c",
        ])
        .unwrap();
        assert_eq!(a.ids, Some(PathBuf::from("i.txt")));
        assert_eq!(a.engine_texts, Some(PathBuf::from("t")));
        assert_eq!(a.reference, ["x", "y", "z"]);
        assert_eq!(a.combos, [["a", "b"].to_vec(), ["a", "b", "c"].to_vec()]);
        // Combinations would vote in the reference without `--ref`; a single engine is no combination.
        assert!(with(&["--combos", "a+b"]).is_err());
        assert!(with(&["--ref", "x,y", "--combos", "a"]).is_err());
        assert!(parse_args(&strs(&["d", "--model", "m", "--ref", "x,y"])).is_err());
        // `--ids` alone would score every record against an empty reference.
        assert!(parse_args(&strs(&["d", "--model", "m", "--history", "--ids", "i"])).is_err());
        // One vote is no consensus, a name twice is one vote, a voter cannot be in a combination.
        assert!(with(&["--ref", "x"]).is_err());
        assert!(with(&["--ref", "x,x"]).is_err());
        assert!(with(&["--ref", "x,y", "--combos", "x+b"]).is_err());
        assert!(with(&["--ref", "x,y", "--combos", "a+b"]).is_ok());
    }

    #[test]
    fn a_named_reference_leaves_out_the_scored_engine_and_never_the_combinations() {
        let (one, two, odd): (&[&str], &[&str], &[&str]) = (
            &["x", "docker", "run"],
            &["x", "docker", "run"],
            &["x", "podman", "run"],
        );
        let mut engines = runs_named(&[
            ("a", one),
            ("b", two),
            ("c", odd),
            ("loc", odd),
            ("loc2", odd),
        ]);
        set_reference(&mut engines, &strs(&["a", "b", "c"])).unwrap();
        // A voter in a combination would be scored against a reference that holds it.
        let voter = add_combos(&mut engines, &[vec!["loc".to_owned(), "a".to_owned()]]);
        assert!(voter.unwrap_err().to_string().contains("--ref voter"));
        add_combos(&mut engines, &[vec!["loc".to_owned(), "loc2".to_owned()]]).unwrap();
        let t = consensus_table(&engines);
        assert!(
            t[0].contains("ROVER of a, b, c (the scored one left out)"),
            "{}",
            t[0]
        );
        // `loc` is no voter: it is scored against a, b, c and is wrong once.
        assert!(
            row(&t, "loc").contains("\t33.33\t1/0/0\t"),
            "{}",
            row(&t, "loc")
        );
        // Times are summed per record (one record here: 10 + 10).
        assert!(
            row(&t, "loc+loc2").ends_with("\t20\t20"),
            "{}",
            row(&t, "loc+loc2")
        );
        assert!(set_reference(&mut engines, &strs(&["a", "nobody"])).is_err());
    }

    #[test]
    fn an_external_engine_with_the_name_of_a_model_is_an_error() {
        let one: &[&str] = &["a"];
        let mut engines = runs_named(&[("turbo", one)]);
        let heard = |t: &str| vec![rover::heard(t)];
        add_external(&mut engines, vec![("cloud".to_owned(), heard("a"))]).unwrap();
        assert_eq!(engines.names, ["turbo", "cloud"]);
        let e = add_external(&mut engines, vec![("turbo".to_owned(), heard("a"))]).unwrap_err();
        assert!(e.to_string().contains("\"turbo\""), "{e}");
    }

    /// A folder under the system temp dir that is removed when the test ends, even by a panic.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("oxi-bench-{name}-{}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn engine_texts_are_found_by_file_name_and_a_short_engine_is_left_out() {
        let dir = Scratch::new("engines");
        let ids = strs(&["2026-11-13/134501-123", "2026-11-14/090000-001"]);
        for (file, text) in [
            ("2026-11-13_134501-123.cloud.txt", "Hello, World"),
            ("2026-11-14_090000-001.cloud.txt", "again"),
            ("2026-11-13_134501-123.local-a.txt", "hello"),
            // `local-a` has no text for the second id; another record's file is no help.
            ("2026-11-15_000000-000.local-a.txt", "x"),
            ("notes.txt", "x"),
        ] {
            fs::write(dir.0.join(file), text).unwrap();
        }
        let found = external_engines(&dir.0, &ids).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, "cloud");
        let words: Vec<Vec<&str>> = found[0]
            .1
            .iter()
            .map(|r| r.iter().map(|h| h.word.as_str()).collect())
            .collect();
        assert_eq!(words, [vec!["hello", "world"], vec!["again"]]);
    }

    #[test]
    fn records_by_id_keep_the_order_and_a_missing_wav_is_an_error() {
        let dir = Scratch::new("records");
        let day = dir.0.join("2026-11-13");
        fs::create_dir_all(&day).unwrap();
        fs::write(day.join("a.wav"), b"").unwrap();
        fs::write(day.join("b.wav"), b"").unwrap();
        let ids = dir.0.join("ids.txt");
        fs::write(&ids, "2026-11-13/b\n\n 2026-11-13/a \n").unwrap();
        let got = records_by_id(&dir.0, &ids).unwrap();
        let order: Vec<&str> = got.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(order, ["2026-11-13/b", "2026-11-13/a"]);
        fs::write(&ids, "2026-11-13/a\n2026-11-13/gone\n").unwrap();
        let Err(e) = records_by_id(&dir.0, &ids) else {
            panic!("a missing wav must be an error");
        };
        assert!(e.to_string().contains("gone.wav"), "{e}");
    }

    #[test]
    fn timings_flag_takes_live_tokens_or_a_model() {
        let a = parse_args(&strs(&["d", "--model", "m", "--timings", "live"])).unwrap();
        assert_eq!(a.timings, Some(BenchTiming::Live));
        let a = parse_args(&strs(&["d", "--model", "m", "--timings", "turbo"])).unwrap();
        assert!(matches!(
            a.timings,
            Some(BenchTiming::Method(Timing::Dtw(_)))
        ));
        assert!(parse_args(&strs(&["d", "--model", "m", "--timings", "huge"])).is_err());
    }
}
