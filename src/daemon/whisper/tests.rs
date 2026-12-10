use std::cell::{Cell, RefCell};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{Receiver, channel};

use oxi_core::machine::JobId;
use oxi_core::paths::{BaseDirs, Os, layout};
use oxi_core::types::Millis;
use oxi_whisper::{Engine, Segment};

use super::*;
use crate::daemon::ipc::Origin;

fn hid(id: &str) -> HistoryId {
    HistoryId::parse(id).unwrap()
}
use crate::log::scratch::{fake_model, scratch_dir};

/// The in-process engine, for the one test that runs a real model through the worker (the
/// daemon itself only ever runs a `Client` of the whisper child).
impl Recognizer for Engine {
    fn info(&self) -> &LoadInfo {
        Engine::info(self)
    }

    fn set_advanced(&mut self, adv: &Advanced) {
        Engine::set_advanced(self, adv);
    }

    fn set_token_times(&mut self, on: bool) {
        Engine::set_token_times(self, on);
    }

    fn transcribe(
        &mut self,
        samples: &[f32],
        language: Language,
        prompt: &str,
        hooks: Hooks<'_>,
    ) -> anyhow::Result<Transcript> {
        Ok(Engine::transcribe_with(
            self,
            samples,
            language,
            prompt,
            Some(hooks.progress),
            hooks.cancel,
        )?)
    }
}

/// What a fake load was asked for, and what its engine does.
#[derive(Clone)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent failure switches of a test fake"
)]
struct Script {
    calls: Rc<RefCell<Vec<DeviceChoice>>>,
    /// Loads on any device other than CPU fail.
    gpu_load_fails: bool,
    /// Loads of this model file on any device other than CPU fail.
    gpu_fails_on: Option<&'static str>,
    /// Loads of this model file fail on every device.
    fails_on: Option<&'static str>,
    /// Loads on CPU fail.
    cpu_load_fails: bool,
    /// Loads on CPU fail the way whisper says memory ran out.
    cpu_oom: bool,
    /// `LoadInfo.warning` of a GPU engine (a named device gone).
    load_warning: Option<EngineWarning>,
    /// The first transcription on a GPU engine fails.
    gpu_run_fails: bool,
    /// A GPU request is answered by an engine on CPU (the real `Engine::load` fallback).
    silent_cpu: bool,
    /// No GPU at all (CPU-only build): a GPU request runs on CPU with no warning.
    no_gpu: bool,
    /// The worker process cannot be started: every load fails with `Error::Start`.
    start_fails: bool,
    /// Every run is refused as longer than the engine takes.
    run_too_long: bool,
    /// An engine that is cancelled does not answer in time: it is killed (`alive` false).
    hang_on_cancel: bool,
    /// How many runs (across engines, in order) end with the engine process dead: the pipe breaks.
    deaths: Rc<Cell<u32>>,
    /// How many runs end with the child killed for taking no byte of the frame (`Error::Stalled`).
    stalls: Rc<Cell<u32>>,
    /// The samples every fake engine was handed, in order.
    heard: Rc<RefCell<Vec<Vec<f32>>>>,
    /// A dictation starts (this phase leaves Idle) in the middle of every run.
    overtake: Rc<RefCell<Option<PhaseCell>>>,
    /// What every fake engine hears.
    said: &'static str,
    /// Where the fake child puts an Auto load that came with a `Placing`; `None` is the card.
    auto: Option<Auto>,
    /// The `Placing` of every load, in order.
    placings: Rc<RefCell<Vec<Option<Placing>>>>,
    /// The prompt of every run, in order.
    prompts: Rc<RefCell<Vec<String>>>,
}

/// What the child's placing did: the processor or the compact file, with its note.
#[derive(Clone, Copy)]
struct Auto {
    on_cpu: bool,
    twin: bool,
    note: &'static str,
}

type Loader =
    Box<dyn FnMut(&Path, &DeviceChoice, &Advanced, Option<Placing>) -> anyhow::Result<Fake>>;
type TestWorker = Worker<Fake, Loader>;

#[allow(
    clippy::struct_excessive_bools,
    reason = "independent failure switches of a test fake"
)]
struct Fake {
    gpu: bool,
    info: LoadInfo,
    fail_run: bool,
    heard: Rc<RefCell<Vec<Vec<f32>>>>,
    /// Word times are on.
    times: bool,
    overtake: Rc<RefCell<Option<PhaseCell>>>,
    said: &'static str,
    prompts: Rc<RefCell<Vec<String>>>,
    run_too_long: bool,
    hang_on_cancel: bool,
    deaths: Rc<Cell<u32>>,
    stalls: Rc<Cell<u32>>,
    /// Killed for not answering a cancel, or its process died.
    dead: bool,
}

impl Recognizer for Fake {
    fn info(&self) -> &LoadInfo {
        &self.info
    }
    fn alive(&self) -> bool {
        !self.dead
    }
    fn set_token_times(&mut self, on: bool) {
        self.times = on;
    }
    fn transcribe(
        &mut self,
        samples: &[f32],
        _: Language,
        prompt: &str,
        hooks: Hooks<'_>,
    ) -> anyhow::Result<Transcript> {
        self.heard.borrow_mut().push(samples.to_vec());
        self.prompts.borrow_mut().push(prompt.to_owned());
        (hooks.progress)(40);
        if let Some(phase) = &*self.overtake.borrow() {
            phase.store(Phase::Recording);
        }
        if hooks.cancel.is_some_and(|cancel| cancel()) {
            self.dead = self.hang_on_cancel;
            return Err(oxi_whisper::Error::Cancelled.into());
        }
        if self.run_too_long {
            return Err(oxi_whisper::Error::TooLong.into());
        }
        if self.stalls.get() > 0 {
            self.stalls.set(self.stalls.get() - 1);
            self.dead = true;
            return Err(oxi_whisper::Error::Stalled.into());
        }
        if self.deaths.get() > 0 {
            self.deaths.set(self.deaths.get() - 1);
            self.dead = true;
            return Err(oxi_whisper::Error::Worker("whisper worker ended".into()).into());
        }
        if self.fail_run && self.gpu {
            anyhow::bail!("device lost");
        }
        Ok(Transcript {
            segments: vec![Segment {
                text: format!(" {} ", self.said),
                t0: Millis(0),
                t1: Millis(1),
                no_speech_prob: 0.0,
                words: vec![oxi_whisper::Word {
                    text: "hello".into(),
                    p: 0.9,
                    t0: self.times.then_some(Millis(100)),
                    t1: self.times.then_some(Millis(400)),
                }],
            }],
        })
    }
}

impl Script {
    fn new() -> Self {
        Self {
            calls: Rc::default(),
            gpu_load_fails: false,
            gpu_fails_on: None,
            fails_on: None,
            cpu_load_fails: false,
            cpu_oom: false,
            load_warning: None,
            gpu_run_fails: false,
            silent_cpu: false,
            no_gpu: false,
            start_fails: false,
            run_too_long: false,
            hang_on_cancel: false,
            deaths: Rc::default(),
            stalls: Rc::default(),
            heard: Rc::default(),
            overtake: Rc::default(),
            said: "hello",
            auto: None,
            placings: Rc::default(),
            prompts: Rc::default(),
        }
    }

    fn loader(&self) -> Loader {
        let s = self.clone();
        Box::new(move |path, choice, _, placing| {
            s.calls.borrow_mut().push(choice.clone());
            s.placings.borrow_mut().push(placing.clone());
            if s.start_fails {
                return Err(oxi_whisper::Error::Start("access denied".into()).into());
            }
            // The child's placing: it puts an Auto load with `placing` where the script says.
            let placed = placing.is_some().then_some(s.auto).flatten();
            let asked_gpu = *choice != DeviceChoice::Cpu && !placed.is_some_and(|a| a.on_cpu);
            let cpu = !asked_gpu || s.silent_cpu || s.no_gpu;
            if cpu && s.cpu_oom {
                return Err(oxi_whisper::Error::OutOfMemory.into());
            }
            let gpu_fails = s.gpu_load_fails || s.gpu_fails_on.is_some_and(|f| path.ends_with(f));
            let file_fails = s.fails_on.is_some_and(|f| path.ends_with(f));
            if !cpu && gpu_fails || cpu && s.cpu_load_fails || file_fails {
                anyhow::bail!("out of memory");
            }
            Ok(Fake {
                gpu: !cpu,
                fail_run: s.gpu_run_fails,
                heard: s.heard.clone(),
                times: false,
                overtake: s.overtake.clone(),
                said: s.said,
                prompts: s.prompts.clone(),
                run_too_long: s.run_too_long,
                hang_on_cancel: s.hang_on_cancel,
                deaths: s.deaths.clone(),
                stalls: s.stalls.clone(),
                dead: false,
                info: LoadInfo {
                    device: (!cpu).then(|| "Vulkan0".into()),
                    warning: if asked_gpu && s.silent_cpu {
                        Some(oom())
                    } else if let Some(a) = placed {
                        Some(EngineWarning::AutoPlaced {
                            reason: a.note.into(),
                        })
                    } else {
                        s.load_warning.clone().filter(|_| !cpu)
                    },
                    twin: placed.is_some_and(|a| a.twin),
                },
            })
        })
    }

    fn calls(&self) -> Vec<DeviceChoice> {
        self.calls.borrow().clone()
    }
}

fn oom() -> EngineWarning {
    EngineWarning::CpuFallback {
        reason: "out of memory".into(),
    }
}

struct Rig {
    dir: PathBuf,
    model: PathBuf,
}

fn rig(name: &str) -> Rig {
    let dir = scratch_dir(&format!("oxi-whisper-{}-{name}", std::process::id()));
    let model = dir.join("mine.bin");
    fs::write(&model, b"x").unwrap();
    Rig { dir, model }
}

impl Rig {
    fn layout(&self) -> Layout {
        let base = BaseDirs {
            config: self.dir.join("c"),
            data: self.dir.join("d"),
            logs: self.dir.join("l"),
        };
        layout(Os::Windows, &base, "x")
    }

    fn cfg(&self, gpu: DeviceChoice) -> Box<Config> {
        let mut cfg = Config::default();
        cfg.model.id = "custom".into();
        cfg.model.custom_path = self.model.to_str().unwrap().into();
        cfg.model.gpu = gpu;
        Box::new(cfg)
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn worker(script: &Script, rig: &Rig) -> (TestWorker, Receiver<Inbox>) {
    let (tx, rx) = channel();
    let phase = PhaseCell::default();
    (Worker::new(script.loader(), tx, rig.layout(), phase), rx)
}

/// The next message that is not an `EngineWarning`, a `Backend` or a `Progress`.
fn next(rx: &Receiver<Inbox>) -> Option<Inbox> {
    rx.try_iter().find(|m| {
        !matches!(
            m,
            Inbox::EngineWarning(_) | Inbox::Backend(_) | Inbox::Progress { .. }
        )
    })
}

fn event(rx: &Receiver<Inbox>) -> Event {
    match next(rx) {
        Some(Inbox::Event(e)) => e,
        _ => panic!("expected an Event"),
    }
}

fn text(rx: &Receiver<Inbox>) -> Option<String> {
    match next(rx) {
        Some(Inbox::Transcribed { text, .. }) => text,
        _ => panic!("expected Transcribed"),
    }
}

/// Every `EngineWarning` sent so far; drains the other messages too.
fn warnings(rx: &Receiver<Inbox>) -> Vec<Option<EngineWarning>> {
    rx.try_iter()
        .filter_map(|m| match m {
            Inbox::EngineWarning(w) => Some(w),
            _ => None,
        })
        .collect()
}

/// A dictation job as the daemon runs it: the machine is Transcribing (Idle means every job
/// was cancelled, which stops the run).
fn job(w: &mut TestWorker) {
    w.phase.store(Phase::Transcribing);
    w.handle(WhisperCmd::Transcribe {
        job: JobId(1),
        samples: vec![0.0; 16],
        profile: Box::new(oxi_core::paste::profile(&w.cfg, "")),
        streamed: None,
    });
}

/// ROADMAP R7.3: pieces decoded while recording, then only the tail at the job; the whole clip
/// whenever the pieces did not all come through.
#[test]
fn streamed_pieces_leave_only_the_tail_and_a_broken_chain_runs_whole() {
    let (r, s) = (rig("stream"), Script::new());
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Cpu)));
    w.handle(WhisperCmd::Preload);
    assert_eq!(event(&rx), Event::ModelLoaded);
    let piece = |w: &mut TestWorker, session, v: f32, dropped: bool| {
        let profile = Box::new(oxi_core::paste::profile(&w.cfg, ""));
        w.handle(WhisperCmd::Piece {
            session,
            samples: vec![v; 16_000],
            profile,
            dropped: Arc::new(AtomicBool::new(dropped)),
        });
    };
    let transcribe = |w: &mut TestWorker, session, pieces| {
        w.phase.store(Phase::Transcribing);
        let profile = Box::new(oxi_core::paste::profile(&w.cfg, ""));
        w.handle(WhisperCmd::Transcribe {
            job: JobId(1),
            samples: vec![0.0; 48_000],
            profile,
            streamed: Some(Streamed {
                session,
                pieces,
                tail: vec![3.0; 16_000],
            }),
        });
    };
    w.phase.store(Phase::Recording);
    piece(&mut w, 1, 1.0, false);
    piece(&mut w, 1, 2.0, false);
    transcribe(&mut w, 1, 2);
    assert_eq!(text(&rx).as_deref(), Some("hello hello hello "));
    let heard = s.heard.borrow().clone();
    assert_eq!(
        heard,
        [vec![1.0; 16_000], vec![2.0; 16_000], vec![3.0; 16_000]]
    );
    // The earlier pieces' text follows the (empty) dictionary in the prompt.
    assert_eq!(
        s.prompts.borrow().clone(),
        ["", "hello", "hello hello"].map(String::from)
    );
    // A piece the coordinator counted but whisper never got: the whole clip.
    s.heard.borrow_mut().clear();
    w.phase.store(Phase::Recording);
    piece(&mut w, 2, 1.0, false);
    transcribe(&mut w, 2, 2);
    assert_eq!(text(&rx).as_deref(), Some("hello "));
    assert_eq!(s.heard.borrow().last(), Some(&vec![0.0; 48_000]));
    // A piece cancelled under it (every job cancelled: Idle) marks the chain: whole again.
    s.heard.borrow_mut().clear();
    w.phase.store(Phase::Idle);
    piece(&mut w, 3, 1.0, false);
    transcribe(&mut w, 3, 1);
    assert_eq!(text(&rx).as_deref(), Some("hello "));
    assert_eq!(s.heard.borrow().last(), Some(&vec![0.0; 48_000]));
    // A recording cancelled or joined to a continuation: its queued piece is not decoded.
    s.heard.borrow_mut().clear();
    w.phase.store(Phase::Recording);
    piece(&mut w, 4, 1.0, true);
    assert!(s.heard.borrow().is_empty(), "a dropped piece is skipped");
    transcribe(&mut w, 4, 1);
    assert_eq!(s.heard.borrow().as_slice(), [vec![0.0; 48_000]]);
    assert_eq!(text(&rx).as_deref(), Some("hello "));
    // Prompt "None": the person wants no prompt, so no earlier text goes in either.
    let mut cfg = r.cfg(DeviceChoice::Cpu);
    cfg.model.advanced.prompt_source = Some(PromptSource::None);
    w.handle(WhisperCmd::Config(cfg));
    s.prompts.borrow_mut().clear();
    w.phase.store(Phase::Recording);
    piece(&mut w, 5, 1.0, false);
    piece(&mut w, 5, 2.0, false);
    assert_eq!(s.prompts.borrow().clone(), ["", ""].map(String::from));
}

#[test]
fn a_profile_picks_the_model_per_dictation_and_the_configured_one_comes_back() {
    let (r, s) = (rig("profile"), Script::new());
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Cpu)));
    w.handle(WhisperCmd::Preload);
    assert_eq!(event(&rx), Event::ModelLoaded);
    // A rule naming "tiny", which is not on disk: the press keeps the loaded model, the job
    // runs on it and says so; never `ModelFailed`, which would refuse every press (d04-fix 1).
    w.handle(WhisperCmd::UseModel("tiny".into()));
    let other = profile_for(&w, "tiny");
    w.phase.store(Phase::Transcribing);
    w.handle(WhisperCmd::Transcribe {
        job: JobId(1),
        samples: vec![0.0; 16],
        profile: Box::new(other),
        streamed: None,
    });
    assert_eq!(event(&rx), Event::ModelFellBack("tiny".into()));
    assert_eq!(text(&rx).as_deref(), Some("hello "));
    assert_eq!(s.calls().len(), 1, "the configured model stayed loaded");
    assert_eq!(w.cfg.model.id, "custom", "the configured model is put back");
    job(&mut w);
    assert_eq!(text(&rx).as_deref(), Some("hello "));
    assert_eq!(next(&rx).map(|_| ()), None, "no fallback without a rule");
    // Nothing loaded: the key-down preload of the missing model loads the configured one.
    w.handle(WhisperCmd::Unload);
    w.handle(WhisperCmd::UseModel("tiny".into()));
    w.handle(WhisperCmd::Preload);
    assert_eq!(event(&rx), Event::ModelLoaded);
    assert!(w.next_model.is_none());
    assert_eq!(
        w.loaded_for.as_ref().unwrap().file,
        r.cfg(DeviceChoice::Cpu).model.custom_path
    );
}

/// d04-fix 1: an app's model on disk that fails to load gives way to the configured one, at
/// the preload and in the job, and the machine hears a fallback, not a model failure.
#[test]
fn an_apps_model_that_fails_to_load_falls_back_to_the_configured_one() {
    let (r, mut s) = (rig("rulebad"), Script::new());
    s.fails_on = Some(on_disk(&r, "tiny"));
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Cpu)));
    w.handle(WhisperCmd::UseModel("tiny".into()));
    w.handle(WhisperCmd::Preload);
    assert_eq!(event(&rx), Event::ModelLoaded);
    assert_eq!(w.loaded_for.as_ref().unwrap().file, w.cfg.model.custom_path);
    w.phase.store(Phase::Transcribing);
    let profile = Box::new(profile_for(&w, "tiny"));
    w.handle(WhisperCmd::Transcribe {
        job: JobId(1),
        samples: vec![0.0; 16],
        profile,
        streamed: None,
    });
    assert_eq!(event(&rx), Event::ModelFellBack("tiny".into()));
    assert_eq!(text(&rx).as_deref(), Some("hello "));
    assert_eq!(w.cfg.model.id, "custom");
    // d04-fix review 1: the next dictation in that app does not try the broken file again
    // (no load at key-down, none in the job), until a new config.
    let loads = s.calls().len();
    let dictate = |w: &mut TestWorker| {
        w.handle(WhisperCmd::UseModel("tiny".into()));
        w.handle(WhisperCmd::Preload);
        // A rule model that fails to load leaves nothing in memory: the machine is told, then the
        // preload brings the configured one back.
        let mut first = event(&rx);
        if first == Event::ModelDropped {
            first = event(&rx);
        }
        assert_eq!(first, Event::ModelLoaded);
        let profile = Box::new(profile_for(w, "tiny"));
        w.handle(WhisperCmd::Transcribe {
            job: JobId(2),
            samples: vec![0.0; 16],
            profile,
            streamed: None,
        });
        assert_eq!(event(&rx), Event::ModelFellBack("tiny".into()));
        assert_eq!(text(&rx).as_deref(), Some("hello "));
    };
    dictate(&mut w);
    assert_eq!(
        s.calls().len(),
        loads,
        "the failed model is not loaded again"
    );
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Cpu)));
    dictate(&mut w);
    assert!(s.calls().len() > loads, "a new config tries it once more");
}

/// d04-fix re-review: deleting a model that failed to load takes it off the failed list, so
/// the download after it is tried at once.
#[test]
fn deleting_a_failed_model_takes_it_off_the_failed_list() {
    let (r, s) = (rig("faildel"), Script::new());
    on_disk(&r, "tiny");
    let (mut w, _rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Cpu)));
    w.remember_failed("tiny");
    assert_eq!(
        w.usable("tiny".into()),
        w.cfg.model.id,
        "skipped while failed"
    );
    let _ = w.delete_model("tiny");
    assert_eq!(w.failed, Vec::<String>::new());
}

/// Registry model `id` on disk as a sparse fake with its stamp, so it loads.
fn on_disk(r: &Rig, id: &str) -> &'static str {
    let entry = models::find(id).unwrap();
    let dir = r.layout().models_dir();
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join(entry.file_name);
    fake_model(&file, entry.size);
    models::write_stamp(&file).unwrap();
    entry.file_name
}

fn profile_for(w: &TestWorker, model: &str) -> Profile {
    let mut p = oxi_core::paste::profile(&w.cfg, "");
    p.model = model.into();
    p
}

/// Review d04 #1: an app's model is loaded at key-down while the user speaks, not after the
/// release; its jobs then run on it with no load, and the configured one comes back the
/// same way.
#[test]
fn the_apps_model_loads_at_key_down_and_its_job_loads_nothing() {
    let (r, s) = (rig("usemodel"), Script::new());
    on_disk(&r, "tiny");
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Cpu)));
    w.handle(WhisperCmd::Preload);
    assert_eq!(event(&rx), Event::ModelLoaded);
    w.handle(WhisperCmd::UseModel("tiny".into()));
    assert_eq!(s.calls().len(), 2, "loaded at the press");
    assert_eq!(w.loaded_for.as_ref().unwrap().file, "tiny");
    w.phase.store(Phase::Transcribing);
    let profile = Box::new(profile_for(&w, "tiny"));
    w.handle(WhisperCmd::Transcribe {
        job: JobId(1),
        samples: vec![0.0; 16],
        profile,
        streamed: None,
    });
    assert_eq!(text(&rx).as_deref(), Some("hello "));
    assert_eq!(s.calls().len(), 2, "the job found it loaded");
    // The same model again: nothing to load. The configured one: loaded at its press.
    w.handle(WhisperCmd::UseModel("tiny".into()));
    assert_eq!(s.calls().len(), 2);
    w.handle(WhisperCmd::UseModel("custom".into()));
    assert_eq!(s.calls().len(), 3);
    job(&mut w);
    assert_eq!(text(&rx).as_deref(), Some("hello "));
    assert_eq!(s.calls().len(), 3);
    // Nothing loaded (idle unload): the machine's preload loads the app's model.
    w.handle(WhisperCmd::Unload);
    w.handle(WhisperCmd::UseModel("tiny".into()));
    assert_eq!(s.calls().len(), 3, "the preload does it");
    w.handle(WhisperCmd::Preload);
    assert_eq!(event(&rx), Event::ModelLoaded);
    assert_eq!(w.loaded_for.as_ref().unwrap().file, "tiny");
}

/// Review d04 #2: an app's model that ran out of GPU memory falls back to the CPU for itself;
/// the configured model loads on the GPU again afterwards.
#[test]
fn an_apps_model_on_the_cpu_leaves_the_configured_one_on_the_gpu() {
    let (r, mut s) = (rig("rulepin"), Script::new());
    s.gpu_fails_on = Some(on_disk(&r, "tiny"));
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Auto)));
    w.handle(WhisperCmd::Preload);
    assert_eq!(event(&rx), Event::ModelLoaded);
    w.handle(WhisperCmd::UseModel("tiny".into()));
    assert_eq!(
        s.calls()[1..],
        [DeviceChoice::Auto, DeviceChoice::Cpu],
        "tiny went to the CPU"
    );
    assert!(w.cpu_reason.is_none(), "the pin was tiny's alone");
    w.handle(WhisperCmd::UseModel("custom".into()));
    assert_eq!(s.calls().last(), Some(&DeviceChoice::Auto));
    assert!(w.loaded.as_ref().unwrap().info().device.is_some());
}

#[test]
fn a_rule_can_turn_the_replace_rules_off_for_one_app() {
    let (r, s) = (rig("noreplace"), Script::new());
    fs::create_dir_all(r.layout().config_dir).unwrap();
    fs::write(r.layout().replace_file(), "hello => bye\n").unwrap();
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Cpu)));
    job(&mut w);
    assert_eq!(text(&rx).as_deref(), Some("bye "));
    let mut bare = oxi_core::paste::profile(&w.cfg, "");
    bare.replacements = false;
    w.handle(WhisperCmd::Transcribe {
        job: JobId(2),
        samples: vec![0.0; 16],
        profile: Box::new(bare),
        streamed: None,
    });
    assert_eq!(text(&rx).as_deref(), Some("hello "));
    job(&mut w);
    assert_eq!(
        text(&rx).as_deref(),
        Some("bye "),
        "the next app has them again"
    );
}

#[test]
fn a_cpu_load_that_ran_out_of_memory_is_not_a_damaged_model() {
    let (r, mut s) = (rig("cpuoom"), Script::new());
    (s.gpu_load_fails, s.cpu_oom) = (true, true);
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Auto)));
    w.handle(WhisperCmd::Preload);
    assert_eq!(event(&rx), Event::ModelFailed(ModelFailure::OutOfMemory));
    // CPU only, no GPU to retry from.
    let (r2, mut s2) = (rig("cpuoom2"), Script::new());
    s2.cpu_oom = true;
    let (mut w2, rx2) = worker(&s2, &r2);
    w2.handle(WhisperCmd::Config(r2.cfg(DeviceChoice::Cpu)));
    w2.handle(WhisperCmd::Preload);
    assert_eq!(event(&rx2), Event::ModelFailed(ModelFailure::OutOfMemory));
}

#[test]
fn a_dictation_reports_whispers_progress_and_stops_when_cancelled() {
    let (r, s) = (rig("progress"), Script::new());
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Cpu)));
    job(&mut w);
    let seen: Vec<_> = rx.try_iter().collect();
    assert!(
        seen.iter().any(|m| matches!(
            m,
            Inbox::Progress {
                job: JobId(1),
                percent: 40
            }
        )),
        "progress reaches the coordinator"
    );
    assert!(
        seen.iter()
            .any(|m| matches!(m, Inbox::Transcribed { text: Some(_), .. }))
    );
    // Every job cancelled (the machine is Idle): the run stops, no text, no GPU retry.
    w.phase.store(Phase::Idle);
    w.handle(WhisperCmd::Transcribe {
        job: JobId(2),
        samples: vec![0.0; 16],
        profile: Box::new(oxi_core::paste::profile(&w.cfg, "")),
        streamed: None,
    });
    assert_eq!(text(&rx), None);
    assert_eq!(s.calls().len(), 1, "no reload after a cancel");
}

#[test]
fn a_test_run_reports_progress_to_the_window() {
    let (r, s) = (rig("testprogress"), Script::new());
    let (mut w, _rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Cpu)));
    let pushes = Pushes::default();
    let (_, window) = pushes.claim(0);
    w.handle(test_job(&pushes, "custom"));
    let got: Vec<_> = window.try_iter().collect();
    assert!(
        matches!(
            got[0],
            Push::TestProgress {
                id: 9,
                percent: 0,
                est_ms: Some(_)
            }
        ),
        "the run starts with its estimate: {:?}",
        got[0]
    );
    assert_eq!(
        got[1],
        Push::TestProgress {
            id: 9,
            percent: 40,
            est_ms: None
        }
    );
    assert!(matches!(got[2], Push::TestResult { id: 9, .. }));
}

#[test]
fn delete_model_unloads_what_is_loaded_and_removes_its_files() {
    let (r, s) = (rig("delete"), Script::new());
    let (mut w, rx) = worker(&s, &r);
    let mut cfg = Config::default();
    cfg.model.id = "tiny".into();
    w.handle(WhisperCmd::Config(Box::new(cfg)));
    let dir = r.layout().models_dir();
    fs::create_dir_all(&dir).unwrap();
    let entry = models::find("tiny").unwrap();
    fs::write(dir.join(entry.file_name), [0; 6]).unwrap();
    w.loaded = Some(Fake {
        gpu: false,
        info: LoadInfo {
            device: None,
            warning: None,
            twin: false,
        },
        fail_run: false,
        heard: Rc::default(),
        prompts: Rc::default(),
        times: false,
        overtake: Rc::default(),
        said: "hello",
        run_too_long: false,
        hang_on_cancel: false,
        deaths: Rc::default(),
        stalls: Rc::default(),
        dead: false,
    });
    w.loaded_for = Some(w.identity());
    assert_eq!(w.delete_model("tiny"), DeleteResult::Done { freed: 6 });
    assert!(w.loaded.is_none(), "unloaded first");
    assert!(!dir.join(entry.file_name).exists());
    // The active model is gone: the machine hears it, so chord-down refuses at once.
    assert_eq!(event(&rx), Event::ModelFailed(ModelFailure::Missing));
    assert!(matches!(
        w.delete_model("nonsense"),
        DeleteResult::Failed { .. }
    ));
    // Another model's files: the active one is untouched, nothing to tell.
    assert_eq!(w.delete_model("turbo"), DeleteResult::Done { freed: 0 });
    assert!(next(&rx).is_none());
}

#[test]
fn preload_loads_once_and_unload_drops_it() {
    let (r, s) = (rig("load"), Script::new());
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Auto)));
    w.handle(WhisperCmd::Preload);
    w.handle(WhisperCmd::Preload);
    assert_eq!(event(&rx), Event::ModelLoaded);
    assert_eq!(event(&rx), Event::ModelLoaded);
    assert_eq!(s.calls().len(), 1);
    w.handle(WhisperCmd::Unload);
    assert!(w.loaded.is_none());
    w.handle(WhisperCmd::Preload);
    assert_eq!(s.calls().len(), 2);
}

#[test]
fn config_alone_never_unloads_or_reloads() {
    let (r, s) = (rig("cfgkeep"), Script::new());
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Auto)));
    w.handle(WhisperCmd::Preload);
    let _ = event(&rx);
    // Config(B) then Config(A) with no Unload between: the loaded model stays.
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Cpu)));
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Auto)));
    assert!(w.loaded.is_some());
    w.handle(WhisperCmd::Preload);
    assert_eq!(event(&rx), Event::ModelLoaded);
    assert_eq!(s.calls().len(), 1);
}

#[test]
fn missing_model_fails_without_calling_the_loader() {
    let (r, s) = (rig("missing"), Script::new());
    let (mut w, rx) = worker(&s, &r);
    // Default config: registry model "turbo" is not in the empty models dir.
    w.handle(WhisperCmd::Preload);
    assert_eq!(event(&rx), Event::ModelFailed(ModelFailure::Missing));
    job(&mut w);
    assert_eq!(event(&rx), Event::ModelFailed(ModelFailure::Missing));
    assert_eq!(text(&rx), None);
    assert_eq!(s.calls(), Vec::<DeviceChoice>::new());
}

#[test]
fn gpu_load_error_retries_on_cpu_and_stays_there_until_the_model_setting_changes() {
    let (r, mut s) = (rig("fallback"), Script::new());
    s.gpu_load_fails = true;
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(
        r.cfg(DeviceChoice::Named("Vulkan0".into())),
    ));
    w.handle(WhisperCmd::Preload);
    assert_eq!(event(&rx), Event::ModelLoaded);
    assert_eq!(
        s.calls(),
        [DeviceChoice::Named("Vulkan0".into()), DeviceChoice::Cpu]
    );

    // Next load goes straight to CPU.
    w.handle(WhisperCmd::Unload);
    w.handle(WhisperCmd::Preload);
    assert_eq!(s.calls()[2..], [DeviceChoice::Cpu]);

    // A changed device setting tries the GPU again.
    w.handle(WhisperCmd::Unload);
    w.handle(WhisperCmd::Config(
        r.cfg(DeviceChoice::Named("Vulkan1".into())),
    ));
    w.handle(WhisperCmd::Preload);
    assert_eq!(
        s.calls()[3..],
        [DeviceChoice::Named("Vulkan1".into()), DeviceChoice::Cpu]
    );
}

#[test]
fn each_load_reports_the_device_it_ended_on() {
    let backends = |rx: &Receiver<Inbox>| -> Vec<String> {
        rx.try_iter()
            .filter_map(|m| match m {
                Inbox::Backend(b) => Some(b),
                _ => None,
            })
            .collect()
    };
    // (script, expected): a GPU load, the engine's own CPU fallback, a failed GPU load.
    let mut silent = Script::new();
    silent.silent_cpu = true;
    let mut failing = Script::new();
    failing.gpu_load_fails = true;
    for (i, (s, want)) in [
        (Script::new(), "Vulkan0"),
        (silent, "cpu"),
        (failing, "cpu"),
    ]
    .into_iter()
    .enumerate()
    {
        let r = rig(&format!("backend{i}"));
        let (mut w, rx) = worker(&s, &r);
        w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Auto)));
        w.handle(WhisperCmd::Preload);
        assert_eq!(backends(&rx), [want], "case {i}");
    }
}

#[test]
fn unload_and_a_failed_load_report_no_backend() {
    let backends = |rx: &Receiver<Inbox>| -> Vec<String> {
        rx.try_iter()
            .filter_map(|m| match m {
                Inbox::Backend(b) => Some(b),
                _ => None,
            })
            .collect()
    };
    let (r, s) = (rig("nobackend"), Script::new());
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Auto)));
    w.handle(WhisperCmd::Preload);
    assert_eq!(backends(&rx), ["Vulkan0"]);
    w.handle(WhisperCmd::Unload);
    assert_eq!(backends(&rx), ["none"]);
    // A model that cannot load (GPU and CPU both fail) leaves "none", not the old device.
    let (r2, mut bad) = (rig("nobackend2"), Script::new());
    (bad.gpu_load_fails, bad.cpu_load_fails) = (true, true);
    let (mut w2, rx2) = worker(&bad, &r2);
    w2.handle(WhisperCmd::Config(r2.cfg(DeviceChoice::Auto)));
    w2.handle(WhisperCmd::Preload);
    assert_eq!(backends(&rx2), ["none"]);
    // And a missing model.
    let (r3, s3) = (rig("nobackend3"), Script::new());
    let (mut w3, rx3) = worker(&s3, &r3);
    w3.handle(WhisperCmd::Preload);
    assert_eq!(backends(&rx3), ["none"]);
}

#[test]
fn engine_that_fell_back_to_cpu_itself_pins_cpu() {
    let (r, mut s) = (rig("silent"), Script::new());
    s.silent_cpu = true;
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(
        r.cfg(DeviceChoice::Named("Vulkan0".into())),
    ));
    w.handle(WhisperCmd::Preload);
    let _ = event(&rx);
    w.handle(WhisperCmd::Unload);
    w.handle(WhisperCmd::Preload);
    assert_eq!(
        s.calls(),
        [DeviceChoice::Named("Vulkan0".into()), DeviceChoice::Cpu]
    );
}

#[test]
fn a_load_that_fails_on_cpu_too_is_bad_and_the_next_load_tries_the_gpu_again() {
    let (r, mut s) = (rig("bad"), Script::new());
    (s.gpu_load_fails, s.cpu_load_fails) = (true, true);
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Auto)));
    w.handle(WhisperCmd::Preload);
    assert_eq!(event(&rx), Event::ModelFailed(ModelFailure::Bad));
    w.handle(WhisperCmd::Preload);
    assert_eq!(event(&rx), Event::ModelFailed(ModelFailure::Bad));
    assert_eq!(
        s.calls(),
        [
            DeviceChoice::Auto,
            DeviceChoice::Cpu,
            DeviceChoice::Auto,
            DeviceChoice::Cpu
        ]
    );
    assert_eq!(warnings(&rx), Vec::<Option<EngineWarning>>::new());
}

#[test]
fn cpu_fallback_is_reported_across_unloads_until_the_setting_changes() {
    let (r, mut s) = (rig("warn"), Script::new());
    s.gpu_load_fails = true;
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(
        r.cfg(DeviceChoice::Named("Vulkan0".into())),
    ));
    w.handle(WhisperCmd::Preload);
    w.handle(WhisperCmd::Preload);
    assert_eq!(warnings(&rx), [Some(oom())], "sent once");
    // Idle unload and reload: still pinned to CPU, the warning stays without a flicker.
    w.handle(WhisperCmd::Unload);
    w.handle(WhisperCmd::Preload);
    w.handle(WhisperCmd::Unload);
    assert_eq!(warnings(&rx), Vec::<Option<EngineWarning>>::new());
    // CPU chosen in the config: the warning clears at once, and no load brings it back.
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Cpu)));
    assert_eq!(warnings(&rx), [None]);
    w.handle(WhisperCmd::Preload);
    assert_eq!(warnings(&rx), Vec::<Option<EngineWarning>>::new());
}

#[test]
fn no_gpu_at_all_is_no_warning_and_no_pin() {
    let (r, mut s) = (rig("nogpu"), Script::new());
    s.no_gpu = true;
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Auto)));
    w.handle(WhisperCmd::Preload);
    w.handle(WhisperCmd::Unload);
    w.handle(WhisperCmd::Preload);
    assert_eq!(warnings(&rx), Vec::<Option<EngineWarning>>::new());
    assert_eq!(s.calls(), [DeviceChoice::Auto, DeviceChoice::Auto]);
}

#[test]
fn engine_load_warning_is_reported_and_cleared_when_a_reload_fails() {
    let (r, mut s) = (rig("gone"), Script::new());
    let gone = EngineWarning::GpuNotFound {
        name: "Vulkan3".into(),
    };
    s.load_warning = Some(gone.clone());
    (s.gpu_run_fails, s.cpu_load_fails) = (true, true);
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(
        r.cfg(DeviceChoice::Named("Vulkan3".into())),
    ));
    w.handle(WhisperCmd::Preload);
    assert_eq!(warnings(&rx), [Some(gone)]);
    // GPU lost mid-job, CPU reload fails: no model, so no device warning either.
    job(&mut w);
    assert_eq!(warnings(&rx), [None]);
}

#[test]
fn gpu_lost_mid_job_and_cpu_load_failing_fails_the_model() {
    let (r, mut s) = (rig("lost"), Script::new());
    (s.gpu_run_fails, s.cpu_load_fails) = (true, true);
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Auto)));
    w.handle(WhisperCmd::Preload);
    assert_eq!(event(&rx), Event::ModelLoaded);
    job(&mut w);
    assert_eq!(event(&rx), Event::ModelFailed(ModelFailure::Bad));
    assert_eq!(text(&rx), None);
    // CPU never came up, so the next load tries the GPU again.
    w.handle(WhisperCmd::Preload);
    assert_eq!(
        s.calls(),
        [DeviceChoice::Auto, DeviceChoice::Cpu, DeviceChoice::Auto]
    );
}

#[test]
fn transcribe_answers_processed_text_and_loads_when_needed() {
    let (r, s) = (rig("text"), Script::new());
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Cpu)));
    job(&mut w);
    assert_eq!(text(&rx).as_deref(), Some("hello "));
    // Replace rules apply after a reload, and the trailing space follows the config.
    fs::create_dir_all(r.layout().config_dir).unwrap();
    fs::write(r.layout().replace_file(), "hello => bye\n").unwrap();
    w.handle(WhisperCmd::ReloadAssets);
    let mut cfg = r.cfg(DeviceChoice::Cpu);
    cfg.paste.trailing_space = false;
    w.handle(WhisperCmd::Config(cfg));
    job(&mut w);
    // The words for the history entry are whisper's, before the replace rules, with no times.
    let Some(Inbox::Transcribed { text, words, .. }) = next(&rx) else {
        panic!("expected Transcribed");
    };
    assert_eq!(text.as_deref(), Some("bye"));
    assert_eq!(
        words,
        [oxi_core::history::Word {
            w: "hello".into(),
            p: 0.9,
            t0: None,
            t1: None,
        }]
    );
    assert_eq!(s.calls().len(), 1);
}

#[test]
fn the_text_settings_reach_the_pipeline_and_word_times_follow_pause_punctuation() {
    let (r, s) = (rig("text-settings"), Script::new());
    let (mut w, rx) = worker(&s, &r);
    let mut cfg = r.cfg(DeviceChoice::Cpu);
    cfg.paste.trailing_space = false;
    w.handle(WhisperCmd::Config(cfg.clone()));
    job(&mut w);
    let Some(Inbox::Transcribed {
        text: first, words, ..
    }) = next(&rx)
    else {
        panic!("expected Transcribed");
    };
    assert_eq!((first.as_deref(), words[0].t0), (Some("hello"), None));

    // A snippet is the whole text; the filler filter removes the whole text.
    cfg.text.snippets = vec![oxi_core::config::Snippet {
        trigger: "Hello".into(),
        text: "hi there".into(),
    }];
    w.handle(WhisperCmd::Config(cfg.clone()));
    job(&mut w);
    assert_eq!(text(&rx).as_deref(), Some("hi there"));
    cfg.text.snippets.clear();
    cfg.text.filler_filter = true;
    cfg.text.fillers = vec!["hello".into()];
    w.handle(WhisperCmd::Config(cfg.clone()));
    job(&mut w);
    assert_eq!(text(&rx).as_deref(), Some(""));

    // Word times are made for a dictation only while pause punctuation is on.
    cfg.text.filler_filter = false;
    cfg.text.pause_punctuation = true;
    w.handle(WhisperCmd::Config(cfg));
    job(&mut w);
    let Some(Inbox::Transcribed { words, .. }) = next(&rx) else {
        panic!("expected Transcribed");
    };
    assert_eq!(words[0].t0, Some(100));
}

#[test]
fn the_confidence_filter_holds_a_part_only_with_history_on() {
    let (r, s) = (rig("held"), Script::new());
    let (mut w, rx) = worker(&s, &r);
    let mut cfg = r.cfg(DeviceChoice::Cpu);
    cfg.paste.trailing_space = false;
    cfg.text.confidence_filter = true;
    cfg.text.confidence_min = 0.95; // the fake word has p 0.9
    cfg.history.enabled = true;
    w.handle(WhisperCmd::Config(cfg.clone()));
    job(&mut w);
    let Some(Inbox::Transcribed { text, held, .. }) = next(&rx) else {
        panic!("expected Transcribed");
    };
    assert_eq!(text.as_deref(), Some(""), "all of it was held");
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].text, "hello");
    // No history entry to keep it in: nothing is held, the text is pasted.
    cfg.history.enabled = false;
    w.handle(WhisperCmd::Config(cfg));
    job(&mut w);
    let Some(Inbox::Transcribed { text, held, .. }) = next(&rx) else {
        panic!("expected Transcribed");
    };
    assert_eq!((text.as_deref(), held.len()), (Some("hello"), 0));
}

/// Review d03 #1, #2: a listed hallucination is held (the coordinator drops it with history
/// off), and a Transcribe again of the clip gives it back as heard.
#[test]
fn a_likely_hallucination_is_held_and_transcribe_again_keeps_it() {
    let (r, mut s) = (rig("halluc"), Script::new());
    s.said = "Thanks for watching";
    let (mut w, rx) = worker(&s, &r);
    let mut cfg = r.cfg(DeviceChoice::Cpu);
    cfg.paste.trailing_space = false;
    cfg.history.enabled = true;
    w.handle(WhisperCmd::Config(cfg.clone()));
    job(&mut w);
    let Some(Inbox::Transcribed { text, held, .. }) = next(&rx) else {
        panic!("expected Transcribed");
    };
    assert_eq!(text.as_deref(), Some(""));
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].why, oxi_core::text::HeldWhy::Hallucination);
    cfg.history.enabled = false;
    w.handle(WhisperCmd::Config(cfg));
    job(&mut w);
    let Some(Inbox::Transcribed { text, held, .. }) = next(&rx) else {
        panic!("expected Transcribed");
    };
    // Review d03-fix #3: this config may be stale (it waits for idle), so the invention is
    // still held; the coordinator drops it when no entry is written.
    assert_eq!((text.as_deref(), held.len()), (Some(""), 1));
    // Transcribe again: the user asked for this clip, nothing is taken out.
    w.phase.store(Phase::Idle);
    let pushes = Pushes::default();
    let (_, prx) = pushes.claim(1);
    w.handle(as_origin(test_job(&pushes, "custom"), Origin::History));
    let TestOutcome::Heard { text, .. } = outcome(&prx) else {
        panic!("expected a text");
    };
    assert_eq!(text, "Thanks for watching");
    // The Test page's run keeps the check.
    w.handle(test_job(&pushes, "custom"));
    let TestOutcome::Heard { text, .. } = outcome(&prx) else {
        panic!("expected a text");
    };
    assert_eq!(text, "");
}

#[test]
fn a_flash_attention_change_loads_the_model_again_but_other_parameters_do_not() {
    let (r, s) = (rig("flash"), Script::new());
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Cpu)));
    job(&mut w);
    let _ = text(&rx);
    let mut cfg = r.cfg(DeviceChoice::Cpu);
    cfg.model.advanced.threads = oxi_core::config::Auto::Set(2);
    w.handle(WhisperCmd::Config(cfg.clone()));
    job(&mut w);
    assert_eq!(s.calls().len(), 1, "threads apply per run");
    cfg.model.advanced.flash_attn = oxi_core::config::Auto::Set(true);
    w.handle(WhisperCmd::Config(cfg));
    job(&mut w);
    assert_eq!(s.calls().len(), 2, "flash attention is a load parameter");
}

#[test]
fn a_flash_attention_choice_that_resolves_the_same_keeps_the_model() {
    use oxi_core::config::Auto;
    let flash = |w: &mut TestWorker, r: &Rig, device, v: Auto<bool>| {
        let mut cfg = r.cfg(device);
        cfg.model.advanced.flash_attn = v;
        w.handle(WhisperCmd::Config(cfg));
    };
    // GPU: Auto is on, so On changes nothing and Off does.
    let (r, s) = (rig("flash-gpu"), Script::new());
    let (mut w, rx) = worker(&s, &r);
    flash(&mut w, &r, DeviceChoice::Auto, Auto::Auto);
    job(&mut w);
    let _ = text(&rx);
    flash(&mut w, &r, DeviceChoice::Auto, Auto::Set(true));
    job(&mut w);
    assert_eq!(s.calls().len(), 1, "Auto and On are the same on a GPU");
    flash(&mut w, &r, DeviceChoice::Auto, Auto::Set(false));
    job(&mut w);
    assert_eq!(s.calls().len(), 2);
    // CPU: Auto is off, so Off changes nothing.
    let (r, s) = (rig("flash-cpu"), Script::new());
    let (mut w, rx) = worker(&s, &r);
    flash(&mut w, &r, DeviceChoice::Cpu, Auto::Auto);
    job(&mut w);
    let _ = text(&rx);
    flash(&mut w, &r, DeviceChoice::Cpu, Auto::Set(false));
    job(&mut w);
    assert_eq!(
        s.calls().len(),
        1,
        "Auto and Off are the same on the processor"
    );
}

#[test]
fn gpu_failure_during_a_job_retries_that_job_on_cpu() {
    let (r, mut s) = (rig("gpurun"), Script::new());
    s.gpu_run_fails = true;
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Auto)));
    w.handle(WhisperCmd::Preload);
    let _ = event(&rx);
    job(&mut w);
    assert_eq!(text(&rx).as_deref(), Some("hello "));
    assert_eq!(s.calls(), [DeviceChoice::Auto, DeviceChoice::Cpu]);
    job(&mut w);
    assert_eq!(text(&rx).as_deref(), Some("hello "));
    assert_eq!(s.calls().len(), 2, "CPU stays loaded");
    w.handle(WhisperCmd::Unload);
    w.handle(WhisperCmd::Preload);
    assert_eq!(
        s.calls()[2..],
        [DeviceChoice::Cpu],
        "CPU until a config change"
    );
}

#[test]
fn load_failures_keep_memory_a_dead_engine_start_and_a_bad_model_apart() {
    use oxi_whisper::Error;
    let kind = |e: Error| load_failure(&e.into());
    assert_eq!(kind(Error::OutOfMemory), ModelFailure::OutOfMemory);
    assert_eq!(kind(Error::Start("x".into())), ModelFailure::EngineStart);
    assert_eq!(kind(Error::Worker("x".into())), ModelFailure::Bad);
    assert_eq!(kind(Error::Cancelled), ModelFailure::Bad);
    assert_eq!(load_failure(&anyhow::anyhow!("other")), ModelFailure::Bad);
    assert!(start_failed(&Error::Start("x".into()).into()));
    assert!(!start_failed(&Error::Worker("x".into()).into()));
}

/// A worker process that cannot be started says nothing about the model or the GPU: no model is
/// marked failed, no CPU retry runs, and no CPU pin is set.
#[test]
fn a_worker_that_cannot_start_is_neither_a_bad_model_nor_a_gpu_failure() {
    let (r, mut s) = (rig("nostart"), Script::new());
    s.start_fails = true;
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Auto)));
    w.handle(WhisperCmd::Preload);
    assert_eq!(event(&rx), Event::ModelFailed(ModelFailure::EngineStart));
    assert_eq!(s.calls(), [DeviceChoice::Auto], "no CPU retry");
    assert!(w.cpu_reason.is_none(), "no CPU pin");
    assert!(w.failed.is_empty(), "no model remembered as failed");
}

/// A recording over the cap is refused before anything is sent: the engine stays loaded on its
/// device, and the failure is not taken for a GPU failure.
#[test]
fn a_recording_too_long_for_the_engine_is_no_gpu_failure() {
    let (r, mut s) = (rig("toolong"), Script::new());
    s.run_too_long = true;
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Auto)));
    w.handle(WhisperCmd::Preload);
    let _ = event(&rx);
    job(&mut w);
    assert_eq!(text(&rx), None);
    assert_eq!(s.calls(), [DeviceChoice::Auto], "no CPU load");
    assert!(w.loaded.is_some(), "the engine stays");
    assert!(w.cpu_reason.is_none(), "no CPU pin");
}

/// An engine killed for ignoring a cancel is dropped, so the next job starts a fresh one.
#[test]
fn an_engine_killed_for_ignoring_a_cancel_is_not_kept() {
    let (r, mut s) = (rig("hung"), Script::new());
    s.hang_on_cancel = true;
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Auto)));
    w.handle(WhisperCmd::Preload);
    let _ = event(&rx);
    // Idle phase: every job was cancelled, so the run is stopped.
    w.phase.store(Phase::Idle);
    w.handle(WhisperCmd::Transcribe {
        job: JobId(1),
        samples: vec![0.0; 16],
        profile: Box::new(oxi_core::paste::profile(&w.cfg, "")),
        streamed: None,
    });
    assert_eq!(text(&rx), None);
    assert_eq!(event(&rx), Event::ModelDropped, "the machine is told");
    assert!(w.loaded.is_none(), "the hung engine is dropped");
    assert!(w.cpu_reason.is_none(), "a cancel is no GPU failure");
    job(&mut w);
    assert_eq!(text(&rx).as_deref(), Some("hello "));
    assert_eq!(
        s.calls(),
        [DeviceChoice::Auto, DeviceChoice::Auto],
        "a fresh engine"
    );
}

/// The speed is learned for the device that RAN the job: after a GPU failure and the CPU retry
/// it is the CPU's entry, never the configured GPU's (ARCHITECTURE: that model on that device).
#[test]
fn a_run_after_a_gpu_failure_teaches_the_cpu_speed_not_the_gpus() {
    let (r, mut s) = (rig("speedkey"), Script::new());
    s.gpu_run_fails = true;
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Auto)));
    job(&mut w);
    assert_eq!(text(&rx).as_deref(), Some("hello "));
    let file = r.cfg(DeviceChoice::Auto).model.custom_path;
    let keys: Vec<_> = w.speeds.iter().map(|(k, _)| k.clone()).collect();
    assert_eq!(keys, [(file, None)], "CPU ran it: the CPU's entry only");
}

/// A speed is kept per model and device: the same model estimates differently on each.
#[test]
fn a_test_starts_its_bar_from_the_speed_learned_on_that_device() {
    let (r, s) = (rig("speeddev"), Script::new());
    let (mut w, _rx) = worker(&s, &r);
    let file = r.cfg(DeviceChoice::Cpu).model.custom_path;
    w.speeds = vec![(file.clone(), None), (file, Some("Vulkan0".into()))]
        .into_iter()
        .zip([2.0, 6.0])
        .collect();
    let est_of = |w: &mut TestWorker, gpu: DeviceChoice| {
        w.handle(WhisperCmd::Config(r.cfg(gpu)));
        let pushes = Pushes::default();
        let (_, window) = pushes.claim(0);
        w.handle(test_job(&pushes, "custom"));
        match window.try_iter().next() {
            Some(Push::TestProgress { est_ms, .. }) => est_ms,
            other => panic!("expected the estimate first: {other:?}"),
        }
    };
    // The test clip is 1 s long.
    assert_eq!(
        est_of(&mut w, DeviceChoice::Cpu),
        Some(u32::try_from(transcribe_est(1000, 2.0).0).unwrap())
    );
    assert_eq!(
        est_of(&mut w, DeviceChoice::Auto),
        Some(u32::try_from(transcribe_est(1000, 6.0).0).unwrap())
    );
}

/// An audible second of raw samples and a set that runs the rig's custom model.
fn test_job(reply: &Pushes, model: &str) -> WhisperCmd {
    WhisperCmd::Test(TestJob {
        id: 9,
        set: SettingsSet {
            normalize: true,
            denoise: false,
            trim: false,
            model: model.into(),
        },
        language: Language::EN,
        samples: (0..16_000u16).map(|i| f32::from(i % 40) / 80.0).collect(),
        origin: Origin::Mic,
        reply: reply.clone(),
    })
}

fn outcome(rx: &Receiver<Push>) -> TestOutcome {
    match rx
        .try_iter()
        .find(|p| !matches!(p, Push::TestProgress { .. } | Push::HistoryRunWords { .. }))
    {
        Some(Push::TestResult { id: 9, outcome }) => outcome,
        _ => panic!("expected TestResult"),
    }
}

#[test]
fn test_answers_final_text_and_done_drops_only_a_model_it_loaded() {
    let (r, s) = (rig("testrun"), Script::new());
    let (mut w, _inbox) = worker(&s, &r);
    let pushes = Pushes::default();
    let (_, rx) = pushes.claim(1);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Cpu)));
    w.handle(test_job(&pushes, "custom"));
    assert!(matches!(outcome(&rx), TestOutcome::Heard { text, .. } if text == "hello"));
    w.handle(test_job(&pushes, "custom"));
    let _ = outcome(&rx);
    assert_eq!(s.calls().len(), 1, "same model stays loaded between sets");
    w.handle(WhisperCmd::TestDone);
    assert!(w.loaded.is_none(), "nothing asked for it but the test");

    // A model the dictation path loaded stays.
    w.handle(WhisperCmd::Preload);
    w.handle(test_job(&pushes, "custom"));
    w.handle(WhisperCmd::TestDone);
    assert!(w.loaded.is_some());
    assert_eq!(s.calls().len(), 2);
}

#[test]
fn test_with_a_missing_model_is_an_answer_not_a_machine_event() {
    let (r, s) = (rig("testmissing"), Script::new());
    let (mut w, inbox) = worker(&s, &r);
    let pushes = Pushes::default();
    let (_, rx) = pushes.claim(1);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Cpu)));
    w.handle(test_job(&pushes, "tiny"));
    assert_eq!(
        outcome(&rx),
        TestOutcome::Failed {
            why: TestFailure::ModelMissing
        }
    );
    assert!(next(&inbox).is_none(), "no ModelFailed for a test");
    assert_eq!(w.cfg.model.id, "custom", "config restored");
}

#[test]
fn a_stored_recording_is_not_processed_again_but_a_microphone_clip_is() {
    let (r, s) = (rig("teststored"), Script::new());
    let (mut w, _inbox) = worker(&s, &r);
    let pushes = Pushes::default();
    let (_, rx) = pushes.claim(1);
    let mut cfg = r.cfg(DeviceChoice::Cpu);
    cfg.audio.gain_db = 12.0;
    w.handle(WhisperCmd::Config(cfg));
    let WhisperCmd::Test(raw) = test_job(&pushes, "custom") else {
        unreachable!()
    };
    let samples = raw.samples.clone();
    w.handle(WhisperCmd::Test(raw));
    let _ = outcome(&rx);
    w.handle(as_origin(test_job(&pushes, "custom"), Origin::History));
    let _ = outcome(&rx);
    let heard = s.heard.borrow();
    assert_ne!(
        heard[0], samples,
        "a microphone clip gets gain and normalise"
    );
    assert_eq!(heard[1], samples, "a stored one went in as saved");
}

/// A 200 ms clip at -45 dBFS: too quiet for the gate to count five voiced frames.
/// `cmd` (a [`test_job`]) with its audio coming from `origin`.
fn as_origin(cmd: WhisperCmd, origin: Origin) -> WhisperCmd {
    let WhisperCmd::Test(mut job) = cmd else {
        unreachable!()
    };
    job.origin = origin;
    WhisperCmd::Test(job)
}

fn quiet_job(w: &TestWorker, reply: &Pushes, origin: Origin) -> WhisperCmd {
    let WhisperCmd::Test(mut job) = test_job(reply, "custom") else {
        unreachable!()
    };
    job.origin = origin;
    job.samples = (0..3_200u16)
        .map(|i| 0.0056 * (f32::from(i) * 0.12).sin())
        .collect();
    job.set.trim = true;
    job.set.normalize = false;
    let opts = Audio {
        trim: true,
        normalize: false,
        ..w.cfg.audio.clone()
    };
    assert!(
        matches!(
            audio::process(&job.samples, audio::SAMPLE_RATE, &opts),
            Err(AudioError::NothingHeard)
        ),
        "the premise: the gate hears nothing"
    );
    WhisperCmd::Test(job)
}

#[test]
fn a_quiet_clip_the_gate_misses_is_sent_whole_on_a_retest() {
    let (r, s) = (rig("testwholeclip"), Script::new());
    let (mut w, _inbox) = worker(&s, &r);
    let pushes = Pushes::default();
    let (_, rx) = pushes.claim(1);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Cpu)));
    let job = quiet_job(&w, &pushes, Origin::HistoryRaw);
    w.handle(job);
    let _ = outcome(&rx);
    assert_eq!(s.heard.borrow().len(), 1, "it reached whisper");
}

#[test]
fn a_silent_test_page_clip_is_not_sent_to_whisper() {
    let (r, s) = (rig("testsilentmic"), Script::new());
    let (mut w, _inbox) = worker(&s, &r);
    let pushes = Pushes::default();
    let (_, rx) = pushes.claim(1);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Cpu)));
    let job = quiet_job(&w, &pushes, Origin::Mic);
    w.handle(job);
    assert_eq!(
        outcome(&rx),
        TestOutcome::Heard {
            text: String::new(),
            ms: 0
        }
    );
    assert!(
        s.heard.borrow().is_empty(),
        "nothing heard: no whisper call"
    );
}

#[test]
fn empty_recording_is_no_audio() {
    let (r, s) = (rig("testempty"), Script::new());
    let (mut w, _inbox) = worker(&s, &r);
    let pushes = Pushes::default();
    let (_, rx) = pushes.claim(1);
    let WhisperCmd::Test(mut job) = test_job(&pushes, "custom") else {
        unreachable!()
    };
    job.samples.clear();
    w.handle(WhisperCmd::Test(job));
    assert_eq!(
        outcome(&rx),
        TestOutcome::Failed {
            why: TestFailure::NoAudio
        }
    );
    assert_eq!(s.calls().len(), 0);
}

#[test]
fn another_models_gpu_failure_does_not_pin_the_configured_model_to_cpu() {
    let (r, mut s) = (rig("testpin"), Script::new());
    s.gpu_load_fails = true;
    let (mut w, _inbox) = worker(&s, &r);
    let pushes = Pushes::default();
    let (_, rx) = pushes.claim(1);
    let mut cfg = r.cfg(DeviceChoice::Auto);
    cfg.model.id = "tiny".into();
    w.handle(WhisperCmd::Config(cfg));
    w.handle(test_job(&pushes, "custom"));
    assert!(matches!(outcome(&rx), TestOutcome::Heard { .. }));
    assert_eq!(s.calls(), [DeviceChoice::Auto, DeviceChoice::Cpu]);
    assert_eq!(w.cpu_reason, None);
    assert!(w.test_loaded);
    assert_eq!(w.cfg.model.id, "tiny");
    // The next dictation drops the test's model; "tiny" is not on disk, so it fails.
    w.handle(WhisperCmd::Preload);
    assert!(w.loaded.is_none() && !w.test_loaded);
}

#[test]
fn a_test_queued_before_a_dictation_answers_busy_and_loads_nothing() {
    let (r, s) = (rig("testbusy"), Script::new());
    let (mut w, _inbox) = worker(&s, &r);
    let pushes = Pushes::default();
    let (_, rx) = pushes.claim(1);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Cpu)));
    w.phase.store(Phase::Recording);
    w.handle(test_job(&pushes, "custom"));
    assert_eq!(
        outcome(&rx),
        TestOutcome::Failed {
            why: TestFailure::Busy
        }
    );
    assert_eq!(s.calls(), Vec::<DeviceChoice>::new());
}

#[test]
fn a_dictation_reloads_a_test_model_whose_device_or_file_changed() {
    let (r, s) = (rig("testadopt"), Script::new());
    let (mut w, _inbox) = worker(&s, &r);
    let pushes = Pushes::default();
    let (_, rx) = pushes.claim(1);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Auto)));
    w.handle(test_job(&pushes, "custom"));
    let _ = outcome(&rx);
    // Same id, other device: the test's model must not serve the dictation.
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Cpu)));
    w.handle(WhisperCmd::Preload);
    assert_eq!(s.calls(), [DeviceChoice::Auto, DeviceChoice::Cpu]);

    // Unchanged settings: the dictation keeps it.
    w.handle(WhisperCmd::Unload);
    w.handle(test_job(&pushes, "custom"));
    let _ = outcome(&rx);
    w.handle(WhisperCmd::Preload);
    assert_eq!(s.calls().len(), 3);

    // Same id, other file: a test loads again, and so does a dictation.
    let other = r.dir.join("other.bin");
    fs::write(&other, b"y").unwrap();
    let mut moved = r.cfg(DeviceChoice::Cpu);
    moved.model.custom_path = other.to_str().unwrap().into();
    w.handle(WhisperCmd::Config(moved));
    w.handle(test_job(&pushes, "custom"));
    let _ = outcome(&rx);
    assert_eq!(s.calls().len(), 4, "the test ran on the old file");
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Cpu)));
    w.handle(WhisperCmd::Preload);
    assert_eq!(s.calls().len(), 5, "the dictation ran on the old file");
}

/// What `Status` was told so far: backends and warnings; drains the inbox.
fn status_messages(rx: &Receiver<Inbox>) -> (Vec<String>, Vec<Option<EngineWarning>>) {
    let (mut backends, mut warnings) = (vec![], vec![]);
    for m in rx.try_iter() {
        match m {
            Inbox::Backend(b) => backends.push(b),
            Inbox::EngineWarning(w) => warnings.push(w),
            _ => {}
        }
    }
    (backends, warnings)
}

#[test]
fn a_test_of_another_model_leaves_status_alone() {
    // Its GPU falls back to CPU: not the configured model's warning or device.
    let (r, mut s) = (rig("testquiet"), Script::new());
    s.gpu_load_fails = true;
    let (mut w, inbox) = worker(&s, &r);
    let pushes = Pushes::default();
    let (_, rx) = pushes.claim(1);
    let mut cfg = r.cfg(DeviceChoice::Auto);
    cfg.model.id = "tiny".into();
    w.handle(WhisperCmd::Config(cfg));
    w.handle(test_job(&pushes, "custom"));
    assert!(matches!(outcome(&rx), TestOutcome::Heard { .. }));
    assert_eq!(status_messages(&inbox), (vec![], vec![]));

    // The configured model is pinned to CPU, and a test of a missing model must not wipe it.
    let (r2, mut s2) = (rig("testquiet2"), Script::new());
    s2.gpu_load_fails = true;
    let (mut w2, inbox2) = worker(&s2, &r2);
    let (_, rx2) = pushes.claim(1);
    w2.handle(WhisperCmd::Config(r2.cfg(DeviceChoice::Auto)));
    w2.handle(WhisperCmd::Preload);
    assert_eq!(
        status_messages(&inbox2),
        (vec!["cpu".to_owned()], vec![Some(oom())])
    );
    w2.handle(test_job(&pushes, "tiny"));
    assert_eq!(
        outcome(&rx2),
        TestOutcome::Failed {
            why: TestFailure::ModelMissing
        }
    );
    assert_eq!(status_messages(&inbox2), (vec![], vec![]));
    assert_eq!(w2.reported, Some(oom()));
}

#[test]
fn a_test_of_the_configured_model_still_reports_its_device() {
    let (r, s) = (rig("testloud"), Script::new());
    let (mut w, inbox) = worker(&s, &r);
    let pushes = Pushes::default();
    let (_, rx) = pushes.claim(1);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Auto)));
    w.handle(test_job(&pushes, "custom"));
    let _ = outcome(&rx);
    assert_eq!(status_messages(&inbox).0, ["Vulkan0"]);
}

#[test]
fn a_test_only_model_goes_after_the_idle_limit() {
    let (r, s) = (rig("testidle"), Script::new());
    let (mut w, _inbox) = worker(&s, &r);
    let pushes = Pushes::default();
    let (_, rx) = pushes.claim(1);
    let (tx, cmds) = channel();
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Cpu)));
    assert_eq!(w.test_deadline(), None, "nothing to drop yet");
    w.handle(test_job(&pushes, "custom"));
    let _ = outcome(&rx);
    assert_eq!(w.test_deadline(), Some(w.last_test + TEST_MODEL_IDLE));
    // A waiting command is taken first, and a recent test keeps the model.
    tx.send(WhisperCmd::ReloadAssets).unwrap();
    assert!(matches!(w.next_cmd(&cmds), Some(WhisperCmd::ReloadAssets)));

    w.last_test -= TEST_MODEL_IDLE;
    let cmd = w.next_cmd(&cmds).unwrap();
    assert!(matches!(cmd, WhisperCmd::TestDone));
    w.handle(cmd);
    assert!(w.loaded.is_none());
    assert_eq!(w.test_deadline(), None);

    // A model the dictation path adopted has no limit.
    w.handle(test_job(&pushes, "custom"));
    let _ = outcome(&rx);
    w.handle(WhisperCmd::Preload);
    assert_eq!(w.test_deadline(), None);
    assert!(w.loaded.is_some());
}

#[test]
fn only_auto_is_placed_by_the_child_and_a_note_pins_nothing() {
    let (r, mut s) = (rig("autoplaced"), Script::new());
    s.auto = Some(Auto {
        on_cpu: true,
        twin: false,
        note: "graphics memory is short (2048 MiB free, the model needs 2371 MiB): running on the processor",
    });
    let (mut w, inbox) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Auto)));
    w.handle(WhisperCmd::Preload);
    // Auto goes to the child as Auto, with the daemon's part of the rule's input.
    assert_eq!(s.calls(), [DeviceChoice::Auto]);
    assert!(s.placings.borrow()[0].is_some());
    let (backends, warnings) = status_messages(&inbox);
    assert_eq!(backends.last().map(String::as_str), Some("cpu"));
    let Some(Some(EngineWarning::AutoPlaced { reason })) = warnings.last() else {
        panic!("{warnings:?}");
    };
    assert!(reason.contains("graphics memory is short"), "{reason}");
    assert_eq!(w.cpu_reason, None, "a note pins nothing");

    // The next load is placed again, from scratch.
    w.handle(WhisperCmd::Unload);
    w.handle(WhisperCmd::Preload);
    assert_eq!(s.calls(), [DeviceChoice::Auto, DeviceChoice::Auto]);

    // A named card and the processor are never placed.
    for pinned in [DeviceChoice::Named("Vulkan0".into()), DeviceChoice::Cpu] {
        let (r, s) = (rig("autopinned"), Script::new());
        let (mut w, _inbox) = worker(&s, &r);
        w.handle(WhisperCmd::Config(r.cfg(pinned.clone())));
        w.handle(WhisperCmd::Preload);
        assert_eq!(s.calls(), [pinned]);
        assert!(s.placings.borrow()[0].is_none());
    }
}

#[test]
fn a_failed_placed_load_runs_on_the_processor_but_pins_nothing() {
    let (r, mut s) = (rig("autofail"), Script::new());
    s.gpu_load_fails = true;
    let (mut w, inbox) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Auto)));
    w.handle(WhisperCmd::Preload);
    assert_eq!(s.calls(), [DeviceChoice::Auto, DeviceChoice::Cpu]);
    assert!(s.placings.borrow()[0].is_some() && s.placings.borrow()[1].is_none());
    // The failure is said, not kept: a game that allocated between the read and the upload is no
    // verdict on the card, so the next load places again (SPEC round 7).
    let (_, warnings) = status_messages(&inbox);
    assert_eq!(warnings.last(), Some(&Some(oom())));
    assert_eq!(w.cpu_reason, None);
    w.handle(WhisperCmd::Unload);
    w.handle(WhisperCmd::Preload);
    assert_eq!(s.calls()[2], DeviceChoice::Auto);
    assert!(s.placings.borrow()[2].is_some());
    // A card that fails in the middle of a job is another matter and stays pinned.
    w.handle(WhisperCmd::Unload);
    assert!(w.ensure_loaded(Some("lost".into())).is_ok());
    assert!(w.cpu_reason.is_some());
}

#[test]
fn only_the_best_run_of_a_session_tells_auto_how_fast_a_device_is() {
    let key: SpeedKey = ("m.bin".to_owned(), Some("Vulkan0".to_owned()));
    let mut best = Vec::new();
    keep_best(&mut best, &key, 0.5);
    // A run while a game held the card at 100 %: four times slower, and it changes nothing.
    keep_best(&mut best, &key, 2.0);
    assert_eq!(best, [(key.clone(), 0.5)]);
    keep_best(&mut best, &key, 0.4);
    assert_eq!(best, [(key.clone(), 0.4)]);
    let other: SpeedKey = ("m.bin".to_owned(), None);
    keep_best(&mut best, &other, 3.0);
    assert_eq!(best.len(), 2);
}

#[test]
fn the_compact_file_a_load_took_is_found_in_the_registry() {
    let turbo = models::find("turbo");
    assert_eq!(twin_loaded(true, turbo), Some("turbo-compact"));
    assert_eq!(twin_loaded(false, turbo), None);
    // A custom model, and a compact file itself, have none.
    assert_eq!(twin_loaded(true, None), None);
    assert_eq!(twin_loaded(true, models::find("turbo-compact")), None);
}

#[test]
fn deleting_the_compact_file_in_use_unloads_it_and_tells_the_machine() {
    let (r, s) = (rig("twindelete"), Script::new());
    let (mut w, inbox) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Auto)));
    w.handle(WhisperCmd::Preload);
    assert!(w.loaded.is_some());
    w.twin = Some("turbo-compact");
    let _ = w.delete_model("turbo-compact");
    assert!(w.loaded.is_none(), "the file in use is freed first");
    let dropped = inbox
        .try_iter()
        .any(|m| matches!(m, Inbox::Event(Event::ModelDropped)));
    assert!(dropped, "the machine still counted a model loaded");
}

#[test]
fn the_compact_file_the_child_loaded_is_what_the_speeds_are_kept_under() {
    let (r, mut s) = (rig("autotwin"), Script::new());
    s.auto = Some(Auto {
        on_cpu: false,
        twin: true,
        note: "compact file",
    });
    let (mut w, _inbox) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Auto)));
    w.handle(WhisperCmd::Preload);
    // A custom model has no compact twin in the registry: nothing to record.
    assert_eq!(w.twin, None);
    // Its speeds are kept under the configured file until a compact one is what was loaded.
    let configured = w.loaded_for.as_ref().unwrap().file.clone();
    assert_eq!(
        w.speed_key(),
        Some((configured, Some("Vulkan0".to_owned())))
    );
    w.twin = Some("turbo-compact");
    assert_eq!(
        w.speed_key(),
        Some(("turbo-compact".to_owned(), Some("Vulkan0".to_owned())))
    );
}

/// Real tiny model on CPU through the whole worker; skips loudly without the env vars.
#[test]
fn tiny_model_transcribes_jfk_through_the_worker() {
    let (Some(model), Some(wav)) = (
        std::env::var_os("OXI_TINY_MODEL"),
        std::env::var_os("OXI_JFK_WAV"),
    ) else {
        // Straight to stderr: libtest captures `eprintln!` of a passing test.
        let _ = writeln!(
            std::io::stderr(),
            "SKIPPED tiny_model_transcribes_jfk_through_the_worker: set OXI_TINY_MODEL and OXI_JFK_WAV"
        );
        return;
    };
    let (samples, rate) = oxi_platform::wav::read_wav_mono_f32(Path::new(&wav)).unwrap();
    assert_eq!(rate, audio::SAMPLE_RATE);
    let r = rig("real");
    let (tx, rx) = channel();
    let load =
        |p: &Path, c: &DeviceChoice, a: &Advanced, _: Option<Placing>| -> anyhow::Result<Engine> {
            Ok(Engine::load_with(p, c, a)?)
        };
    let mut w = Worker::new(load, tx, r.layout(), PhaseCell::default());
    let mut cfg = r.cfg(DeviceChoice::Cpu);
    cfg.model.custom_path = model.to_str().unwrap().into();
    cfg.model.language = Language::EN;
    w.handle(WhisperCmd::Config(cfg));
    w.handle(WhisperCmd::Preload);
    assert_eq!(event(&rx), Event::ModelLoaded);
    // Idle means every job was cancelled: the worker stops a run that starts in that phase.
    w.phase.store(Phase::Transcribing);
    w.handle(WhisperCmd::Transcribe {
        job: JobId(7),
        samples,
        profile: Box::new(oxi_core::paste::profile(&w.cfg, "")),
        streamed: None,
    });
    let got = text(&rx).unwrap().to_lowercase();
    assert!(
        got.contains("ask not what your country can do for you"),
        "{got}"
    );
}

/// A record with `audio` in the history folder of `cfg`; its id.
fn history_record(r: &Rig, cfg: &Config) -> (PathBuf, &'static str) {
    let dir = oxi_core::history::folder(&cfg.history, &r.layout().history_dir());
    let id = "2026-11-08/134501-123";
    fs::create_dir_all(dir.join("2026-11-08")).unwrap();
    fs::write(dir.join(oxi_core::history::MARKER), b"x").unwrap();
    let base = dir.join(id);
    oxi_platform::wav::write_wav(&base.with_extension("wav"), &[0.1; 1600]).unwrap();
    let meta = oxi_core::history::Meta {
        version: oxi_core::history::Meta::VERSION,
        started: String::new(),
        duration_ms: 100,
        status: oxi_core::history::Status::Done,
        model: String::new(),
        language: String::new(),
        settings: None,
        previous: None,
        original: None,
        words: Vec::new(),
        timings: None,
        raw: false,
        held: Vec::new(),
        delivered: None,
        levels: None,
        edited: false,
    };
    fs::write(base.with_extension("json"), meta.to_json().unwrap()).unwrap();
    (dir, id)
}

#[test]
fn a_words_run_stores_the_times_in_its_record_and_answers_with_them() {
    let (r, s) = (rig("words-run"), Script::new());
    let (mut w, _inbox) = worker(&s, &r);
    let cfg = r.cfg(DeviceChoice::Cpu);
    let (dir, id) = history_record(&r, &cfg);
    w.handle(WhisperCmd::Config(cfg));
    let pushes = Pushes::default();
    let (_, rx) = pushes.claim(1);
    let reply = pushes.with_words_for(&hid(id));
    let job = WhisperCmd::Test(TestJob {
        id: 9,
        set: SettingsSet::defaults(),
        language: Language::AUTO,
        samples: vec![0.1; 1600],
        origin: Origin::History,
        reply,
    });
    w.handle(job);
    let answer = rx
        .try_iter()
        .find(|p| !matches!(p, Push::TestProgress { .. }))
        .unwrap();
    let Push::HistoryWords {
        run: 9,
        result: WordsResult::Ready { words, timed: true },
        ..
    } = answer
    else {
        panic!("expected Ready words");
    };
    assert_eq!((words.0[0].t0, words.0[0].t1), (Some(100), Some(400)));
    let (stored, how) = crate::daemon::history::read_words(&dir, &hid(id)).unwrap();
    assert_eq!(stored, words.0, "the record holds what the window got");
    assert_eq!(how.unwrap().by, oxi_core::history::TimingBy::Tokens);
    // A dictation under way: nothing runs, nothing is stored over the timed words.
    w.phase.store(Phase::Recording);
    let busy = pushes.with_words_for(&hid(id));
    w.handle(WhisperCmd::Test(TestJob {
        id: 10,
        set: SettingsSet::defaults(),
        language: Language::AUTO,
        samples: vec![0.1; 1600],
        origin: Origin::History,
        reply: busy,
    }));
    assert!(matches!(
        rx.try_iter().last(),
        Some(Push::HistoryWords {
            run: 10,
            result: WordsResult::Busy,
            ..
        })
    ));
    // A record that is gone: the run still answers.
    w.phase.store(Phase::Idle);
    let gone = pushes.with_words_for(&hid("2026-11-08/000000-000"));
    w.handle(WhisperCmd::Test(TestJob {
        id: 11,
        set: SettingsSet::defaults(),
        language: Language::AUTO,
        samples: vec![0.1; 1600],
        origin: Origin::History,
        reply: gone,
    }));
    assert!(matches!(
        rx.try_iter().last(),
        Some(Push::HistoryWords {
            run: 11,
            result: WordsResult::Unavailable {
                why: WordsFailure::Failed
            },
            ..
        })
    ));
}

#[test]
fn a_words_run_model_is_a_tests_and_goes_after_the_idle_limit() {
    let (r, s) = (rig("words-idle"), Script::new());
    let (mut w, _inbox) = worker(&s, &r);
    let cfg = r.cfg(DeviceChoice::Cpu);
    let (_dir, id) = history_record(&r, &cfg);
    w.handle(WhisperCmd::Config(cfg));
    let pushes = Pushes::default();
    let (_, rx) = pushes.claim(1);
    let words = |run| {
        WhisperCmd::Test(TestJob {
            id: run,
            set: SettingsSet::defaults(),
            language: Language::AUTO,
            samples: vec![0.1; 1600],
            origin: Origin::History,
            reply: pushes.with_words_for(&hid(id)),
        })
    };
    // Nothing loaded (an idle unload went before): the run's model goes after the limit.
    w.handle(words(1));
    assert!(w.loaded.is_some());
    assert_eq!(w.test_deadline(), Some(w.last_test + TEST_MODEL_IDLE));
    // A model a Test page run left stays a test's.
    w.handle(WhisperCmd::Unload);
    w.handle(test_job(&pushes, "custom"));
    w.handle(words(2));
    assert_eq!(w.test_deadline(), Some(w.last_test + TEST_MODEL_IDLE));
    // A model a dictation loaded stays the dictation's.
    w.handle(WhisperCmd::Preload);
    w.handle(words(3));
    assert_eq!(w.test_deadline(), None);
    assert!(w.loaded.is_some());
    let _ = rx.try_iter().count();
}

#[test]
fn a_stopped_words_run_answers_busy_and_stores_nothing() {
    let (r, s) = (rig("words-stopped"), Script::new());
    let (mut w, _inbox) = worker(&s, &r);
    let cfg = r.cfg(DeviceChoice::Cpu);
    let (dir, id) = history_record(&r, &cfg);
    w.handle(WhisperCmd::Config(cfg));
    let pushes = Pushes::default();
    let (_, rx) = pushes.claim(1);
    let reply = pushes.with_words_for(&hid(id));
    reply.words_stop().unwrap().store(true, Ordering::Release);
    w.handle(WhisperCmd::Test(TestJob {
        id: 4,
        set: SettingsSet::defaults(),
        language: Language::AUTO,
        samples: vec![0.1; 1600],
        origin: Origin::History,
        reply,
    }));
    assert!(matches!(
        rx.try_iter().last(),
        Some(Push::HistoryWords {
            run: 4,
            result: WordsResult::Busy,
            ..
        })
    ));
    assert!(w.loaded.is_none(), "nothing was loaded for it");
    let (stored, _) = crate::daemon::history::read_words(&dir, &hid(id)).unwrap();
    assert!(stored.iter().all(|w| w.t0.is_none()));
}

#[test]
fn a_history_run_sends_its_words_before_its_text() {
    let (r, s) = (rig("run-words"), Script::new());
    let (mut w, _inbox) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Cpu)));
    let pushes = Pushes::default();
    let (_, rx) = pushes.claim(1);
    w.handle(as_origin(test_job(&pushes, "custom"), Origin::History));
    let sent: Vec<Push> = rx
        .try_iter()
        .filter(|p| !matches!(p, Push::TestProgress { .. }))
        .collect();
    let [
        Push::HistoryRunWords { id: 9, words },
        Push::TestResult { id: 9, .. },
    ] = &sent[..]
    else {
        panic!("expected the words, then the result: {} pushes", sent.len());
    };
    assert_eq!((words.0[0].w.as_str(), words.0[0].t0), ("hello", None));
    // The Test page's run has no use for them.
    w.handle(test_job(&pushes, "custom"));
    assert!(
        !rx.try_iter()
            .any(|p| matches!(p, Push::HistoryRunWords { .. }))
    );
}

#[test]
fn word_times_are_on_for_that_run_only() {
    let (r, s) = (rig("wordtimes"), Script::new());
    let (mut w, _inbox) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Cpu)));
    let clip = [0.1_f32; 1600];
    let timed = w.word_times(&clip).unwrap();
    let word = &timed.segments[0].words[0];
    assert_eq!((word.t0, word.t1), (Some(Millis(100)), Some(Millis(400))));
    assert!((word.p - 0.9).abs() < f32::EPSILON);
    // The model stays loaded, and the next run (a dictation) makes no times.
    let plain = w.recognise(&clip).unwrap().unwrap();
    assert_eq!(plain.segments[0].words[0].t0, None);
    assert_eq!(s.calls().len(), 1, "one load served both");
}

#[test]
fn a_dictation_goes_before_a_timing_run_and_stops_it() {
    let (r, s) = (rig("wordtimes-busy"), Script::new());
    let (mut w, _inbox) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Cpu)));
    let clip = [0.1_f32; 1600];
    // A dictation under way: the run does not start.
    w.phase.store(Phase::Recording);
    assert!(matches!(w.word_times(&clip), Err(TestFailure::Busy)));
    assert!(s.heard.borrow().is_empty());
    // One that starts during the run stops it.
    w.phase.store(Phase::Idle);
    *s.overtake.borrow_mut() = Some(w.phase.clone());
    assert!(matches!(w.word_times(&clip), Err(TestFailure::Busy)));
    assert_eq!(
        s.heard.borrow().len(),
        1,
        "stopped, not run again on another device"
    );
    // A test is not a timing run: a dictation starting during it does not stop it.
    w.phase.store(Phase::Idle);
    assert!(w.recognise(&clip).unwrap().is_some());
}

/// The engine process dies in a job (the pipe breaks, `alive` false): that is no GPU verdict. One
/// fresh engine on the SAME device runs the job again, and nothing is pinned to CPU.
#[test]
fn a_dead_engine_process_gets_a_fresh_one_on_the_same_device_not_a_cpu_pin() {
    let (r, s) = (rig("died"), Script::new());
    s.deaths.set(1);
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Auto)));
    w.handle(WhisperCmd::Preload);
    assert_eq!(event(&rx), Event::ModelLoaded);
    job(&mut w);
    assert_eq!(text(&rx).as_deref(), Some("hello "));
    assert_eq!(s.calls(), [DeviceChoice::Auto, DeviceChoice::Auto]);
    assert!(w.cpu_reason.is_none(), "no CPU pin");
    assert!(w.loaded.as_ref().is_some_and(|e| e.info().device.is_some()));
}
/// ggml-vulkan exits the process on a lost device, so a GPU engine that dies twice in one job is
/// the GPU's verdict (ARCHITECTURE 11 item 25): this job runs again on CPU, which stays until a
/// config change. The reason says what happened.
#[test]
fn a_gpu_engine_that_dies_twice_runs_the_job_on_cpu_and_pins_it() {
    let (r, s) = (rig("diedtwice"), Script::new());
    s.deaths.set(2);
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Auto)));
    w.handle(WhisperCmd::Preload);
    assert_eq!(event(&rx), Event::ModelLoaded);
    job(&mut w);
    assert_eq!(text(&rx).as_deref(), Some("hello "));
    assert_eq!(
        s.calls(),
        [DeviceChoice::Auto, DeviceChoice::Auto, DeviceChoice::Cpu]
    );
    assert_eq!(w.cpu_reason.as_deref(), Some(GPU_DIED_TWICE));
    job(&mut w);
    assert_eq!(s.calls().len(), 3, "CPU stays loaded");
}

/// A child killed for taking no byte of the frame (a suspended process) says nothing about the GPU:
/// the job fails, the next one gets a fresh child on the same device, and two stalls in a row pin
/// nothing.
#[test]
fn a_stalled_gpu_engine_fails_the_job_and_two_stalls_do_not_pin_the_cpu() {
    let (r, s) = (rig("stalled"), Script::new());
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Auto)));
    w.handle(WhisperCmd::Preload);
    assert_eq!(event(&rx), Event::ModelLoaded);
    let texts = |rx: &Receiver<Inbox>| -> Vec<Option<String>> {
        rx.try_iter()
            .filter_map(|m| match m {
                Inbox::Transcribed { text, .. } => Some(text),
                _ => None,
            })
            .collect()
    };
    for _ in 0..2 {
        s.stalls.set(1);
        job(&mut w);
        assert_eq!(texts(&rx), [None]);
        assert!(w.loaded.is_none(), "the killed child is dropped");
        assert!(w.cpu_reason.is_none(), "no CPU pin");
    }
    job(&mut w);
    assert_eq!(texts(&rx), [Some("hello ".to_owned())]);
    assert!(
        s.calls().iter().all(|c| *c == DeviceChoice::Auto),
        "{:?}",
        s.calls()
    );
    assert!(w.loaded.as_ref().is_some_and(|e| e.info().device.is_some()));
}

/// The CPU engine of the retry dies too: the job fails, and the machine is told nothing is loaded.
#[test]
fn a_third_death_in_one_job_ends_it_and_the_machine_is_told() {
    let (r, s) = (rig("diedthrice"), Script::new());
    s.deaths.set(3);
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Auto)));
    w.handle(WhisperCmd::Preload);
    assert_eq!(event(&rx), Event::ModelLoaded);
    job(&mut w);
    assert_eq!(text(&rx), None);
    assert_eq!(event(&rx), Event::ModelDropped);
    assert!(w.loaded.is_none());
}

/// On the CPU a dead engine gets one fresh process, a second death fails the job; no pin either way.
#[test]
fn a_cpu_engine_that_dies_gets_one_fresh_process_then_the_job_fails() {
    let (r, s) = (rig("cpudied"), Script::new());
    s.deaths.set(1);
    let (mut w, rx) = worker(&s, &r);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Cpu)));
    w.handle(WhisperCmd::Preload);
    assert_eq!(event(&rx), Event::ModelLoaded);
    job(&mut w);
    assert_eq!(text(&rx).as_deref(), Some("hello "));
    assert_eq!(s.calls(), [DeviceChoice::Cpu, DeviceChoice::Cpu]);
    s.deaths.set(2);
    job(&mut w);
    assert_eq!(text(&rx), None);
    assert_eq!(s.calls().len(), 3);
    assert!(w.cpu_reason.is_none(), "CPU needs no pin");
}

/// A recognition test of another model takes the dictation model's place and leaves the machine
/// counting it loaded: it is told, so the next key-down preloads (before the key-up) instead of
/// the job loading after it. A test of the loaded model itself takes nothing.
#[test]
fn a_test_that_displaces_the_dictation_model_tells_the_machine() {
    let (r, s) = (rig("displace"), Script::new());
    let (mut w, rx) = worker(&s, &r);
    let pushes = Pushes::default();
    let (_, replies) = pushes.claim(1);
    w.handle(WhisperCmd::Config(r.cfg(DeviceChoice::Cpu)));
    w.handle(WhisperCmd::Preload);
    assert_eq!(event(&rx), Event::ModelLoaded);
    // The loaded model's own test: nothing leaves memory, nothing is said.
    w.handle(test_job(&pushes, "custom"));
    assert!(matches!(outcome(&replies), TestOutcome::Heard { .. }));
    assert_eq!(next(&rx).map(|_| ()), None, "nothing dropped, nothing said");
    // Another model ("tiny", not on disk) empties the place the dictation model held.
    w.handle(test_job(&pushes, "tiny"));
    assert!(matches!(outcome(&replies), TestOutcome::Failed { .. }));
    assert!(w.loaded.is_none());
    assert_eq!(event(&rx), Event::ModelDropped);
}

/// A Config change that makes the loaded model stale (flash attention is a load parameter) empties
/// the worker without an Unload: the machine is told, and its next key-down preloads.
#[test]
fn a_config_change_that_drops_the_model_makes_the_next_key_down_preload() {
    use oxi_core::config::Auto;
    use oxi_core::machine::{Effect, State, step};
    let (r, s) = (rig("cfgdrop"), Script::new());
    let (mut w, rx) = worker(&s, &r);
    let cfg = r.cfg(DeviceChoice::Auto);
    let mut machine_cfg = MachineConfig::from(&*cfg);
    machine_cfg.esc_cancels = true;
    let mut machine = State::new(machine_cfg);
    w.handle(WhisperCmd::Config(cfg.clone()));
    // The key-down preload and its answer put the machine in Loaded.
    let down = step(&mut machine, Event::ChordDown, Millis(0));
    assert!(down.contains(&Effect::Preload));
    step(&mut machine, Event::Esc, Millis(100));
    w.handle(WhisperCmd::Preload);
    step(&mut machine, event(&rx), Millis(200));
    let later = step(&mut machine, Event::ChordDown, Millis(2000));
    assert!(
        !later.contains(&Effect::Preload),
        "loaded: nothing to preload"
    );
    step(&mut machine, Event::Esc, Millis(2100));
    // Flash attention off on a GPU that has it on by default: the worker drops the model.
    let mut changed = cfg;
    changed.model.advanced.flash_attn = Auto::Set(false);
    w.handle(WhisperCmd::Config(changed));
    assert!(w.loaded.is_none());
    step(&mut machine, event(&rx), Millis(3000));
    let again = step(&mut machine, Event::ChordDown, Millis(4000));
    assert!(again.contains(&Effect::Preload), "{again:?}");
    // An explicit Unload says nothing: the machine ordered it.
    w.handle(WhisperCmd::Preload);
    let _ = event(&rx);
    w.handle(WhisperCmd::Unload);
    assert_eq!(next(&rx).map(|_| ()), None);
}
