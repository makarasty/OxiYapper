use std::io::Cursor;

use oxi_core::config::{Advanced, Auto};
use oxi_core::types::Language;

use super::*;

fn request(r: &Request<'_>) -> Request<'static> {
    Request::from_bytes(&r.to_bytes()).unwrap()
}

fn reply(r: &Reply) -> Reply {
    Reply::from_bytes(&r.to_bytes()).unwrap()
}

#[test]
fn a_memory_low_reaches_the_hook_and_no_request_sees_it() {
    let mut wire = Vec::new();
    let low = Reply::MemoryLow {
        budget_mib: 900,
        need_mib: 2371,
    };
    let room = Reply::MemoryRoom {
        free_mib: 6000,
        need_mib: 2371,
    };
    write_frame(&mut wire, &low.to_bytes()).unwrap();
    write_frame(&mut wire, &Reply::Progress(5).to_bytes()).unwrap();
    write_frame(&mut wire, &room.to_bytes()).unwrap();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    let hook: MemoryHook = Box::new(move |told| sink.lock().unwrap().push(told));
    let rx = read_replies(Cursor::new(wire), Some(hook)).unwrap();
    assert_eq!(rx.recv().unwrap().unwrap(), Reply::Progress(5));
    assert!(rx.recv().unwrap().is_err(), "then the pipe ends");
    assert_eq!(
        *seen.lock().unwrap(),
        [
            Memory::Low {
                budget_mib: 900,
                need_mib: 2371
            },
            Memory::Room {
                free_mib: 6000,
                need_mib: 2371
            }
        ]
    );
}

#[test]
fn a_cpu_child_waits_for_its_cancel_and_a_gpu_child_has_a_limit() {
    let on = |device: Option<&str>| LoadInfo {
        device: device.map(Into::into),
        warning: None,
        twin: false,
    };
    assert_eq!(
        cancel_wait(None, &on(None)),
        None,
        "a slow CPU run is no hang"
    );
    assert_eq!(cancel_wait(None, &on(Some("Vulkan0"))), Some(GPU_STOP_WAIT));
    let given = Some(Duration::from_secs(1));
    assert_eq!(cancel_wait(given, &on(None)), given);
}

#[test]
fn every_request_round_trips() {
    let adv = Advanced {
        threads: Auto::Set(6),
        temperature: Auto::Set(0.2),
        initial_prompt: "Привет, Claude".into(),
        ..Advanced::default()
    };
    let all = [
        Request::Load {
            path: PathBuf::from("models").join("ggml-tiny.bin"),
            choice: DeviceChoice::Named("Vulkan1".into()),
            adv: adv.clone(),
            placing: None,
        },
        Request::Load {
            path: PathBuf::from("m.bin"),
            choice: DeviceChoice::Cpu,
            adv: Advanced::default(),
            placing: None,
        },
        Request::Load {
            path: PathBuf::from("m.bin"),
            choice: DeviceChoice::Auto,
            adv: Advanced::default(),
            placing: Some(Placing {
                twin: Some(PathBuf::from("m-q5.bin")),
                speeds: vec![(Some("Vulkan0".into()), 12.5), (None, 3.0)],
            }),
        },
        Request::SetAdvanced(adv),
        Request::SetTokenTimes(true),
        Request::Transcribe {
            id: 7,
            language: Language::RU,
            prompt: "слово word".into(),
            samples: Cow::Owned(vec![0.0, -1.5, f32::MIN_POSITIVE, 0.25]),
        },
        Request::Transcribe {
            id: 8,
            language: Language::AUTO,
            prompt: String::new(),
            samples: Cow::Owned(Vec::new()),
        },
        Request::Cancel(9),
    ];
    for r in &all {
        assert_eq!(&request(r), r);
    }
}

#[test]
fn every_reply_round_trips() {
    let word = |text: &str, t: Option<(u64, u64)>| Word {
        text: text.into(),
        p: 0.5,
        t0: t.map(|t| Millis(t.0)),
        t1: t.map(|t| Millis(t.1)),
    };
    let all = [
        Reply::Loaded(LoadInfo {
            device: None,
            warning: None,
            twin: false,
        }),
        Reply::Loaded(LoadInfo {
            device: Some("Vulkan0".into()),
            warning: Some(EngineWarning::GpuNotFound { name: "X".into() }),
            twin: false,
        }),
        Reply::Loaded(LoadInfo {
            device: None,
            warning: Some(EngineWarning::CpuFallback {
                reason: "out of memory".into(),
            }),
            twin: false,
        }),
        Reply::Loaded(LoadInfo {
            device: Some("Vulkan0".into()),
            warning: Some(EngineWarning::AutoPlaced {
                reason: "graphics memory is short".into(),
            }),
            twin: true,
        }),
        Reply::MemoryLow {
            budget_mib: 1024,
            need_mib: 2371,
        },
        Reply::MemoryRoom {
            free_mib: 6000,
            need_mib: 2371,
        },
        Reply::Progress(100),
        Reply::Transcript(Transcript::default()),
        Reply::Transcript(Transcript {
            segments: vec![
                Segment {
                    text: " Привет".into(),
                    t0: Millis(0),
                    t1: Millis(1200),
                    no_speech_prob: 0.01,
                    words: vec![word(" Привет", Some((0, 900))), word("!", None)],
                },
                Segment {
                    text: String::new(),
                    t0: Millis(1200),
                    t1: Millis(2000),
                    no_speech_prob: 0.9,
                    words: Vec::new(),
                },
            ],
        }),
        Reply::Failed {
            kind: FailKind::OutOfMemory,
            message: "out of memory".into(),
        },
        Reply::Devices(vec![Device {
            name: "Vulkan0".into(),
            description: "GPU".into(),
            uma: true,
        }]),
        Reply::Devices(Vec::new()),
    ];
    for r in &all {
        assert_eq!(&reply(r), r);
    }
}

#[test]
fn a_nan_probability_survives_the_wire() {
    let t = Transcript {
        segments: vec![Segment {
            text: "a".into(),
            t0: Millis(0),
            t1: Millis(1),
            no_speech_prob: f32::NAN,
            words: Vec::new(),
        }],
    };
    let Reply::Transcript(back) = reply(&Reply::Transcript(t)) else {
        panic!("not a transcript");
    };
    assert!(back.segments[0].no_speech_prob.is_nan());
}

#[test]
fn error_kinds_map_both_ways() {
    assert_eq!(FailKind::of(&Error::OutOfMemory), FailKind::OutOfMemory);
    assert_eq!(FailKind::of(&Error::Cancelled), FailKind::Cancelled);
    assert_eq!(FailKind::of(&Error::Worker("x".into())), FailKind::Other);
    assert!(matches!(
        FailKind::OutOfMemory.error("m".into()),
        Error::OutOfMemory
    ));
    assert!(matches!(
        FailKind::Cancelled.error("m".into()),
        Error::Cancelled
    ));
    assert!(matches!(FailKind::Other.error("m".into()), Error::Worker(m) if m == "m"));
    // Through the wire as well: the kind byte, not the text, decides.
    let failed = Reply::failed(&Error::OutOfMemory);
    assert_eq!(
        reply(&failed),
        Reply::Failed {
            kind: FailKind::OutOfMemory,
            message: "out of memory".into()
        }
    );
}

#[test]
fn a_wrong_body_is_an_error_never_a_panic() {
    assert!(Request::from_bytes(&[]).is_err());
    assert!(Request::from_bytes(&[99]).is_err());
    assert!(Request::from_bytes(&[LOAD, b'{']).is_err());
    // Samples that are not whole floats, and a language that does not exist.
    let mut odd = Request::Transcribe {
        id: 1,
        language: Language::EN,
        prompt: String::new(),
        samples: Cow::Owned(vec![1.0]),
    }
    .to_bytes();
    odd.push(0);
    assert!(Request::from_bytes(&odd).is_err());
    assert!(Reply::from_bytes(&[]).is_err());
    assert!(Reply::from_bytes(&[99]).is_err());
    // A count that the frame cannot hold.
    assert!(Reply::from_bytes(&[TRANSCRIPT, 0xff, 0xff, 0xff, 0xff]).is_err());
    assert!(Reply::from_bytes(&[DEVICES, 0xff, 0xff, 0xff, 0xff]).is_err());
    // A string that runs past the end.
    assert!(Reply::from_bytes(&[FAILED, 0, 9, 0, 0, 0, b'a']).is_err());
}

#[test]
fn frames_split_the_stream_and_end_it_cleanly() {
    let mut wire = Vec::new();
    write_frame(&mut wire, b"one").unwrap();
    write_frame(&mut wire, b"").unwrap();
    let mut input = Cursor::new(wire);
    assert_eq!(read_frame(&mut input).unwrap().unwrap(), b"one");
    assert_eq!(read_frame(&mut input).unwrap().unwrap(), b"");
    assert!(read_frame(&mut input).unwrap().is_none());
}

#[test]
fn a_cut_or_oversized_frame_is_an_error() {
    // The body is shorter than its length says.
    let mut cut = 10_u32.to_le_bytes().to_vec();
    cut.extend(b"abc");
    assert!(read_frame(&mut Cursor::new(cut)).is_err());
    // A length no reply has: nothing is reserved for it.
    let big = u32::MAX.to_le_bytes();
    assert!(read_frame(&mut Cursor::new(big)).is_err());
}

/// A writer whose bytes the test can read after `serve` took it.
struct Shared(Arc<std::sync::Mutex<Vec<u8>>>);

impl Write for Shared {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(b)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// `serve` on a stream of frames, with no model: what it answers, in order, until the input ends.
fn serve_frames(requests: &[Request<'_>]) -> Vec<Reply> {
    let mut wire = Vec::new();
    for r in requests {
        write_frame(&mut wire, &r.to_bytes()).unwrap();
    }
    let out = Arc::new(std::sync::Mutex::new(Vec::new()));
    serve(Cursor::new(wire), Shared(Arc::clone(&out)), |_| {}).unwrap();
    let bytes = out.lock().unwrap().clone();
    let mut bytes = Cursor::new(bytes);
    let mut replies = Vec::new();
    while let Some(body) = read_frame(&mut bytes).unwrap() {
        replies.push(Reply::from_bytes(&body).unwrap());
    }
    replies
}

#[test]
fn serve_without_a_model_fails_the_run_and_goes_on() {
    let run = |id| Request::Transcribe {
        id,
        language: Language::EN,
        prompt: String::new(),
        samples: Cow::Owned(vec![0.0; 16]),
    };
    let replies = serve_frames(&[
        Request::SetAdvanced(Advanced::default()),
        Request::SetTokenTimes(true),
        Request::Cancel(1),
        run(1),
        run(2),
    ]);
    let none = Reply::Failed {
        kind: FailKind::Other,
        message: "no model loaded".into(),
    };
    assert_eq!(replies, [none.clone(), none]);
}

#[test]
fn serve_ends_on_a_request_it_cannot_read() {
    let mut wire = Vec::new();
    write_frame(&mut wire, &[99]).unwrap();
    write_frame(
        &mut wire,
        &Request::Transcribe {
            id: 1,
            language: Language::EN,
            prompt: String::new(),
            samples: Cow::Owned(Vec::new()),
        }
        .to_bytes(),
    )
    .unwrap();
    let mut out = Vec::new();
    serve(Cursor::new(wire), &mut out, |_| {}).unwrap();
    assert!(out.is_empty(), "nothing after a wrong request");
}

#[test]
fn a_transcribe_goes_out_in_pieces_and_reads_back_into_one_buffer() {
    // More than one piece of CHUNK / 4 samples.
    let samples: Vec<f32> = (0..CHUNK / 4 * 3 + 5).map(|i| i as f32 * 0.5).collect();
    let r = Request::Transcribe {
        id: 3,
        language: Language::RU,
        prompt: "слово".into(),
        samples: Cow::Borrowed(&samples),
    };
    let mut streamed = Vec::new();
    r.write_to(&mut streamed).unwrap();
    let mut whole = Vec::new();
    write_frame(&mut whole, &r.to_bytes()).unwrap();
    assert_eq!(streamed, whole, "the same bytes as the one-buffer frame");
    let back = read_request(&mut Cursor::new(streamed)).unwrap().unwrap();
    assert_eq!(back, r);
}

#[test]
fn the_frame_limit_follows_the_recording_cap() {
    assert_eq!(MAX_SAMPLES, 7200 * 16_000, "120 minutes at 16 kHz");
    const { assert!(MAX_FRAME >= MAX_SAMPLES * 4) };
    assert!(!too_long(MAX_SAMPLES));
    assert!(too_long(MAX_SAMPLES + 1));
    // A frame of the cap's size is taken by the reader, one byte over it is not.
    let head = |len: usize| u32::try_from(len).unwrap().to_le_bytes();
    assert_eq!(
        read_len(&mut Cursor::new(head(MAX_FRAME)), MAX_FRAME).unwrap(),
        Some(MAX_FRAME)
    );
    assert!(read_len(&mut Cursor::new(head(MAX_FRAME + 1)), MAX_FRAME).is_err());
    assert!(read_request(&mut Cursor::new(head(MAX_FRAME + 1))).is_err());
}

#[test]
fn a_process_that_cannot_start_is_told_from_no_memory() {
    // ERROR_COMMITMENT_LIMIT and ERROR_NOT_ENOUGH_MEMORY are memory; access denied is not.
    for code in [1455, 8, 14] {
        let e = start_error(&io::Error::from_raw_os_error(code));
        assert!(matches!(e, Error::OutOfMemory), "{code}: {e:?}");
    }
    assert!(matches!(
        start_error(&io::Error::from(io::ErrorKind::OutOfMemory)),
        Error::OutOfMemory
    ));
    let denied = start_error(&io::Error::from_raw_os_error(5));
    assert!(
        matches!(&denied, Error::Start(m) if !m.is_empty()),
        "{denied:?}"
    );
    assert!(
        denied
            .to_string()
            .starts_with("the speech engine process could not start")
    );
}

#[test]
fn a_failure_keeps_the_whisper_cause_in_its_message() {
    let e = Error::Run(whisper_rs::WhisperError::FailedToEncode);
    let cause = std::error::Error::source(&e).unwrap().to_string();
    assert_ne!(cause, "");
    let Reply::Failed { kind, message } = Reply::failed(&e) else {
        panic!("not a failure");
    };
    assert_eq!(kind, FailKind::Other);
    assert_eq!(message, format!("{e}: {cause}"));
    // And it survives the wire.
    let back = reply(&Reply::failed(&e));
    assert!(matches!(back, Reply::Failed { message: m, .. } if m.ends_with(&cause)));
}

/// Stand-ins for a hung worker: a PowerShell that writes some bytes to its stdout, then sleeps.
#[cfg(windows)]
mod hung {
    use std::process::{Child, Command, Stdio};
    use std::time::Instant;

    use super::*;

    /// A process that writes `bytes` to stdout and then does nothing for a minute.
    fn stand_in(bytes: &[u8]) -> Child {
        stand_in_for(bytes, "Start-Sleep 60")
    }

    /// A process that writes `bytes` to stdout and then runs `after` (`""` ends it).
    fn stand_in_for(bytes: &[u8], after: &str) -> Child {
        let list: Vec<String> = bytes.iter().map(u8::to_string).collect();
        let script = if bytes.is_empty() {
            after.to_owned()
        } else {
            format!(
                "$o=[Console]::OpenStandardOutput(); $b=[byte[]]({}); $o.Write($b,0,$b.Length); \
             $o.Flush(); {after}",
                list.join(",")
            )
        };
        Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn running(pid: u32) -> bool {
        let out = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).contains(&pid.to_string())
    }

    fn frame(body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        write_frame(&mut out, body).unwrap();
        out
    }

    const SECS: Duration = Duration::from_secs(1);

    #[test]
    fn a_load_that_is_never_answered_ends_with_the_child_killed() {
        let child = stand_in(&[]);
        let pid = child.id();
        let started = Instant::now();
        let r = Client::load_within(
            child,
            Path::new("m.bin"),
            &DeviceChoice::Cpu,
            &Advanced::default(),
            (None, None),
            SECS,
            Some(SECS),
        );
        assert!(matches!(&r, Err(Error::Worker(m)) if m.contains("loading in time")));
        assert!(started.elapsed() < Duration::from_secs(30));
        assert!(!running(pid), "the silent child is killed");
    }

    #[test]
    fn a_child_that_ignores_a_cancel_is_killed_and_the_run_is_cancelled() {
        let child = stand_in(&frame(
            &Reply::Loaded(LoadInfo {
                device: None,
                warning: None,
                twin: false,
            })
            .to_bytes(),
        ));
        let pid = child.id();
        let mut client = Client::load_within(
            child,
            Path::new("m.bin"),
            &DeviceChoice::Cpu,
            &Advanced::default(),
            (None, None),
            Duration::from_secs(60),
            Some(SECS),
        )
        .unwrap();
        assert!(client.is_alive());
        let started = Instant::now();
        let stop = || true;
        let out = client.transcribe(&[0.0; 16], Language::EN, "", &mut |_| {}, Some(&stop));
        assert!(matches!(out, Err(Error::Cancelled)), "{out:?}");
        assert!(started.elapsed() < Duration::from_secs(20));
        assert!(!client.is_alive());
        assert!(!running(pid), "the hung child is killed");
        let again = client.transcribe(&[0.0; 16], Language::EN, "", &mut |_| {}, None);
        assert!(
            matches!(again, Err(Error::Worker(_))),
            "a dead client runs nothing"
        );
    }

    #[test]
    fn a_child_that_stopped_reading_is_killed_and_the_frame_write_ends() {
        let child = stand_in(&loaded_frame());
        let pid = child.id();
        let mut client = load_stand_in(child);
        client.write_wait = SECS;
        // Far more than a pipe holds, and the stand-in never reads its input.
        let samples = vec![0.0; 1 << 20];
        let started = Instant::now();
        let out = client.transcribe(&samples, Language::EN, "", &mut |_| {}, None);
        assert!(matches!(out, Err(Error::Stalled)), "{out:?}");
        assert!(started.elapsed() < Duration::from_secs(20));
        assert!(!client.is_alive());
        assert!(!running(pid), "the child that stopped reading is killed");
    }

    /// A cancel does not wait out the whole stall limit, and it is a cancel, not a failure that the
    /// daemon would answer with a new child and the same job.
    #[test]
    fn a_cancel_during_a_stalled_frame_write_kills_the_child_and_cancels_the_run() {
        let child = stand_in(&loaded_frame());
        let pid = child.id();
        let mut client = load_stand_in(child);
        client.write_wait = Duration::from_secs(300);
        let samples = vec![0.0; 1 << 20];
        let started = Instant::now();
        let stop = || true;
        let out = client.transcribe(&samples, Language::EN, "", &mut |_| {}, Some(&stop));
        assert!(matches!(out, Err(Error::Cancelled)), "{out:?}");
        assert!(started.elapsed() < Duration::from_secs(20));
        assert!(!client.is_alive());
        assert!(!running(pid), "the child is killed");
    }

    /// A child that answers the load and then exits.
    fn loaded_frame() -> Vec<u8> {
        frame(
            &Reply::Loaded(LoadInfo {
                device: None,
                warning: None,
                twin: false,
            })
            .to_bytes(),
        )
    }

    fn load_stand_in(child: Child) -> Client {
        Client::load_within(
            child,
            Path::new("m.bin"),
            &DeviceChoice::Cpu,
            &Advanced::default(),
            (None, None),
            Duration::from_secs(60),
            Some(SECS),
        )
        .unwrap()
    }

    /// A child that died is a dead client (the daemon starts a fresh child on the same device); a
    /// failure the child reports itself leaves it alive (that one is the engine's verdict).
    #[test]
    fn a_child_that_died_is_a_dead_client_and_one_that_reports_a_failure_is_not() {
        let mut client = load_stand_in(stand_in_for(&loaded_frame(), ""));
        let out = client.transcribe(&[0.0; 16], Language::EN, "", &mut |_| {}, None);
        assert!(matches!(out, Err(Error::Worker(_))), "{out:?}");
        assert!(!client.is_alive(), "the pipe broke: the child is gone");

        let mut wire = loaded_frame();
        wire.extend(frame(
            &Reply::Failed {
                kind: FailKind::Other,
                message: "device lost".into(),
            }
            .to_bytes(),
        ));
        let mut client = load_stand_in(stand_in(&wire));
        let out = client.transcribe(&[0.0; 16], Language::EN, "", &mut |_| {}, None);
        assert!(
            matches!(&out, Err(Error::Worker(m)) if m == "device lost"),
            "{out:?}"
        );
        assert!(client.is_alive(), "its own failure is not a lost child");
    }

    #[test]
    fn the_device_list_child_is_killed_after_its_frame_not_waited_for() {
        let child = stand_in(&frame(&Reply::Devices(Vec::new()).to_bytes()));
        let pid = child.id();
        let started = Instant::now();
        let list = read_devices(child, Duration::from_secs(60)).unwrap();
        assert_eq!(list.len(), 0);
        // The child sleeps a minute after its frame, as a hung teardown would.
        assert!(started.elapsed() < Duration::from_secs(30));
        assert!(!running(pid));
    }
}

/// The hook runs once per reply (a Load and each job answer), not for a request that has no reply,
/// and is told the model is not on a GPU while none is loaded.
#[test]
fn the_after_reply_hook_runs_once_per_reply() {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    static GPU: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let run = |id| Request::Transcribe {
        id,
        language: Language::EN,
        prompt: String::new(),
        samples: Cow::Owned(vec![0.0; 16]),
    };
    let mut wire = Vec::new();
    for r in [Request::SetTokenTimes(true), run(1), run(2)] {
        write_frame(&mut wire, &r.to_bytes()).unwrap();
    }
    let mut out = Vec::new();
    serve(Cursor::new(wire), &mut out, |gpu| {
        CALLS.fetch_add(1, Ordering::SeqCst);
        GPU.fetch_or(gpu, Ordering::SeqCst);
    })
    .unwrap();
    assert_eq!(CALLS.load(Ordering::SeqCst), 2);
    assert!(!GPU.load(Ordering::SeqCst), "no model, no GPU");
    // The real hook is harmless on the test process too.
    trim_memory(false);
    trim_memory(true);
}

/// Only a model in VRAM is trimmed: on the CPU the weights are process memory and the next job
/// would fault them all back; a failed load has nothing to trim.
#[test]
fn only_a_gpu_model_is_trimmed() {
    let on = |device: Option<&str>| LoadInfo {
        device: device.map(str::to_owned),
        warning: None,
        twin: false,
    };
    assert!(runs_on_gpu(Some(&on(Some("Vulkan0")))));
    assert!(!runs_on_gpu(Some(&on(None))), "CPU");
    assert!(!runs_on_gpu(None), "no model");
}
