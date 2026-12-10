//! Whisper worker: load, unload, transcribe (ARCHITECTURE section 8).
//!
//! Obeys the coordinator's commands in order. The state machine decides when a model is stale
//! (Unload, then Preload); a `Config` alone never unloads or reloads. Dictated text and audio
//! never reach a log: only lengths, kinds and model names do.

use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use oxi_core::audio::{self, AudioError};
use oxi_core::config::{Advanced, Audio, Config, PasteMode, PromptSource};
use oxi_core::device::DeviceChoice;
use oxi_core::history::HistoryId;
use oxi_core::ipc::{
    DeleteResult, Push, TestFailure, TestOutcome, Words, WordsFailure, WordsResult,
};
use oxi_core::machine::{
    EngineWarning, Event, JobId, MachineConfig, ModelFailure, ModelIdentity, Phase, PhaseCell,
};
use oxi_core::models;
use oxi_core::overlay::{learn, learn_first, realtime_factor, transcribe_est};
use oxi_core::paste::Profile;
use oxi_core::paths::Layout;
use oxi_core::strings;
use oxi_core::text::{Outcome, TextOptions};
use oxi_core::tuning::{self, SettingsSet};
use oxi_core::types::Language;
use oxi_whisper::worker::{Client, Memory, MemoryHook};
use oxi_whisper::{Cancel, LoadInfo, Placing, Transcript};

use super::cmd::{Inbox, Streamed, TestJob, WhisperCmd};
use super::io;
use super::ipc::{Origin, Pushes};
use crate::pipeline::{self, ResolvedModel, TextAssets};

mod child;

/// A dictation of at least this long (ms) with fewer characters per second than [`SPARSE_CPS`]
/// logs a warning: whisper may have dropped most of it (counts only).
const SPARSE_MIN_MS: u64 = 5000;
const SPARSE_CPS: u64 = 5;

/// A learned speed's key: model file and the device name the engine runs on (`None` is CPU).
type SpeedKey = (String, Option<String>);

/// The registry id of the compact file a load took in place of `entry`'s model, when the child says
/// it did; `None` for a custom model, which has no compact file.
fn twin_loaded(twin: bool, entry: Option<&'static models::ModelEntry>) -> Option<&'static str> {
    twin.then(|| entry.and_then(|e| models::compact_of(e.id)))
        .flatten()
        .map(|e| e.id)
}

/// Keeps the lowest scale (the fastest run) seen for `key`.
fn keep_best(best: &mut Vec<(SpeedKey, f32)>, key: &SpeedKey, scale: f32) {
    match best.iter_mut().find(|(k, _)| k == key) {
        Some((_, kept)) => *kept = kept.min(scale),
        None => best.push((key.clone(), scale)),
    }
}

/// A finished dictation: the text, whisper's words, the parts held back.
type Transcribed = (
    String,
    Vec<oxi_core::history::Word>,
    Vec<oxi_core::history::HeldPart>,
);

/// What a run reports and obeys: whisper's progress, and a check that stops it.
struct Hooks<'a> {
    progress: &'a mut dyn FnMut(u8),
    cancel: Option<&'a Cancel>,
}

/// One loaded model; a [`Client`] of the whisper child process in the daemon, a fake in the tests.
trait Recognizer {
    fn info(&self) -> &LoadInfo;
    /// False once the engine was killed for not answering (a hung worker): it is to be dropped.
    fn alive(&self) -> bool {
        true
    }
    /// Takes the per-run engine parameters for the next run.
    fn set_advanced(&mut self, _: &Advanced) {}
    /// Makes the next runs give word times (whisper's token timestamps), or stops that.
    fn set_token_times(&mut self, _: bool) {}
    fn transcribe(
        &mut self,
        samples: &[f32],
        language: Language,
        prompt: &str,
        hooks: Hooks<'_>,
    ) -> anyhow::Result<Transcript>;
}

/// Where the progress of the run in hand goes.
#[derive(Clone)]
enum Tap {
    None,
    /// A dictation: to the coordinator, and the run stops when every job is cancelled.
    Job(JobId),
    /// A piece of a recording still going: no progress (the pill shows the recording); it stops
    /// like a job when every job is cancelled, and when its flag says the recording was
    /// cancelled or joined to a continuation.
    Piece(std::sync::Arc<std::sync::atomic::AtomicBool>),
    /// A recognition test: to the settings window as `TestProgress`.
    Test {
        id: u32,
        origin: Origin,
        reply: Pushes,
    },
}

/// The failure a failed model load is: memory, an engine process that would not start, or a
/// model that cannot be used.
fn load_failure(e: &anyhow::Error) -> ModelFailure {
    match e.downcast_ref::<oxi_whisper::Error>() {
        Some(oxi_whisper::Error::OutOfMemory) => ModelFailure::OutOfMemory,
        Some(oxi_whisper::Error::Start(_)) => ModelFailure::EngineStart,
        _ => ModelFailure::Bad,
    }
}

/// The worker process could not be started: not a GPU failure, so no CPU retry and no pin.
fn start_failed(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<oxi_whisper::Error>(),
        Some(oxi_whisper::Error::Start(_))
    )
}

/// The recording is longer than the worker takes; the worker was not touched.
fn was_too_long(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<oxi_whisper::Error>(),
        Some(oxi_whisper::Error::TooLong)
    )
}

fn was_stalled(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<oxi_whisper::Error>(),
        Some(oxi_whisper::Error::Stalled)
    )
}

fn was_cancelled(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<oxi_whisper::Error>(),
        Some(oxi_whisper::Error::Cancelled)
    )
}

impl Recognizer for Client {
    fn info(&self) -> &LoadInfo {
        Client::info(self)
    }

    fn alive(&self) -> bool {
        Client::is_alive(self)
    }

    fn set_advanced(&mut self, adv: &Advanced) {
        Client::set_advanced(self, adv);
    }

    fn set_token_times(&mut self, on: bool) {
        Client::set_token_times(self, on);
    }

    fn transcribe(
        &mut self,
        samples: &[f32],
        language: Language,
        prompt: &str,
        hooks: Hooks<'_>,
    ) -> anyhow::Result<Transcript> {
        Ok(Client::transcribe(
            self,
            samples,
            language,
            prompt,
            hooks.progress,
            hooks.cancel,
        )?)
    }
}

/// Starts the worker thread. It starts on the default config; the coordinator sends the active
/// one first (`Coordinator::new`). Returns when `rx` closes.
pub fn spawn(
    rx: Receiver<WhisperCmd>,
    inbox: Sender<Inbox>,
    layout: Layout,
    phase: PhaseCell,
) -> std::io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("whisper".into())
        .spawn(move || {
            // The model lives in a child process that ends with the `Client`: the daemon itself
            // never loads ggml or a GPU driver.
            let tell = inbox.clone();
            let load = |path: &Path,
                        choice: &DeviceChoice,
                        adv: &Advanced,
                        placing: Option<Placing>|
             -> anyhow::Result<Client> {
                let child =
                    child::start_worker().map_err(|e| oxi_whisper::worker::start_error(&e))?;
                // The child waits for the OS to change the graphics memory of an Auto-placed model
                // (a budget cut while it sits on a card, room back while it runs off one); its
                // word reaches the machine, which frees the model once idle (the child exits, and
                // the next key-down places it again).
                let on_low: MemoryHook = Box::new({
                    let tell = tell.clone();
                    move |told| {
                        let event = match told {
                            Memory::Low {
                                budget_mib,
                                need_mib,
                            } => {
                                tracing::warn!(
                                    "graphics memory budget fell to {budget_mib} MiB, the model needs {need_mib} MiB: freeing it"
                                );
                                Event::GraphicsMemoryLow
                            }
                            Memory::Room { free_mib, need_mib } => {
                                tracing::info!(
                                    "graphics memory is free again ({free_mib} MiB, the full model needs {need_mib} MiB): placing the model again"
                                );
                                Event::GraphicsMemoryRoom
                            }
                        };
                        let _ = tell.send(Inbox::Event(event));
                    }
                });
                Ok(Client::load(
                    child,
                    path,
                    choice,
                    adv,
                    placing,
                    Some(on_low),
                )?)
            };
            let mut worker = Worker::new(load, inbox, layout, phase);
            while let Some(cmd) = worker.next_cmd(&rx) {
                worker.handle(cmd);
            }
        })
}

/// `Status.backend` while no model is loaded (the coordinator's value before the first load).
pub(super) const NO_BACKEND: &str = "none";
/// Why the GPU is off after its engine process stopped twice in one job.
const GPU_DIED_TWICE: &str = "the GPU engine process stopped twice";
/// How long a model only a test asked for stays with no further test request.
const TEST_MODEL_IDLE: Duration = Duration::from_secs(60);

struct Worker<R, L> {
    load: L,
    inbox: Sender<Inbox>,
    layout: Layout,
    /// The machine's phase: a queued test must not run in front of a dictation.
    phase: PhaseCell,
    cfg: Config,
    assets: TextAssets,
    loaded: Option<R>,
    /// The settings of the last load, which are `loaded`'s while it is there.
    loaded_for: Option<ModelIdentity>,
    /// `loaded` came from a recognition test.
    test_loaded: bool,
    /// When the last recognition test ended.
    last_test: Instant,
    /// A test of a model that is not the configured one is running: what its load says about
    /// the device must not reach `Status`, which describes the configured model.
    quiet: bool,
    /// Why the GPU is off: set once a CPU load after a GPU failure succeeded, cleared when the
    /// model or device setting changes. Loads go to CPU while set.
    cpu_reason: Option<String>,
    /// The last `Inbox::EngineWarning` sent.
    reported: Option<EngineWarning>,
    /// Where the progress of the running job or test goes.
    tap: Tap,
    /// How much slower (or faster) than the first-guess fit each model ran on its device here,
    /// dictations and tests alike, for the estimate a test or History run starts its bar with.
    speeds: Vec<(SpeedKey, f32)>,
    /// The lowest (fastest) scale of any run per model file and device this session, which is what
    /// Auto is told ([`Worker::placing`]): a single slow run must not decide the placement.
    best: Vec<(SpeedKey, f32)>,
    /// The run in hand is a word-times run ([`Worker::word_times`]); a dictation never is.
    want_times: bool,
    /// The model the next `Preload` loads (`UseModel`, from the app in front at key-down).
    next_model: Option<String>,
    /// What the dictation in hand uses of the user's text files (its profile).
    uses: Uses,
    /// App or language models that failed to load since the last `Config`: the main model
    /// stands in without trying them again at every dictation (d04-fix 1).
    failed: Vec<String>,
    /// Registry id of the compact file `loaded` was made from when Auto took it in place of the
    /// configured model; its speeds are the compact file's own.
    twin: Option<&'static str>,
    /// The pieces of the recording being spoken, until its job (ROADMAP R7.3).
    stream: Option<Stream>,
    /// Text put after the dictionary in the prompt of the next run: the pieces before it.
    carry: String,
}

/// The pieces of one recording decoded so far (ROADMAP R7.3), joined, until its job.
struct Stream {
    session: u64,
    /// The model they ran on; a job on another model runs whole.
    model: String,
    transcript: Transcript,
    pieces: usize,
    /// Where the next piece starts in the job's clip: the pieces are that clip cut in order.
    at_ms: u64,
    /// Every piece so far was decoded.
    ok: bool,
}

impl Stream {
    /// Adds a piece's transcript, its times moved to where the piece sits in the clip (pause
    /// punctuation and the held parts read them).
    fn add(&mut self, mut t: Transcript) {
        let at = self.at_ms;
        for seg in &mut t.segments {
            seg.t0.0 += at;
            seg.t1.0 += at;
            for w in &mut seg.words {
                for m in [&mut w.t0, &mut w.t1].into_iter().flatten() {
                    m.0 += at;
                }
            }
        }
        self.transcript.segments.extend(t.segments);
    }

    /// Whisper's text so far, the prompt context of the next piece.
    fn text(&self) -> String {
        self.transcript
            .segments
            .iter()
            .map(|s| s.text.as_str())
            .collect()
    }
}

/// Which of the user's text files a dictation uses; a test uses both.
#[derive(Debug, Clone, Copy)]
struct Uses {
    dictionary: bool,
    replacements: bool,
}

impl Uses {
    const ALL: Self = Self {
        dictionary: true,
        replacements: true,
    };
}

impl<R, L> Worker<R, L>
where
    R: Recognizer,
    L: FnMut(&Path, &DeviceChoice, &Advanced, Option<Placing>) -> anyhow::Result<R>,
{
    fn new(load: L, inbox: Sender<Inbox>, layout: Layout, phase: PhaseCell) -> Self {
        let assets = TextAssets::load(&layout);
        Self {
            load,
            inbox,
            layout,
            phase,
            cfg: Config::default(),
            assets,
            loaded: None,
            loaded_for: None,
            test_loaded: false,
            last_test: Instant::now(),
            quiet: false,
            cpu_reason: None,
            reported: None,
            tap: Tap::None,
            speeds: Vec::new(),
            best: Vec::new(),
            want_times: false,
            next_model: None,
            uses: Uses::ALL,
            failed: Vec::new(),
            twin: None,
            stream: None,
            carry: String::new(),
        }
    }

    /// When a model only a test asked for is due to go; `None` while there is none.
    fn test_deadline(&self) -> Option<Instant> {
        (self.test_loaded && self.loaded.is_some()).then(|| self.last_test + TEST_MODEL_IDLE)
    }

    /// The next command, or `TestDone` once a test-only model has sat idle for too long. `None`
    /// when `rx` closed.
    fn next_cmd(&self, rx: &Receiver<WhisperCmd>) -> Option<WhisperCmd> {
        let Some(deadline) = self.test_deadline() else {
            return rx.recv().ok();
        };
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(cmd) => Some(cmd),
            Err(RecvTimeoutError::Timeout) => Some(WhisperCmd::TestDone),
            Err(RecvTimeoutError::Disconnected) => None,
        }
    }

    /// One command. The machine counts a model loaded until it is told otherwise, so a command that
    /// leaves no dictation model in memory (a Config that changes flash attention, a test of another
    /// model, an engine that died or was killed) ends with `Event::ModelDropped`, whatever path
    /// emptied the place: the next key-down then preloads instead of the job loading after the
    /// key-up. An explicit Unload, a test model's idle end and a delete are the machine's own and say
    /// nothing (a delete tells `ModelFailed`).
    fn handle(&mut self, cmd: WhisperCmd) {
        let ordered = matches!(
            cmd,
            WhisperCmd::Unload | WhisperCmd::TestDone | WhisperCmd::DeleteModel { .. }
        );
        let held = self.holds_dictation_model();
        self.run_cmd(cmd);
        if held && !ordered && !self.holds_dictation_model() {
            let _ = self.inbox.send(Inbox::Event(Event::ModelDropped));
        }
    }

    fn run_cmd(&mut self, cmd: WhisperCmd) {
        match cmd {
            WhisperCmd::UseModel(id) => {
                self.adopt_test_model();
                // A model not on disk never drops the loaded one: the job falls back to it.
                let id = self.usable(id);
                if self.loaded.is_some() && self.holds_other(&id) {
                    // Another model is in memory: load this one now, while the user speaks
                    // (arch-plan 9.2). The machine counts a model as loaded already; a failure
                    // is the dictation's, told at its transcription.
                    if self.on_model(&id, |w| w.ensure_loaded(None)).is_err() {
                        self.remember_failed(&id);
                    }
                } else {
                    self.next_model = Some(id);
                }
            }
            WhisperCmd::Preload => {
                self.adopt_test_model();
                let id = self
                    .next_model
                    .take()
                    .map_or_else(|| self.cfg.model.id.clone(), |id| self.usable(id));
                let mut loaded = self.on_model(&id, |w| w.ensure_loaded(None));
                if loaded.is_err() && id != self.cfg.model.id {
                    // An app's model that cannot load is that app's problem: the machine counts
                    // the configured model, and the job tells the fallback (`transcribe`).
                    self.remember_failed(&id);
                    loaded = self.ensure_loaded(None);
                }
                let event = match loaded {
                    Ok(()) => Event::ModelLoaded,
                    Err(failure) => Event::ModelFailed(failure),
                };
                let _ = self.inbox.send(Inbox::Event(event));
            }
            WhisperCmd::Unload => self.unload(),
            WhisperCmd::DeleteModel { id, reply } => {
                let result = self.delete_model(&id);
                reply.send(Push::ModelDeleted { id, result });
            }
            WhisperCmd::Test(job) => {
                let TestJob {
                    id,
                    set,
                    language,
                    samples,
                    origin,
                    reply,
                } = job;
                if let Some(record) = reply.words_for().cloned() {
                    // The player's word times: its own answer, no `TestResult`.
                    self.words_run(id, &record, &samples, &reply);
                    return;
                }
                let outcome = if self.phase.load() == Phase::Idle {
                    self.tap = Tap::Test {
                        id,
                        origin,
                        reply: reply.clone(),
                    };
                    let outcome = self.test(&samples, origin, &set, language);
                    self.tap = Tap::None;
                    outcome
                } else {
                    TestOutcome::Failed {
                        why: TestFailure::Busy,
                    }
                };
                self.last_test = Instant::now();
                reply.send(Push::TestResult { id, outcome });
            }
            WhisperCmd::TestDone => {
                if self.test_loaded {
                    self.unload();
                }
            }
            WhisperCmd::Transcribe {
                job,
                samples,
                profile,
                streamed,
            } => self.dictate(job, &samples, &profile, streamed.as_ref()),
            WhisperCmd::Piece {
                session,
                samples,
                profile,
                dropped,
            } => self.piece(session, &samples, &profile, dropped),
            WhisperCmd::Config(cfg) => self.config(*cfg),
            WhisperCmd::ReloadAssets => self.assets = TextAssets::load(&self.layout),
        }
    }

    /// A new active config.
    fn config(&mut self, cfg: Config) {
        if MachineConfig::from(&cfg).model != self.identity() {
            self.cpu_reason = None;
            if self.loaded.is_none() {
                self.report(None);
            }
        }
        // Flash attention is a context parameter: the next job loads the model again,
        // but only when what it resolves to on the loaded device differs.
        if let Some(engine) = &self.loaded {
            let on_gpu = engine.info().device.is_some();
            let resolved =
                |c: &Config| tuning::flash_attn(&c.model.advanced, on_gpu).unwrap_or(false);
            if resolved(&cfg) != resolved(&self.cfg) {
                self.loaded = None;
                self.loaded_for = None;
            }
        }
        self.cfg = cfg;
        self.assets = TextAssets::load(&self.layout);
        // Pieces decoded before a new dictionary or model setting are not joined to a
        // tail decoded after it: that job runs whole.
        self.stream = None;
        // A new config may fix a model (re-downloaded, another device): try them again.
        self.failed.clear();
    }

    /// A piece of the recording of capture `session`, decoded while the person goes on speaking
    /// (ROADMAP R7.3), with the text of its earlier pieces after the dictionary in the prompt.
    /// A piece that fails (no model, a dead engine, a cancel) marks the recording: its job then
    /// runs whole, and its failure is told there, once.
    fn piece(
        &mut self,
        session: u64,
        samples: &[f32],
        profile: &Profile,
        dropped: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) {
        let model = self.usable(profile.model.clone());
        let mut stream = match self.stream.take() {
            Some(s) if s.session == session => s,
            _ => Stream {
                session,
                model: model.clone(),
                transcript: Transcript::default(),
                pieces: 0,
                at_ms: 0,
                ok: true,
            },
        };
        let started = Instant::now();
        if stream.ok && stream.model == model && !dropped.load(Ordering::Acquire) {
            self.tap = Tap::Piece(dropped);
            self.carry = stream.text();
            let got = self.with_profile(profile, &model, |w| w.recognise(samples));
            self.carry.clear();
            self.tap = Tap::None;
            match got {
                Ok(Some(t)) => stream.add(t),
                _ => stream.ok = false,
            }
        } else {
            stream.ok = false;
        }
        stream.pieces += 1;
        let audio_ms = oxi_core::stats::audio_length(samples.len()).0;
        stream.at_ms += audio_ms;
        // Lengths only, never the text (AGENTS.md rule 5).
        let took_ms = started.elapsed().as_millis();
        let (piece, ok) = (stream.pieces, stream.ok);
        tracing::info!(session, piece, ok, audio_ms, took_ms, "piece transcribed");
        self.stream = Some(stream);
    }

    /// The transcript of a job: its pieces (decoded while it was spoken) and the tail, when every
    /// piece came through on the model in use (`cfg.model.id` here); else the whole clip.
    fn recognise_job(
        &mut self,
        samples: &[f32],
        streamed: Option<&Streamed>,
    ) -> Result<Option<Transcript>, ModelFailure> {
        let stream = self.stream.take();
        let Some((s, mut stream)) = streamed.zip(stream).filter(|(s, st)| {
            st.ok
                && st.session == s.session
                && st.pieces == s.pieces
                && st.model == self.cfg.model.id
        }) else {
            return self.recognise(samples);
        };
        if !s.tail.is_empty() {
            self.carry = stream.text();
            let tail = self.recognise(&s.tail);
            self.carry.clear();
            match tail? {
                Some(t) => stream.add(t),
                None => return Ok(None),
            }
        }
        tracing::info!(pieces = s.pieces, "joined the pieces and the tail");
        Ok(Some(stream.transcript))
    }

    /// One dictation job, as its profile says; answers `Inbox::Transcribed`.
    fn dictate(
        &mut self,
        job: JobId,
        samples: &[f32],
        profile: &Profile,
        streamed: Option<&Streamed>,
    ) {
        self.tap = Tap::Job(job);
        let started = Instant::now();
        let text = self.transcribe(samples, profile, streamed);
        self.tap = Tap::None;
        // Lengths only, never the text (AGENTS.md rule 5).
        let audio_ms = oxi_core::stats::audio_length(samples.len()).0;
        let took_ms = started.elapsed().as_millis();
        match &text {
            Ok(Some((t, _, _))) => {
                let chars = t.chars().count();
                tracing::info!(?job, audio_ms, took_ms, chars, "transcription done");
            }
            Ok(None) => tracing::info!(?job, took_ms, "transcription failed or cut"),
            Err(why) => tracing::info!(?job, ?why, "transcription had no model"),
        }
        let (text, words, held) = text
            .unwrap_or_else(|failure| {
                // First, so the machine leaves Loaded before this job ends: the jobs queued
                // behind it are not dispatched to a model that is not there, one notice.
                let _ = self.inbox.send(Inbox::Event(Event::ModelFailed(failure)));
                None
            })
            .map_or((None, None, None), |(t, w, h)| (Some(t), Some(w), Some(h)));
        let words = words.unwrap_or_default();
        let held = held.unwrap_or_default();
        let _ = self.inbox.send(Inbox::Transcribed {
            job,
            text,
            words,
            held,
        });
    }

    /// Deletes the files of registry model `id`. A model this worker holds is unloaded first,
    /// so its file is not open; the coordinator refused the request while a job runs.
    fn delete_model(&mut self, id: &str) -> DeleteResult {
        let Some(entry) = models::find(id) else {
            return DeleteResult::Failed {
                message: "unknown model".into(),
            };
        };
        if self.loaded_for.as_ref().is_some_and(|i| i.file == id) {
            self.unload();
        } else if self.loaded.is_some() && self.twin == Some(id) {
            // The compact file Auto loaded in place of the configured model is the one in use: it
            // cannot be deleted under the child, and the machine still counts a model loaded.
            self.unload();
            let _ = self.inbox.send(Inbox::Event(Event::ModelDropped));
        }
        // A deleted file is not a failed one: the next download starts clean.
        self.failed.retain(|f| f != id);
        let result = io::delete_model(&self.layout.models_dir(), entry);
        if matches!(result, DeleteResult::Done { .. }) && self.cfg.model.id == id {
            // The machine still counts the model as loaded: without this a dictation records,
            // then fails after the release instead of being refused at chord-down.
            let _ = self
                .inbox
                .send(Inbox::Event(Event::ModelFailed(ModelFailure::Missing)));
        }
        result
    }

    /// A dictation model (not a test's) is in memory: what the machine counts as loaded.
    fn holds_dictation_model(&self) -> bool {
        self.loaded.is_some() && !self.test_loaded
    }

    fn unload(&mut self) {
        // The child exits with its model: its memory, its GPU device and its driver DLLs go.
        self.loaded = None;
        self.test_loaded = false;
        self.send_backend(NO_BACKEND.into());
        // A pinned CPU fallback still holds for the next load: keep saying so (no
        // tray flicker around each idle unload).
        if self.cpu_reason.is_none() {
            self.report(None);
        }
    }

    /// The settings a load would use now.
    fn identity(&self) -> ModelIdentity {
        MachineConfig::from(&self.cfg).model
    }

    /// A dictation keeps what a test left loaded only when that is the configured model, on the
    /// configured device.
    fn adopt_test_model(&mut self) {
        if std::mem::take(&mut self.test_loaded) && self.loaded_for != Some(self.identity()) {
            self.loaded = None;
        }
    }

    /// One recognition test run on `samples`. The audio stays in memory all the way: it is
    /// handed to whisper as a slice (`Recognizer::transcribe`), no temp file exists.
    fn test(
        &mut self,
        samples: &[f32],
        origin: Origin,
        set: &SettingsSet,
        language: Language,
    ) -> TestOutcome {
        if samples.is_empty() {
            return TestOutcome::Failed {
                why: TestFailure::NoAudio,
            };
        }
        // A stored recording went through gain, denoise, trim and normalise when the app saved it:
        // doing it again would double the gain.
        let processed;
        let clip: &[f32] = if origin.is_stored_audio() {
            samples
        } else {
            let opts = Audio {
                normalize: set.normalize,
                denoise: set.denoise,
                trim: set.trim,
                ..self.cfg.audio.clone()
            };
            let mut done = audio::process(samples, audio::SAMPLE_RATE, &opts);
            if origin.is_from_history() && matches!(done, Err(AudioError::NothingHeard)) {
                // The gate may miss a quiet word, and History keeps such a recording to be heard
                // again: send it whole instead of answering "nothing heard" a second time. A
                // Test-page clip of silence stays silence: whisper would invent a phrase.
                let whole = Audio {
                    trim: false,
                    ..opts
                };
                done = audio::process(samples, audio::SAMPLE_RATE, &whole);
            }
            processed = match done {
                Ok(clip) => clip,
                Err(AudioError::NothingHeard | AudioError::MicSilence) => {
                    return TestOutcome::Heard {
                        text: String::new(),
                        ms: 0,
                    };
                }
                Err(e) => {
                    tracing::warn!("recognition test audio failed: {e}");
                    return TestOutcome::Failed {
                        why: TestFailure::Failed,
                    };
                }
            };
            &processed
        };
        // The existing load and retry paths run on the set's model, then the config comes back.
        // A GPU failure of another model says nothing about the configured one: no CPU pin.
        let (active, pin) = (self.cfg.model.clone(), self.cpu_reason.clone());
        self.cfg.model.id.clone_from(&set.model);
        self.cfg.model.language = language;
        if self.loaded_for != Some(self.identity()) {
            self.loaded = None;
        }
        if self.loaded.is_none() {
            self.test_loaded = true;
        }
        self.quiet = set.model != active.id;
        let outcome = self.run_test(clip);
        self.quiet = false;
        if set.model != active.id {
            self.cpu_reason = pin;
        }
        self.cfg.model = active;
        outcome
    }

    fn run_test(&mut self, clip: &[f32]) -> TestOutcome {
        let model_failed = |failure| TestOutcome::Failed {
            why: match failure {
                ModelFailure::Missing => TestFailure::ModelMissing,
                ModelFailure::Bad => TestFailure::ModelBad,
                ModelFailure::OutOfMemory | ModelFailure::EngineStart => TestFailure::Failed,
            },
        };
        if let Err(failure) = self.ensure_loaded(None) {
            return model_failed(failure);
        }
        let started = Instant::now();
        let transcript = self.recognise(clip);
        let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        match transcript {
            Ok(Some(transcript)) => {
                // A Transcribe again keeps these words with its text (`HistorySetText`).
                let again =
                    matches!(&self.tap, Tap::Test { origin, .. } if origin.is_from_history());
                if let Tap::Test { id, reply, .. } = &self.tap
                    && again
                {
                    reply.send(Push::HistoryRunWords {
                        id: *id,
                        words: Words(super::history::words_of(&transcript)),
                    });
                }
                // Transcribe again is the user asking for this clip: the hallucination checks
                // take nothing out of it.
                let mut opts = self.text_options(false, clip.len());
                opts.again = again;
                TestOutcome::Heard {
                    text: self.final_text(&transcript, &opts).0,
                    ms,
                }
            }
            Ok(None) => TestOutcome::Failed {
                why: TestFailure::Failed,
            },
            Err(failure) => model_failed(failure),
        }
    }

    /// The word-times run of History record `record` (`clip` is its audio): the times go into the
    /// record, and the window gets the words with them, or why it gets none.
    fn words_run(&mut self, run: u32, record: &HistoryId, clip: &[f32], reply: &Pushes) {
        // As a test run: a model loaded for it is a test's, dropped after the idle limit (arch-plan
        // 8.3); a model a dictation or a test left loaded keeps what it was.
        if self.loaded_for != Some(self.identity()) {
            self.loaded = None;
        }
        self.test_loaded |= self.loaded.is_none();
        self.tap = Tap::Test {
            id: run,
            origin: Origin::History,
            reply: reply.clone(),
        };
        let ran = if reply.words_stopped() {
            Err(TestFailure::Busy)
        } else {
            self.word_times(clip)
        };
        self.tap = Tap::None;
        self.last_test = Instant::now();
        let unavailable = |why| WordsResult::Unavailable { why };
        let result = match ran {
            Ok(transcript) => self.store_words(record, &transcript),
            Err(TestFailure::Busy) => WordsResult::Busy,
            Err(TestFailure::ModelMissing | TestFailure::ModelBad) => {
                unavailable(WordsFailure::ModelMissing)
            }
            Err(TestFailure::NoAudio) => unavailable(WordsFailure::NoAudio),
            Err(TestFailure::Failed) => unavailable(WordsFailure::Failed),
        };
        reply.send(Push::HistoryWords {
            run,
            id: record.clone(),
            result,
        });
    }

    /// Writes the timed words of `transcript` into record `record`; no times is a failure.
    fn store_words(&self, record: &HistoryId, transcript: &Transcript) -> WordsResult {
        let words = super::history::words_of(transcript);
        let failed = WordsResult::Unavailable {
            why: WordsFailure::Failed,
        };
        if !words.iter().any(|w| w.t0.is_some()) {
            return failed;
        }
        let dir = oxi_core::history::folder(&self.cfg.history, &self.layout.history_dir());
        let how = super::history::timings_of(oxi_whisper::Timing::Tokens, &self.cfg.model.id);
        match super::history::store_timed_words(&dir, record, words.clone(), how) {
            Ok(()) => WordsResult::Ready {
                words: Words(words),
                timed: true,
            },
            Err(e) => {
                tracing::warn!(kind = ?e.kind(), "word times not stored");
                failed
            }
        }
    }

    /// Word times of `clip`, a stored (already processed) recording, from token timestamps of
    /// the configured model, in the slot of a test: the live engine, flash attention as it is.
    /// The times are on for this run only, so a dictation after it never pays for them. A
    /// dictation goes first (arch-plan 8.3): one under way, or one that starts during the
    /// run (which then stops), answers `Busy`.
    fn word_times(&mut self, clip: &[f32]) -> Result<Transcript, TestFailure> {
        if self.phase.load() != Phase::Idle {
            return Err(TestFailure::Busy);
        }
        self.want_times = true;
        let ran = self.ensure_loaded(None).map(|()| self.recognise(clip));
        self.want_times = false;
        if let Some(engine) = self.loaded.as_mut() {
            engine.set_token_times(false);
        }
        let stopped = matches!(&self.tap, Tap::Test { reply, .. } if reply.words_stopped());
        match ran {
            Ok(Ok(Some(transcript))) => Ok(transcript),
            Ok(Ok(None)) if stopped || self.phase.load() != Phase::Idle => Err(TestFailure::Busy),
            Ok(Ok(None)) => Err(TestFailure::Failed),
            Ok(Err(failure)) | Err(failure) => Err(match failure {
                ModelFailure::Missing => TestFailure::ModelMissing,
                ModelFailure::Bad => TestFailure::ModelBad,
                ModelFailure::OutOfMemory | ModelFailure::EngineStart => TestFailure::Failed,
            }),
        }
    }

    /// Loads the configured model unless one is loaded (the state machine unloads a stale one)
    /// and reports what the load says about the device; a failed load clears the warning.
    /// `gpu_failed`: the GPU just failed mid-job for this reason, so load on CPU now.
    fn ensure_loaded(&mut self, gpu_failed: Option<String>) -> Result<(), ModelFailure> {
        if self.loaded.is_some() {
            return Ok(());
        }
        let warning = self.load_model(gpu_failed);
        if warning.is_err() {
            // Nothing is loaded: do not leave the last model's device in Status.
            self.send_backend(NO_BACKEND.into());
        }
        self.report(warning.clone().unwrap_or(None));
        warning.map(drop)
    }

    fn load_model(
        &mut self,
        gpu_failed: Option<String>,
    ) -> Result<Option<EngineWarning>, ModelFailure> {
        let models_dir = self.layout.models_dir();
        let model = pipeline::resolve_model(&self.cfg.model, &models_dir)?;
        pipeline::verify_stamped(&model, &models_dir)?;
        let mut reason = gpu_failed.or_else(|| self.cpu_reason.clone());
        // A pinned CPU after a failure and a named device are never second-guessed: only Auto is
        // placed, by the child, which alone reads the graphics memory (its DLLs go with it).
        let placing = (reason.is_none() && self.cfg.model.gpu == DeviceChoice::Auto)
            .then(|| self.placing(&model, &models_dir));
        let placed = placing.is_some();
        let choice = if reason.is_some() {
            DeviceChoice::Cpu
        } else {
            self.cfg.model.gpu.clone()
        };
        let adv = self.cfg.model.advanced.clone();
        let engine = match (self.load)(&model.path, &choice, &adv, placing) {
            Ok(engine) => engine,
            Err(e) if choice != DeviceChoice::Cpu && !start_failed(&e) => {
                tracing::warn!("model load on the GPU failed ({e:#}), retrying on CPU");
                reason = Some(e.to_string());
                (self.load)(&model.path, &DeviceChoice::Cpu, &adv, None).map_err(|e| {
                    tracing::warn!("model load on CPU failed: {e:#}");
                    load_failure(&e)
                })?
            }
            Err(e) => {
                tracing::warn!("model load failed: {e:#}");
                return Err(load_failure(&e));
            }
        };
        let info = engine.info();
        let device = info.device.clone().unwrap_or_else(|| "cpu".into());
        self.send_backend(device);
        // The engine's own GPU-to-CPU retry pins CPU too; CPU with no GPU to fail is no warning.
        if reason.is_none()
            && let Some(EngineWarning::CpuFallback { reason: why }) = &info.warning
        {
            reason = Some(why.clone());
        }
        // `AutoPlaced` comes from the child when Auto took the processor or the compact file for
        // lack of graphics memory: not a failure, so it pins nothing and the next load decides
        // again.
        let warning = match &reason {
            Some(why) => Some(EngineWarning::CpuFallback {
                reason: why.clone(),
            }),
            None => info.warning.clone(),
        };
        if let Some(w) = &warning {
            tracing::warn!("{}", strings::engine_warning(w));
        }
        // The named GPU is not in the list the daemon holds: ask a child again at the next call.
        if matches!(warning, Some(EngineWarning::GpuNotFound { .. })) {
            child::forget_devices();
        }
        self.twin = twin_loaded(info.twin, model.entry);
        // A failure of a placed load is no verdict on the card: the memory moves (a game
        // allocated between the read and the upload), and SPEC says the next load decides again.
        // A card that failed mid-job (`gpu_failed`) and a pinned choice stay pinned.
        self.cpu_reason = if placed { None } else { reason };
        self.loaded = Some(engine);
        self.loaded_for = Some(self.identity());
        Ok(warning)
    }

    /// What the child needs to place an Auto load that only this side knows: the compact file when
    /// it is on disk with a trusted stamp (never hashed here: a gigabyte for a file that may not be
    /// used), and the speeds learned this session for the configured model on each device. Kept in
    /// memory only: a speed is the machine's state of the day (a game, a thermal limit), and no
    /// file of the app holds such data.
    fn placing(&self, model: &ResolvedModel, models_dir: &Path) -> Placing {
        let twin = model
            .entry
            .and_then(|e| models::compact_of(e.id))
            .filter(|e| matches!(models::status(e, models_dir), models::ModelStatus::Ready))
            .map(|e| models_dir.join(e.file_name));
        let file = self.identity().file;
        // The best run of the session, not the last: a run while a game held the card at 100 %
        // must not keep Auto on the processor for good, with the card never timed again.
        let speeds = self
            .best
            .iter()
            .filter(|((f, _), _)| *f == file)
            .map(|((_, device), scale)| (device.clone(), realtime_factor(*scale)))
            .collect();
        Placing { twin, speeds }
    }

    fn send_backend(&self, device: String) {
        if !self.quiet {
            let _ = self.inbox.send(Inbox::Backend(device));
        }
    }

    /// Sends `warning` when it differs from the last one sent.
    fn report(&mut self, warning: Option<EngineWarning>) {
        if !self.quiet && warning != self.reported {
            self.reported.clone_from(&warning);
            let _ = self.inbox.send(Inbox::EngineWarning(warning));
        }
    }

    /// Runs `f` with model `id` as the configured one: a model loaded for another file is
    /// dropped first (the unload policy is the machine's and is not touched), and `id` is put
    /// back after. What stays loaded is what `loaded_for` says.
    fn on_model<T>(&mut self, id: &str, f: impl FnOnce(&mut Self) -> T) -> T {
        if self.loaded.is_some() && self.holds_other(id) {
            self.loaded = None;
        }
        let active = std::mem::replace(&mut self.cfg.model.id, id.to_owned());
        let pin = self.cpu_reason.clone();
        let out = f(self);
        // A GPU failure of an app's model says nothing about the configured one: its CPU pin
        // goes, like a test's (review d04 #2).
        if active != id {
            self.cpu_reason = pin;
        }
        self.cfg.model.id = active;
        out
    }

    /// `id`, or the configured model when `id` is another model that is not on disk (no hash,
    /// no load: a stamp and a file check). A rule or language entry naming a model that was
    /// never downloaded must not stop dictation (review d04-profiles item 1).
    fn usable(&self, id: String) -> String {
        if id == self.cfg.model.id {
            return id;
        }
        if self.failed.contains(&id) {
            return self.cfg.model.id.clone();
        }
        let model = oxi_core::config::Model {
            id: id.clone(),
            ..self.cfg.model.clone()
        };
        let dir = self.layout.models_dir();
        let on_disk = pipeline::resolve_model(&model, &dir).is_ok_and(|m| {
            m.entry.is_none_or(|e| {
                matches!(
                    models::status(e, &dir),
                    models::ModelStatus::Ready | models::ModelStatus::NeedsHash
                )
            })
        });
        if on_disk {
            id
        } else {
            tracing::warn!(model = %id, main = %self.cfg.model.id, "app model not on disk, using the main model");
            self.cfg.model.id.clone()
        }
    }

    /// Model `id` (not the configured one) failed to load: [`Worker::usable`] skips it until
    /// the next `Config`.
    fn remember_failed(&mut self, id: &str) {
        if id != self.cfg.model.id && !self.failed.iter().any(|f| f == id) {
            self.failed.push(id.to_owned());
        }
    }

    /// What is loaded is another file than model `id` would be.
    fn holds_other(&mut self, id: &str) -> bool {
        let active = std::mem::replace(&mut self.cfg.model.id, id.to_owned());
        let file = self.identity().file;
        self.cfg.model.id = active;
        self.loaded_for.as_ref().is_some_and(|l| l.file != file)
    }

    /// Runs `f` as the dictation's `profile` says: `model`, its language, dictionary, replace
    /// rules and pause punctuation stand in for the configured ones, and are put back after.
    fn with_profile<T>(
        &mut self,
        profile: &Profile,
        model: &str,
        f: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let language = std::mem::replace(&mut self.cfg.model.language, profile.language);
        let pause = std::mem::replace(
            &mut self.cfg.text.pause_punctuation,
            profile.text.pause_punctuation,
        );
        self.uses = Uses {
            dictionary: profile.dictionary,
            replacements: profile.replacements,
        };
        let out = self.on_model(model, f);
        self.uses = Uses::ALL;
        self.cfg.text.pause_punctuation = pause;
        self.cfg.model.language = language;
        out
    }

    /// `Ok(Some(""))` is nothing heard, `Ok(None)` a whisper failure, `Err` no model to run. The
    /// text comes with whisper's words and their confidence, and the parts the confidence filter
    /// held back, for the history entry. A profile model that cannot be used gives way to the
    /// configured one, and the machine hears of it (`Event::ModelFellBack`), never `ModelFailed`.
    fn transcribe(
        &mut self,
        samples: &[f32],
        profile: &Profile,
        streamed: Option<&Streamed>,
    ) -> Result<Option<Transcribed>, ModelFailure> {
        self.adopt_test_model();
        let main = self.cfg.model.id.clone();
        let model = self.usable(profile.model.clone());
        let run = |w: &mut Self| {
            Ok(w.recognise_job(samples, streamed)?.map(|t| {
                let mut opts = profile.text.clone();
                opts.clip_ms = Some(oxi_core::stats::audio_length(samples.len()).0);
                // A held part needs a history entry to live in. This config waits for idle, so
                // an invention is always held: the coordinator drops it when no entry is written.
                opts.can_hold = w.cfg.history.enabled;
                opts.hold_invented = true;
                let (text, held) = w.final_text(&t, &opts);
                (text, super::history::words_of(&t), held)
            }))
        };
        let mut out = self.with_profile(profile, &model, run);
        let mut fell_back = model != profile.model;
        if let Err(why) = &out
            && model != main
        {
            tracing::warn!(model = %model, ?why, "app model failed to load, using the main model");
            self.remember_failed(&model);
            out = self.with_profile(profile, &main, run);
            fell_back = true;
        }
        if fell_back {
            let _ = self
                .inbox
                .send(Inbox::Event(Event::ModelFellBack(profile.model.clone())));
        }
        out
    }

    /// `Ok(None)` is a whisper failure, `Err` no model to run.
    fn recognise(&mut self, samples: &[f32]) -> Result<Option<Transcript>, ModelFailure> {
        self.ensure_loaded(None)?;
        let mut respawned = false;
        let transcript = loop {
            let e = match self.run(samples) {
                Ok(t) => break t,
                Err(e) => e,
            };
            if was_cancelled(&e) {
                // A worker killed for ignoring the cancel is not kept for the next job.
                if self.loaded.as_ref().is_some_and(|engine| !engine.alive()) {
                    self.loaded = None;
                }
                return Ok(None);
            }
            // The child was killed for reading nothing (suspended, hung). It reads requests on a
            // thread of its own, so this is no verdict on the GPU: no retry (the wait was long),
            // no pin; the next job starts a fresh child.
            if was_stalled(&e) {
                tracing::warn!("the speech engine stopped reading its input, dropping it");
                self.loaded = None;
                return Ok(None);
            }
            // Not the engine's fault, and nothing was sent: it stays loaded, on its device.
            if was_too_long(&e) {
                tracing::warn!("recording too long for the speech engine");
                return Ok(None);
            }
            // A child that died or was killed (ggml-vulkan exits the process on a lost device, so
            // the GPU's own failure often looks like this): one fresh child on the same device runs
            // the job again. A second death on a GPU is the GPU's verdict: this job on CPU, then
            // CPU until a config change. On the CPU the job fails.
            if self.loaded.as_ref().is_some_and(|engine| !engine.alive()) {
                let on_gpu = self
                    .loaded
                    .take()
                    .is_some_and(|engine| engine.info().device.is_some());
                if !respawned {
                    respawned = true;
                    tracing::warn!("the speech engine process died ({e:#}), starting a new one");
                    self.ensure_loaded(None)?;
                    continue;
                }
                if !on_gpu {
                    tracing::warn!("transcription failed, the worker died again: {e:#}");
                    return Ok(None);
                }
                tracing::warn!("the GPU engine process stopped twice, retrying on CPU");
                self.ensure_loaded(Some(GPU_DIED_TWICE.into()))?;
                match self.run(samples) {
                    Ok(t) => break t,
                    Err(e) => {
                        tracing::warn!("transcription failed: {e:#}");
                        self.drop_if_dead();
                        return Ok(None);
                    }
                }
            }
            let on_gpu = self
                .loaded
                .take()
                .is_some_and(|engine| engine.info().device.is_some());
            if !on_gpu {
                tracing::warn!("transcription failed: {e:#}");
                return Ok(None);
            }
            // ARCHITECTURE 11 item 25: this job again on CPU, then CPU until a config change.
            tracing::warn!("transcription on the GPU failed ({e:#}), retrying on CPU");
            self.ensure_loaded(Some(e.to_string()))?;
            match self.run(samples) {
                Ok(t) => break t,
                Err(e) => {
                    tracing::warn!("transcription failed: {e:#}");
                    self.drop_if_dead();
                    return Ok(None);
                }
            }
        };
        Ok(Some(transcript))
    }

    /// An engine whose process is gone is not kept for the next job.
    fn drop_if_dead(&mut self) {
        if self.loaded.as_ref().is_some_and(|engine| !engine.alive()) {
            self.loaded = None;
        }
    }

    /// The `[text]` options for a clip of `samples`; nothing held (`can_hold` false).
    fn text_options(&self, trailing_space: bool, samples: usize) -> TextOptions {
        let mut opts = TextOptions::from_config(&self.cfg.text, trailing_space);
        // A typed line break would send a message; the clipboard keeps it. A clipboard paste
        // that ends up typed (an app rule, a clipboard that cannot be saved) turns it into a
        // space in the paste worker (`paste::type_text`), never an Enter.
        opts.newlines_allowed = self.cfg.paste.mode == PasteMode::Clipboard;
        opts.clip_ms = Some(oxi_core::stats::audio_length(samples).0);
        opts
    }

    /// Empty when nothing is left to paste.
    fn final_text(
        &self,
        transcript: &Transcript,
        opts: &TextOptions,
    ) -> (String, Vec<oxi_core::history::HeldPart>) {
        let text = &self.cfg.text;
        let audio_ms = opts.clip_ms.unwrap_or(0);
        let bare;
        let assets = if self.uses.replacements {
            &self.assets
        } else {
            // No replace rules for this app: the same assets without them.
            bare = TextAssets::default();
            &bare
        };
        let done = pipeline::finish_with(transcript, assets, text, opts);
        let chars = match &done.outcome {
            Outcome::Text(t) => t.chars().count(),
            Outcome::NothingHeard => 0,
        };
        // Counts only, never the text (AGENTS.md rule 5).
        tracing::info!(
            segments = transcript.segments.len(),
            dropped_hallucination = done.dropped_hallucination,
            dropped_implausible = done.dropped_implausible,
            held = done.held.len(),
            chars,
            "text pipeline"
        );
        if audio_ms >= SPARSE_MIN_MS && (chars as u64) * 1000 < audio_ms * SPARSE_CPS {
            tracing::warn!(audio_ms, chars, "sparse transcript");
        }
        let ms = |t: oxi_core::types::Millis| u32::try_from(t.0).unwrap_or(u32::MAX);
        let held = done
            .held
            .iter()
            .map(|h| oxi_core::history::HeldPart {
                text: h.text.clone(),
                t0: ms(h.t0),
                t1: ms(h.t1),
                why: h.why,
            })
            .collect();
        match done.outcome {
            Outcome::Text(text) => (text, held),
            Outcome::NothingHeard => (String::new(), held),
        }
    }

    /// The speed is kept per model file and the device that RUNS it (the engine's, not the
    /// configured one): after a GPU failure the CPU timings are CPU's.
    fn speed_key(&self) -> Option<SpeedKey> {
        let configured = &self.loaded_for.as_ref()?.file;
        let file = self.twin.map_or_else(|| configured.clone(), str::to_owned);
        Some((file, self.loaded.as_ref()?.info().device.clone()))
    }

    fn run(&mut self, samples: &[f32]) -> anyhow::Result<Transcript> {
        let key = self.speed_key();
        let scale = key
            .as_ref()
            .and_then(|k| self.speeds.iter().find(|(m, _)| m == k))
            .map_or(1.0, |(_, s)| *s);
        let engine = self
            .loaded
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("no model loaded"))?;
        let tap = self.tap.clone();
        let inbox = self.inbox.clone();
        let phase = self.phase.clone();
        let audio_ms = samples.len() as u64 * 1000 / u64::from(audio::SAMPLE_RATE);
        if let Tap::Test { id, reply, .. } = &tap {
            // The window's bar starts from this, before whisper says anything.
            let est = transcribe_est(audio_ms, scale).0;
            reply.send(Push::TestProgress {
                id: *id,
                percent: 0,
                est_ms: Some(u32::try_from(est).unwrap_or(u32::MAX)),
            });
        }
        let mut progress = |percent: u8| match &tap {
            Tap::None | Tap::Piece(_) => {}
            Tap::Job(job) => {
                let _ = inbox.send(Inbox::Progress { job: *job, percent });
            }
            Tap::Test { id, reply, .. } => {
                reply.send(Push::TestProgress {
                    id: *id,
                    percent,
                    est_ms: None,
                });
            }
        };
        // Every job cancelled leaves the phase Idle; a test only runs while it is Idle already. A
        // timing run stops for a dictation (it leaves Idle) and when the window stops it.
        let is_job = matches!(self.tap, Tap::Job(_) | Tap::Piece(_));
        let timing = self.want_times;
        let stop = match &tap {
            Tap::Test { reply, .. } => reply.words_stop().cloned(),
            Tap::Piece(dropped) => Some(dropped.clone()),
            _ => None,
        };
        let cancel = move || {
            let idle = phase.load() == Phase::Idle;
            let stopped = stop.as_ref().is_some_and(|s| s.load(Ordering::Acquire));
            // `stopped` of a job is a piece whose recording was cancelled or joined.
            if is_job {
                idle || stopped
            } else {
                timing && (!idle || stopped)
            }
        };
        let hooks = Hooks {
            progress: &mut progress,
            cancel: Some(&cancel),
        };
        engine.set_advanced(&self.cfg.model.advanced);
        // Pause punctuation reads the word times; they cost nothing while it is off.
        engine.set_token_times(self.want_times || self.cfg.text.pause_punctuation);
        let dictionary = if self.uses.dictionary {
            self.assets.prompt.as_str()
        } else {
            ""
        };
        let mut prompt = tuning::prompt(&self.cfg.model.advanced, dictionary);
        // "None" is the person's choice of no prompt at all: no earlier text either.
        if !self.carry.is_empty() && self.cfg.model.advanced.prompt_source() != PromptSource::None {
            prompt = oxi_core::dictionary::piece_prompt(&prompt, &self.carry);
        }
        let started = Instant::now();
        let transcript = engine.transcribe(samples, self.cfg.model.language, &prompt, hooks);
        if transcript.is_ok()
            && let Some(key) = key
        {
            let took = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            keep_best(&mut self.best, &key, learn_first(audio_ms, took));
            match self.speeds.iter_mut().find(|(m, _)| *m == key) {
                Some((_, s)) => *s = learn(*s, audio_ms, took),
                None => self.speeds.push((key, learn_first(audio_ms, took))),
            }
        }
        transcript
    }
}

pub(super) use child::{list_devices, refresh_devices};

#[cfg(test)]
mod tests;
