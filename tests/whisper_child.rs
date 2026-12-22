//! The real whisper child (`OxiYapper --whisper-child`): the GPU list, a model that cannot load,
//! and a run on ggml-tiny with CPU. The model runs skip with a message without `OXI_TINY_MODEL`
//! (as `crates/oxi-whisper/tests/transcribe.rs`); `OXI_JFK_WAV` adds a check of the words. No
//! file is made: the clip is built in memory.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test helpers fail by panicking"
)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use oxi_core::config::Advanced;
use oxi_core::device::DeviceChoice;
use oxi_core::types::Language;
use oxi_whisper::Error;
use oxi_whisper::worker::{CHILD_ARG, Client, LIST_ARG, read_devices};

fn start(list: bool) -> Child {
    let mut command = Command::new(env!("CARGO_BIN_EXE_OxiYapper"));
    command.arg(CHILD_ARG);
    if list {
        command.arg(LIST_ARG);
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

fn load(path: &Path) -> Result<Client, Error> {
    Client::load(
        start(false),
        path,
        &DeviceChoice::Cpu,
        &Advanced::default(),
        None,
        None,
    )
}

fn tiny() -> Option<PathBuf> {
    let model = std::env::var_os("OXI_TINY_MODEL").map(PathBuf::from);
    if model.is_none() {
        eprintln!("skipped: set OXI_TINY_MODEL");
    }
    model
}

/// One second of a 220 Hz tone with a slow swell: not speech, but whisper answers it.
fn tone() -> Vec<f32> {
    (0..16_000_u32)
        .map(|i| {
            let t = i as f32 / 16_000.0;
            0.2 * (t * 220.0 * std::f32::consts::TAU).sin() * (t * 3.0).sin().abs()
        })
        .collect()
}

#[test]
fn the_child_lists_the_gpus_and_exits() {
    // Any number, none on a CPU build: the list arrives whole and the child ends by itself.
    let list = read_devices(start(true), Duration::from_secs(30)).unwrap();
    assert!(list.iter().all(|d| !d.name.is_empty()));
}

#[test]
fn a_model_that_is_not_there_is_a_worker_error_and_the_child_ends() {
    let Err(e) = load(Path::new("no-such-dir").join("no-such-model.bin").as_path()) else {
        panic!("loaded a model that does not exist");
    };
    assert!(matches!(e, Error::Worker(_)), "{e:?}");
}

#[test]
fn a_run_on_tiny_streams_progress_and_a_cancelled_run_says_so() {
    let Some(model) = tiny() else { return };
    let mut client = load(&model).unwrap();
    assert_eq!(client.info().device, None, "CPU was asked for");
    let clip = tone();

    let mut percents = Vec::new();
    let mut progress = |p: u8| percents.push(p);
    let t = client
        .transcribe(&clip, Language::EN, "", &mut progress, None)
        .unwrap();
    assert!(percents.windows(2).all(|w| w[0] <= w[1]), "{percents:?}");
    assert!(t.segments.iter().all(|s| s.t0 <= s.t1));

    // The same child stops a run on request and is fit for the next one.
    let always = || true;
    let stopped = client.transcribe(&clip, Language::EN, "", &mut |_| {}, Some(&always));
    assert!(matches!(stopped, Err(Error::Cancelled)), "{stopped:?}");
    client
        .transcribe(&clip, Language::EN, "", &mut |_| {}, None)
        .unwrap();

    // Word times follow the setting, from the next run on.
    client.set_token_times(true);
    client.set_advanced(&Advanced::default());
    let timed = client
        .transcribe(&clip, Language::EN, "", &mut |_| {}, None)
        .unwrap();
    assert!(
        timed
            .segments
            .iter()
            .all(|s| !s.words.is_empty() || s.text.trim().is_empty())
    );
}

#[cfg(windows)]
#[test]
fn a_child_killed_mid_run_is_an_error_for_that_run_only() {
    let Some(model) = tiny() else { return };
    let mut client = load(&model).unwrap();
    // 25 s of tone: long enough that the run is still going when the child is killed.
    let clip: Vec<f32> = tone().into_iter().cycle().take(16_000 * 25).collect();
    let killer = {
        let id = client.process_id();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            let _ = Command::new("taskkill")
                .args(["/F", "/PID", &id.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        })
    };
    let out = client.transcribe(&clip, Language::EN, "", &mut |_| {}, None);
    killer.join().unwrap();
    assert!(matches!(out, Err(Error::Worker(_))), "{out:?}");
    // The dead client is dropped by its owner; a fresh one works.
    drop(client);
    load(&model).unwrap();
}

#[test]
fn the_jfk_clip_is_heard_through_the_child() {
    let (Some(model), Some(wav)) = (tiny(), std::env::var_os("OXI_JFK_WAV")) else {
        eprintln!("skipped: set OXI_JFK_WAV");
        return;
    };
    let (clip, rate) = oxi_platform::wav::read_wav_mono_f32(Path::new(&wav)).unwrap();
    assert_eq!(rate, oxi_core::audio::SAMPLE_RATE);
    let mut client = load(&model).unwrap();
    let t = client
        .transcribe(&clip, Language::EN, "", &mut |_| {}, None)
        .unwrap();
    let text: String = t.segments.iter().map(|s| s.text.as_str()).collect();
    assert!(text.to_lowercase().contains("country"), "{text}");
}
