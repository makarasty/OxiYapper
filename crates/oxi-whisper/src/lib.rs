//! whisper.cpp behind one crate, so the GPU features and the slow C++ build stay
//! out of everything else. See docs/ARCHITECTURE.md, "Model lifecycle".
//!
//! One [`Engine`] is one loaded model. Dropping it is the unload.

mod device;
mod placing;
pub mod worker;

pub use placing::Placing;

use std::ffi::{CStr, c_char, c_int, c_void};
use std::io::Write;
use std::path::Path;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};

use oxi_core::config::Advanced;
use oxi_core::device::{DeviceChoice, Picked, pick};
use oxi_core::machine::EngineWarning;
use oxi_core::tuning::{self, RunParams, Sampling};
use oxi_core::types::{Language, Millis};
use whisper_rs::whisper_rs_sys as sys;
use whisper_rs::{
    DtwMode, DtwModelPreset, DtwParameters, FullParams, SamplingStrategy, WhisperContext,
    WhisperContextParameters, WhisperError, WhisperState,
};

pub use device::list_devices;

/// whisper.cpp build and CPU/GPU capability line, for `--version` style output.
pub fn system_info() -> &'static str {
    whisper_rs::print_system_info()
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The model file could not be loaded (also after the CPU retry).
    #[error("cannot load whisper model")]
    Load(#[source] WhisperError),
    /// The load failed for lack of memory (whisper.cpp said so while loading).
    #[error("out of memory")]
    OutOfMemory,
    /// Decoding or tokenizing failed.
    #[error("whisper failed")]
    Run(#[source] WhisperError),
    /// The caller's cancel flag stopped the run.
    #[error("cancelled")]
    Cancelled,
    /// The worker child process failed, ended or spoke wrongly ([`worker`]); the text is for the
    /// log and the tray reason, never dictated text.
    #[error("{0}")]
    Worker(String),
    /// The worker child took no byte of a Transcribe frame for too long (suspended or hung) and was
    /// killed. The child reads its input on a thread of its own, so this says nothing about the
    /// GPU.
    #[error("the speech engine stopped reading its input")]
    Stalled,
    /// The worker process could not be started (blocked, no memory for it): says nothing about
    /// the model file.
    #[error("the speech engine process could not start: {0}")]
    Start(String),
    /// The recording is longer than the worker takes (more than the 120-minute cap); nothing
    /// was sent and the worker is as it was.
    #[error("the recording is too long for the speech engine")]
    TooLong,
}

/// A cancel check for [`Engine::transcribe_with`].
pub type Cancel = dyn Fn() -> bool + Sync;

/// Set by the log callback when whisper.cpp or ggml reports a failed allocation.
static ALLOC_FAILED: AtomicBool = AtomicBool::new(false);

/// Does this whisper.cpp/ggml log line say an allocation failed.
fn is_alloc_failure(line: &str) -> bool {
    let line = line.to_lowercase();
    [
        "failed to allocate",
        "out of memory",
        "unable to allocate",
        "bad_alloc",
    ]
    .iter()
    .any(|needle| line.contains(needle))
}

unsafe extern "C" fn on_log(level: sys::ggml_log_level, text: *const c_char, _user: *mut c_void) {
    if text.is_null() {
        return;
    }
    // SAFETY: whisper.cpp passes a NUL-terminated line.
    let line = unsafe { CStr::from_ptr(text) }.to_string_lossy();
    if is_alloc_failure(&line) {
        ALLOC_FAILED.store(true, Ordering::Relaxed);
    }
    echo(&mut std::io::stderr(), level, &line);
}

/// What whisper.cpp's own default callback does: the line to `out`, DEBUG lines skipped. A write
/// error is ignored: `eprint!` panics on a closed stderr, and a panic here aborts the daemon.
fn echo(out: &mut impl Write, level: sys::ggml_log_level, line: &str) {
    if level != sys::ggml_log_level_GGML_LOG_LEVEL_DEBUG {
        let _ = out.write_all(line.as_bytes());
    }
}

/// Hooks the whisper.cpp log once; only loads read what it saw (one load at a time).
fn watch_logs() {
    static ONCE: Once = Once::new();
    // SAFETY: `on_log` is a valid callback for the life of the process; it ignores `user`.
    ONCE.call_once(|| unsafe { sys::whisper_log_set(Some(on_log), std::ptr::null_mut()) });
}

/// The error of a failed load: the memory one when the log said so.
fn load_error(e: WhisperError) -> Error {
    if ALLOC_FAILED.swap(false, Ordering::Relaxed) {
        Error::OutOfMemory
    } else {
        Error::Load(e)
    }
}

/// What a load ended up with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadInfo {
    /// ggml device name whisper runs on, `None` = CPU. `None` after a GPU choice is
    /// the CPU fallback: per ARCHITECTURE 8 the caller then loads with
    /// [`DeviceChoice::Cpu`] until the config or the model changes.
    pub device: Option<String>,
    /// The named GPU was gone, or GPU init failed and CPU runs instead.
    pub warning: Option<EngineWarning>,
    /// Auto loaded the compact file of the configured model in its place ([`Placing`]).
    pub twin: bool,
}

/// The named GPU was not in the list and `pick` chose automatically.
fn not_found(choice: &DeviceChoice, picked: &Picked) -> Option<EngineWarning> {
    match choice {
        DeviceChoice::Named(name) if picked.missing => {
            Some(EngineWarning::GpuNotFound { name: name.clone() })
        }
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub text: String,
    pub t0: Millis,
    pub t1: Millis,
    pub no_speech_prob: f32,
    /// The words of the segment, `p` the lowest token probability of each; times only when the
    /// engine was loaded for timings ([`Engine::load_timing`]).
    pub words: Vec<Word>,
}

/// One word of a segment: its tokens joined.
#[derive(Debug, Clone, PartialEq)]
pub struct Word {
    pub text: String,
    pub p: f32,
    /// From the start of the audio whisper got; `None` outside a timing engine.
    pub t0: Option<Millis>,
    pub t1: Option<Millis>,
}

/// How word times are made. DTW needs a context without flash attention (so never the live one);
/// `Tokens` are whisper's own token timestamps, which work with any context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Timing {
    Dtw(DtwPreset),
    Tokens,
}

/// The alignment-head table whisper.cpp has for a model family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DtwPreset {
    Tiny,
    LargeV3,
    LargeV3Turbo,
}

impl DtwPreset {
    /// The name stored in `timings.preset` of a history record.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Tiny => "tiny",
            Self::LargeV3 => "large-v3",
            Self::LargeV3Turbo => "large-v3-turbo",
        }
    }

    fn raw(self) -> DtwModelPreset {
        match self {
            Self::Tiny => DtwModelPreset::Tiny,
            Self::LargeV3 => DtwModelPreset::LargeV3,
            Self::LargeV3Turbo => DtwModelPreset::LargeV3Turbo,
        }
    }
}

/// The DTW preset of a registry model id; `None` for a custom file (and for ids without a table).
#[must_use]
pub fn dtw_preset(model_id: &str) -> Option<DtwPreset> {
    match model_id {
        "turbo" => Some(DtwPreset::LargeV3Turbo),
        // The Russian fine-tune is large-v3 with the same heads.
        "large-v3" | "podlodka" => Some(DtwPreset::LargeV3),
        "tiny" => Some(DtwPreset::Tiny),
        _ => None,
    }
}

/// One text token as the word assembly sees it. Times are 10 ms units from the audio start,
/// `None` when the engine made none.
struct Tok {
    bytes: Vec<u8>,
    p: f32,
    start: Option<i64>,
    end: Option<i64>,
}

/// A word being built: its bytes, lowest token probability, start and end.
type Raw = (Vec<u8>, f32, Option<i64>, Option<i64>);

/// Words from the text tokens of one segment (special and timestamp tokens already left out): a
/// token whose text starts with a space, or the first token, starts a word. The text is decoded
/// after the tokens are joined (a Russian letter can be split between two tokens). A word with no
/// end of its own ends where the next word starts, the last one at `seg_end`.
fn assemble(toks: &[Tok], seg_end: Option<i64>) -> Vec<Word> {
    let mut raw: Vec<Raw> = Vec::new();
    for t in toks {
        match raw.last_mut() {
            Some(w) if t.bytes.first() != Some(&b' ') => {
                w.0.extend_from_slice(&t.bytes);
                w.1 = w.1.min(t.p);
                w.3 = t.end.or(w.3);
            }
            _ => raw.push((t.bytes.clone(), t.p, t.start, t.end)),
        }
    }
    let starts: Vec<Option<i64>> = raw.iter().map(|w| w.2).collect();
    raw.into_iter()
        .enumerate()
        .filter_map(|(i, (bytes, p, t0, t1))| {
            let text = String::from_utf8_lossy(&bytes).trim().to_owned();
            if text.is_empty() {
                return None;
            }
            let next = starts.get(i + 1).copied().unwrap_or(seg_end);
            let t1 = t1.or(next);
            // A start after its own end is a bad alignment: cut it down to the end.
            let t0 = t0.zip(t1).map_or(t0, |(a, b)| Some(a.min(b)));
            Some(Word {
                text,
                p: p.clamp(0.0, 1.0),
                t0: t0.map(centis),
                t1: t1.map(centis),
            })
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Transcript {
    pub segments: Vec<Segment>,
}

pub struct Engine {
    ctx: WhisperContext,
    /// Made once per load and reused by every job.
    state: WhisperState,
    info: LoadInfo,
    /// Per-run parameters, resolved for this load's device; see [`Engine::set_advanced`].
    run: RunParams,
    on_gpu: bool,
    /// Bench only (`bench --ctx fit`): cut `audio_ctx` to the clip. Never set from config: the
    /// accuracy guard failed (repeat loops, CER 0.44 against 0.02), so the setting `Fit` stays a no-op.
    bench_fit_ctx: bool,
    /// Set by [`Engine::load_timing`]: word times are made.
    timing: Option<Timing>,
}

fn logical_threads() -> usize {
    std::thread::available_parallelism().map_or(1, usize::from)
}

fn open(
    path: &Path,
    gpu: Option<usize>,
    flash_attn: bool,
    dtw: Option<DtwPreset>,
) -> Result<(WhisperContext, WhisperState), WhisperError> {
    let mut params = WhisperContextParameters::new();
    params.use_gpu(gpu.is_some());
    params.flash_attn(flash_attn);
    if let Some(preset) = dtw {
        params.dtw_parameters(DtwParameters {
            mode: DtwMode::ModelPreset {
                model_preset: preset.raw(),
            },
            ..DtwParameters::default()
        });
    }
    if let Some(i) = gpu {
        params.gpu_device(i32::try_from(i).unwrap_or(0));
    }
    let ctx = WhisperContext::new_with_params(path, params)?;
    // The GPU backend, KV cache and compute buffers come up here, not in new_with_params.
    let state = ctx.create_state()?;
    Ok((ctx, state))
}

/// The GPU open: flash attention as asked, then one plain try when the device rejects it.
fn open_gpu(
    path: &Path,
    i: usize,
    adv: &Advanced,
) -> Result<(WhisperContext, WhisperState), WhisperError> {
    let flash = tuning::flash_attn(adv, true).unwrap_or(true);
    let opened = open(path, Some(i), flash, None);
    if flash && opened.is_err() {
        return open(path, Some(i), false, None);
    }
    opened
}

impl Engine {
    /// Load a model on the chosen device. A GPU failure (backend start, weights,
    /// KV cache or compute buffers) retries once on CPU; see [`LoadInfo::device`].
    pub fn load(path: &Path, choice: &DeviceChoice) -> Result<Self, Error> {
        Self::load_with(path, choice, &Advanced::default())
    }

    /// [`Self::load`] with the context parameters of `adv` (flash attention) and its per-run ones.
    pub fn load_with(path: &Path, choice: &DeviceChoice, adv: &Advanced) -> Result<Self, Error> {
        watch_logs();
        ALLOC_FAILED.store(false, Ordering::Relaxed);
        let devices = list_devices();
        let picked = pick(&devices, choice);
        let warning = not_found(choice, &picked);
        let gpu_err = match picked.index {
            None => {
                let flash = tuning::flash_attn(adv, false).unwrap_or(false);
                let (ctx, state) = open(path, None, flash, None).map_err(load_error)?;
                let info = LoadInfo {
                    device: None,
                    warning,
                    twin: false,
                };
                return Ok(Self::new(ctx, state, info, adv));
            }
            Some(i) if !device::gpu_starts(i) => format!("cannot start {}", devices[i].name),
            // Flash attention as asked (on by default with a GPU); a device that rejects it gets one
            // plain GPU try before the CPU retry.
            Some(i) => match open_gpu(path, i, adv) {
                Ok((ctx, state)) => {
                    let info = LoadInfo {
                        device: Some(devices[i].name.clone()),
                        warning,
                        twin: false,
                    };
                    return Ok(Self::new(ctx, state, info, adv));
                }
                // "out of memory" is the words `strings::is_out_of_memory` looks for.
                Err(_) if ALLOC_FAILED.swap(false, Ordering::Relaxed) => "out of memory".to_owned(),
                Err(e) => e.to_string(),
            },
        };
        let flash = tuning::flash_attn(adv, false).unwrap_or(false);
        let (ctx, state) = open(path, None, flash, None).map_err(load_error)?;
        let info = LoadInfo {
            device: None,
            warning: Some(EngineWarning::CpuFallback { reason: gpu_err }),
            twin: false,
        };
        Ok(Self::new(ctx, state, info, adv))
    }

    /// A second engine that makes word times (never the live one: DTW needs flash attention off,
    /// which costs 14 to 41 % of the speed). The GPU is tried once, then the CPU.
    ///
    /// # Errors
    /// The model cannot be loaded.
    pub fn load_timing(path: &Path, choice: &DeviceChoice, timing: Timing) -> Result<Self, Error> {
        watch_logs();
        ALLOC_FAILED.store(false, Ordering::Relaxed);
        let dtw = match timing {
            Timing::Dtw(preset) => Some(preset),
            Timing::Tokens => None,
        };
        let devices = list_devices();
        let gpu = pick(&devices, choice)
            .index
            .filter(|&i| device::gpu_starts(i))
            .and_then(|i| {
                let (ctx, state) = open(path, Some(i), false, dtw).ok()?;
                Some((ctx, state, Some(devices[i].name.clone())))
            });
        let (ctx, state, device) = if let Some(opened) = gpu {
            opened
        } else {
            let (ctx, state) = open(path, None, false, dtw).map_err(load_error)?;
            (ctx, state, None)
        };
        let info = LoadInfo {
            device,
            warning: None,
            twin: false,
        };
        let mut engine = Self::new(ctx, state, info, &Advanced::default());
        engine.timing = Some(timing);
        Ok(engine)
    }

    fn new(ctx: WhisperContext, state: WhisperState, info: LoadInfo, adv: &Advanced) -> Self {
        let on_gpu = info.device.is_some();
        Self {
            ctx,
            state,
            info,
            run: tuning::resolve(adv, on_gpu, logical_threads()),
            on_gpu,
            bench_fit_ctx: false,
            timing: None,
        }
    }

    /// Takes the per-run parameters of `adv` for the next jobs (flash attention is a load
    /// parameter: a change of it needs a new load).
    pub fn set_advanced(&mut self, adv: &Advanced) {
        self.run = tuning::resolve(adv, self.on_gpu, logical_threads());
    }

    /// Bench only: run the next jobs with [`fit_audio_ctx`] (see the field). The config's
    /// `audio_ctx` never reaches the decoder.
    pub fn set_bench_fit_ctx(&mut self, on: bool) {
        self.bench_fit_ctx = on;
    }

    /// Word times from whisper's own token timestamps on this (live) engine, on or off. They need no
    /// second context and work with flash attention; DTW does not, and needs [`Self::load_timing`] (an
    /// engine loaded that way keeps DTW).
    pub fn set_token_times(&mut self, on: bool) {
        if !matches!(self.timing, Some(Timing::Dtw(_))) {
            self.timing = on.then_some(Timing::Tokens);
        }
    }

    pub(crate) fn info_mut(&mut self) -> &mut LoadInfo {
        &mut self.info
    }

    pub fn info(&self) -> &LoadInfo {
        &self.info
    }

    /// Transcribe 16 kHz mono f32 samples. `prompt` may be empty.
    pub fn transcribe(
        &mut self,
        audio: &[f32],
        language: Language,
        prompt: &str,
    ) -> Result<Transcript, Error> {
        self.transcribe_with(audio, language, prompt, None, None)
    }

    /// [`Self::transcribe`] with whisper's progress (0 to 100, from the run's own thread) and a
    /// cancel check polled between decode steps (from ggml's threads, hence `Sync`); a cancelled
    /// run answers [`Error::Cancelled`].
    /// Raw callbacks on purpose: the `_safe` ones leak their closure on every call.
    pub fn transcribe_with(
        &mut self,
        audio: &[f32],
        language: Language,
        prompt: &str,
        mut progress: Option<&mut dyn FnMut(u8)>,
        cancel: Option<&Cancel>,
    ) -> Result<Transcript, Error> {
        let run = &self.run;
        let mut params = FullParams::new(match run.sampling {
            Sampling::Greedy { best_of } => SamplingStrategy::Greedy {
                best_of: c_int::from(best_of),
            },
            Sampling::Beam { beam_size } => SamplingStrategy::BeamSearch {
                beam_size: c_int::from(beam_size),
                patience: -1.0,
            },
        });
        params.set_language(Some(language.as_str()));
        // set_initial_prompt panics on NUL.
        let prompt = prompt.replace('\0', "");
        if !prompt.is_empty() {
            params.set_initial_prompt(&prompt);
        }
        params.set_n_threads(c_int::from(run.threads));
        params.set_temperature(run.temperature);
        params.set_temperature_inc(if run.temperature_fallback { 0.2 } else { 0.0 });
        params.set_no_speech_thold(run.no_speech_threshold);
        params.set_logprob_thold(run.logprob_threshold);
        params.set_entropy_thold(run.entropy_threshold);
        params.set_suppress_nst(run.suppress_non_speech);
        if let Some(ctx) = audio_ctx_override(self.bench_fit_ctx, audio.len()) {
            params.set_audio_ctx(ctx);
        }
        params.set_print_special(false);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_timestamps(false);
        if self.timing.is_some() {
            params.set_token_timestamps(true);
        }

        // SAFETY: both user pointers outlive `full` below. The progress one is used on this
        // thread only (`&mut`); the abort one is a shared `&Cancel`, which is `Sync`.
        unsafe {
            if let Some(progress) = progress.as_mut() {
                params.set_progress_callback(Some(on_progress));
                params.set_progress_callback_user_data(std::ptr::from_mut(progress).cast());
            }
            if let Some(cancel) = &cancel {
                params.set_abort_callback(Some(on_abort));
                params.set_abort_callback_user_data(std::ptr::from_ref(cancel).cast_mut().cast());
            }
        }
        let ran = self.state.full(params, audio);
        if cancel.is_some_and(|c| c()) {
            return Err(Error::Cancelled);
        }
        ran.map_err(Error::Run)?;
        let eot = self.ctx.token_eot();
        let timing = self.timing;
        let segments = self
            .state
            .as_iter()
            .map(|s| {
                let mut toks = Vec::new();
                for i in 0..s.n_tokens() {
                    let Some(tok) = s.get_token(i) else { continue };
                    // Special tokens (the language, timestamps) sit at or above end-of-text.
                    if tok.token_id() >= eot {
                        continue;
                    }
                    let d = tok.token_data();
                    let some = |t: i64| (t >= 0).then_some(t);
                    let (start, end) = match timing {
                        None => (None, None),
                        Some(Timing::Dtw(_)) => (some(d.t_dtw), None),
                        Some(Timing::Tokens) => (some(d.t0), some(d.t1)),
                    };
                    toks.push(Tok {
                        bytes: tok.to_bytes()?.to_vec(),
                        p: tok.token_probability(),
                        start,
                        end,
                    });
                }
                Ok(Segment {
                    text: s.to_str_lossy()?.into_owned(),
                    t0: centis(s.start_timestamp()),
                    t1: centis(s.end_timestamp()),
                    no_speech_prob: s.no_speech_probability(),
                    words: assemble(&toks, timing.map(|_| s.end_timestamp())),
                })
            })
            .collect::<Result<_, WhisperError>>()
            .map_err(Error::Run)?;
        Ok(Transcript { segments })
    }

    /// Tokens `text` takes in the model's vocabulary, as prompt budgeting needs.
    pub fn token_count(&self, text: &str) -> Result<usize, Error> {
        // BPE never yields more tokens than bytes.
        self.ctx
            .tokenize(text, text.len() + 1)
            .map(|t| t.len())
            .map_err(Error::Run)
    }
}

unsafe extern "C" fn on_progress(
    _ctx: *mut sys::whisper_context,
    _state: *mut sys::whisper_state,
    percent: c_int,
    user: *mut c_void,
) {
    // SAFETY: `user` is the `&mut &mut dyn FnMut(u8)` of the running `transcribe_with`.
    let progress = unsafe { &mut *user.cast::<&mut dyn FnMut(u8)>() };
    progress(u8::try_from(percent.clamp(0, 100)).unwrap_or(100));
}

unsafe extern "C" fn on_abort(user: *mut c_void) -> bool {
    // SAFETY: `user` is the `&&Cancel` of the running `transcribe_with`.
    let cancel = unsafe { &*user.cast::<&Cancel>() };
    cancel()
}

/// The `audio_ctx` to force: only for the bench's Fit, never from config.
fn audio_ctx_override(bench_fit: bool, samples: usize) -> Option<c_int> {
    bench_fit.then(|| fit_audio_ctx(samples)).flatten()
}

/// Encoder frames for a clip of `samples` (16 kHz) under the bench's Fit: 50 frames a second
/// plus 96 of headroom, up to a multiple of 64, at least 256. `None` = the full 1500-frame window
/// (from 1280 up there is nothing left to save, and a clip over 30 s needs the whole window).
pub fn fit_audio_ctx(samples: usize) -> Option<c_int> {
    let frames = samples.div_ceil(320) + 96;
    let ctx = frames.next_multiple_of(64).max(256);
    if ctx >= 1280 {
        None
    } else {
        c_int::try_from(ctx).ok()
    }
}

/// whisper.cpp timestamps are in 10 ms units.
fn centis(t: i64) -> Millis {
    Millis(u64::try_from(t).unwrap_or(0) * 10)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_missing_named_gpu_warns() {
        let picked = |warns: bool| Picked {
            index: None,
            missing: warns,
        };
        let named = DeviceChoice::Named("Vulkan3".into());
        assert_eq!(
            not_found(&named, &picked(true)),
            Some(EngineWarning::GpuNotFound {
                name: "Vulkan3".into()
            })
        );
        assert_eq!(not_found(&named, &picked(false)), None);
        assert_eq!(not_found(&DeviceChoice::Auto, &picked(false)), None);
    }

    #[test]
    fn allocation_failures_are_told_from_other_log_lines() {
        for (line, want) in [
            (
                "ggml_backend_cpu_buffer_type_alloc_buffer: failed to allocate buffer of size 3000000000",
                true,
            ),
            ("Vulkan: Out of Memory", true),
            ("whisper_init_state: kv self size = 83.89 MB", false),
        ] {
            assert_eq!(is_alloc_failure(line), want, "{line}");
        }
    }

    /// A stderr that is gone (closed pipe) must not panic the log callback.
    struct Closed;
    impl Write for Closed {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
    }

    #[test]
    fn log_echo_skips_debug_and_survives_a_closed_stderr() {
        echo(
            &mut Closed,
            sys::ggml_log_level_GGML_LOG_LEVEL_INFO,
            "info\n",
        );
        let mut out = Vec::new();
        echo(
            &mut out,
            sys::ggml_log_level_GGML_LOG_LEVEL_DEBUG,
            "debug\n",
        );
        echo(&mut out, sys::ggml_log_level_GGML_LOG_LEVEL_WARN, "warn\n");
        assert_eq!(out, b"warn\n");
    }

    /// Needs `OXI_TINY_MODEL` and `OXI_JFK_WAV` (the transcribe tests' inputs); skips without.
    /// Also the timing check: three plain and three hooked runs, interleaved, printed.
    #[test]
    fn progress_and_cancel_on_a_real_model_and_what_they_cost() {
        let (Some(model), Some(wav)) = (
            std::env::var_os("OXI_TINY_MODEL"),
            std::env::var_os("OXI_JFK_WAV"),
        ) else {
            eprintln!("skipped: set OXI_TINY_MODEL and OXI_JFK_WAV");
            return;
        };
        let (audio, _) = oxi_platform::wav::read_wav_mono_f32(Path::new(&wav)).unwrap();
        let mut engine = Engine::load(Path::new(&model), &DeviceChoice::Cpu).unwrap();
        let ms = |f: &mut dyn FnMut()| {
            let t = std::time::Instant::now();
            f();
            t.elapsed().as_millis()
        };
        let (mut plain, mut hooked) = (Vec::new(), Vec::new());
        let mut seen = Vec::new();
        let never = || false;
        for _ in 0..3 {
            plain.push(ms(&mut || {
                engine.transcribe(&audio, Language::EN, "").unwrap();
            }));
            seen.clear();
            hooked.push(ms(&mut || {
                let mut on = |p| seen.push(p);
                engine
                    .transcribe_with(&audio, Language::EN, "", Some(&mut on), Some(&never))
                    .unwrap();
            }));
        }
        eprintln!("plain {plain:?} ms, with progress+abort {hooked:?} ms, progress {seen:?}");
        assert!(
            !seen.is_empty()
                && seen.windows(2).all(|w| w[0] <= w[1])
                && seen[seen.len() - 1] <= 100
        );
        let always = || true;
        let r = engine.transcribe_with(&audio, Language::EN, "", None, Some(&always));
        assert!(matches!(r, Err(Error::Cancelled)));
        // The engine still works after a cancel.
        engine.transcribe(&audio, Language::EN, "").unwrap();
    }

    #[test]
    fn fit_audio_ctx_table() {
        let secs = |s: usize| s * 16_000;
        for (samples, want) in [
            (0, Some(256)),
            (secs(1), Some(256)),
            (secs(5), Some(384)),
            (secs(10), Some(640)),
            (secs(20), Some(1152)),
            (secs(24), None),
            (secs(31), None),
        ] {
            assert_eq!(fit_audio_ctx(samples), want, "{samples} samples");
        }
    }

    #[test]
    fn only_the_bench_forces_audio_ctx() {
        assert_eq!(audio_ctx_override(false, 16_000), None);
        assert_eq!(audio_ctx_override(true, 16_000), Some(256));
        assert_eq!(audio_ctx_override(true, 31 * 16_000), None);
    }

    fn tok(text: &str, p: f32, start: Option<i64>, end: Option<i64>) -> Tok {
        Tok {
            bytes: text.as_bytes().to_vec(),
            p,
            start,
            end,
        }
    }

    #[test]
    fn words_start_at_a_space_and_keep_the_lowest_probability() {
        let toks = [
            tok("При", 0.9, None, None),
            tok("вет", 0.4, None, None),
            tok(",", 0.8, None, None),
            tok(" мир", 0.95, None, None),
            tok(" ", 0.99, None, None),
        ];
        let words = assemble(&toks, None);
        let got: Vec<_> = words.iter().map(|w| (w.text.as_str(), w.p)).collect();
        assert_eq!(got, [("Привет,", 0.4), ("мир", 0.95)]);
        assert!(words.iter().all(|w| w.t0.is_none() && w.t1.is_none()));
    }

    #[test]
    fn a_letter_split_between_two_tokens_is_joined_before_decoding() {
        // "я" is 0xD1 0x8F: one token holds each byte.
        let toks = [
            Tok {
                bytes: vec![b' ', 0xD1],
                p: 0.7,
                start: None,
                end: None,
            },
            Tok {
                bytes: vec![0x8F],
                p: 0.6,
                start: None,
                end: None,
            },
        ];
        let words = assemble(&toks, None);
        assert_eq!(words.len(), 1);
        assert_eq!(words[0].text, "я");
    }

    #[test]
    fn dtw_starts_give_each_word_the_next_start_as_its_end() {
        let toks = [
            tok("a", 1.0, Some(10), None),
            tok(" b", 1.0, Some(40), None),
            tok(" c", 1.0, Some(90), None),
        ];
        let w = assemble(&toks, Some(120));
        let times: Vec<_> = w.iter().map(|w| (w.t0, w.t1)).collect();
        assert_eq!(
            times,
            [
                (Some(Millis(100)), Some(Millis(400))),
                (Some(Millis(400)), Some(Millis(900))),
                (Some(Millis(900)), Some(Millis(1200))),
            ]
        );
    }

    #[test]
    fn token_ends_win_and_a_start_past_its_end_is_cut_down() {
        let toks = [
            tok("a", 1.0, Some(10), Some(30)),
            tok(" b", 1.0, Some(50), Some(40)),
        ];
        let w = assemble(&toks, None);
        assert_eq!((w[0].t0, w[0].t1), (Some(Millis(100)), Some(Millis(300))));
        assert_eq!((w[1].t0, w[1].t1), (Some(Millis(400)), Some(Millis(400))));
    }

    #[test]
    fn presets_follow_the_model_family() {
        assert_eq!(dtw_preset("turbo"), Some(DtwPreset::LargeV3Turbo));
        assert_eq!(dtw_preset("podlodka"), Some(DtwPreset::LargeV3));
        assert_eq!(dtw_preset("custom"), None);
    }

    #[test]
    fn centis_to_millis() {
        assert_eq!(centis(150), Millis(1500));
        assert_eq!(centis(-3), Millis(0));
    }
}
