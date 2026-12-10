//! Whisper in a child process of the same exe (ARCHITECTURE section 8, ROADMAP R6.2).
//!
//! Why: ggml-vulkan keeps its device (and the driver DLLs) until the process exits, so a daemon
//! that loaded a model once never returned to its idle size. The model lives in a child that
//! exits on unload; the daemon never loads ggml itself.
//!
//! Design:
//! - `<exe> --whisper-child` is the child: it serves requests on stdin and answers on stdout.
//!   `--whisper-child --list-devices` writes the GPU list as one `Devices` frame and exits.
//! - A frame is a `u32` LE body length, then the body, whose first byte is the tag. Load and
//!   `SetAdvanced` carry JSON (the config types already have serde); audio and the transcript are
//!   binary little-endian, so a NaN or a non-UTF-8 byte cannot break a reply.
//! - Daemon to child: `Load`, `SetAdvanced`, `SetTokenTimes`, `Transcribe(id, ..)`, `Cancel(id)`. Child to
//!   daemon: `Loaded`, `Progress`, `Transcript`, `Failed(kind, message)`, `Devices`. A failure travels as
//!   a kind, so out of memory and cancelled come back as [`Error::OutOfMemory`] and
//!   [`Error::Cancelled`]; anything else is [`Error::Worker`].
//! - A reader thread of the child sets the abort flag on `Cancel(id)`, so a run that is being
//!   stopped answers at once. A cancel of an older run is ignored by its id.
//! - End of stdin ends the child: dropping the [`Client`] is the unload. A child that dies is an
//!   error for the job in hand, and the next load starts a fresh one.
//! - No frame content (text, prompt, audio) is ever logged; the child logs nothing.

use std::borrow::Cow;
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use oxi_core::audio::SAMPLE_RATE;
use oxi_core::config::{Advanced, Audio};
use oxi_core::device::{Device, DeviceChoice};
use oxi_core::machine::EngineWarning;
use oxi_core::types::{Language, Millis};
use oxi_platform::video_memory::BudgetWatch;

use crate::{
    Cancel, Engine, Error, LoadInfo, Placing, Segment, Transcript, Word, list_devices, placing,
};

/// The hidden first argument that makes the exe a whisper child.
pub const CHILD_ARG: &str = "--whisper-child";
/// With [`CHILD_ARG`]: print the GPU list and exit.
pub const LIST_ARG: &str = "--list-devices";

/// Samples of the longest recording the app takes ([`Audio::MAX_SECONDS_CAP`], 120 minutes).
const MAX_SAMPLES: usize = Audio::MAX_SECONDS_CAP as usize * SAMPLE_RATE as usize;
/// The longest request frame: the samples as f32 (460.8 MB for 120 minutes) and room for the
/// language and the prompt. A longer run is refused by the client before anything is sent
/// ([`Error::TooLong`]); the config clamps `audio.max_seconds` to the cap.
const MAX_FRAME: usize = MAX_SAMPLES * 4 + (1 << 20);
/// The longest reply frame: a transcript of two hours is a few hundred KB.
const MAX_REPLY: usize = 64 << 20;
/// Bytes of samples written or read at a time.
const CHUNK: usize = 1 << 16;
/// How often a run in hand looks at its cancel check.
const POLL: Duration = Duration::from_millis(20);
/// How long a dropped client lets its child end by itself before killing it.
const EXIT_WAIT: Duration = Duration::from_secs(2);
/// How long a child on a GPU may take to answer a Cancel before it counts as hung (a stuck driver)
/// and is killed. whisper looks at the abort flag only between graph runs, so a run on the CPU
/// may take minutes to answer on a slow or busy machine (CI saw over 5 s on tiny): a CPU child is
/// never killed for a slow answer, as the in-process engine was never stopped either.
const GPU_STOP_WAIT: Duration = Duration::from_secs(30);
/// A load may take this long, and this long more for each GiB of model: a cold read from a slow
/// disk and a driver that compiles its shaders both count.
const LOAD_WAIT: Duration = Duration::from_secs(60);
const LOAD_WAIT_PER_GIB: Duration = Duration::from_secs(20);
/// A Transcribe frame whose pipe takes no byte for this long means the child stopped reading (it
/// is suspended by a debugger or a tool, or hung): it is killed. A child that reads at all, even
/// slowly, keeps resetting the wait.
const WRITE_STALL: Duration = Duration::from_secs(30);
/// The same wait once the run is cancelled: a person is waiting for the cancel, and a child that
/// takes no byte for this long is not going to read the rest of a frame it is about to be told to
/// drop.
const CANCEL_WRITE_WAIT: Duration = Duration::from_secs(2);

/// The calling thread's id, for [`unblock`] (0 where there is none).
#[cfg(windows)]
fn thread_id() -> u32 {
    // SAFETY: no preconditions.
    unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() }
}

#[cfg(not(windows))]
fn thread_id() -> u32 {
    0
}

/// Ends the blocking pipe write the thread `id` may be in. A killed child closes its end of the
/// pipe, which ends the write; this covers a read end another process still holds.
#[cfg(windows)]
fn unblock(id: u32) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::IO::CancelSynchronousIo;
    use windows_sys::Win32::System::Threading::{OpenThread, THREAD_TERMINATE};
    // SAFETY: the handle is opened here and closed here; a thread that is not in a synchronous
    // call is left alone, and one that is gone makes `OpenThread` fail.
    unsafe {
        let thread = OpenThread(THREAD_TERMINATE, 0, id);
        if !thread.is_null() {
            CancelSynchronousIo(thread);
            CloseHandle(thread);
        }
    }
}

#[cfg(not(windows))]
fn unblock(_: u32) {}

/// A writer that counts what went into `inner`, so a watcher can tell a slow pipe from a stopped one.
struct Counted<'a, W> {
    inner: &'a mut W,
    bytes: &'a AtomicUsize,
}

impl<W: Write> Write for Counted<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.bytes.fetch_add(n, Ordering::Relaxed);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_owned())
}

fn ended() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "whisper worker ended")
}

// ---- frames ----

fn write_frame(out: &mut impl Write, body: &[u8]) -> io::Result<()> {
    let len = u32::try_from(body.len()).map_err(|_| invalid("frame too long"))?;
    out.write_all(&len.to_le_bytes())?;
    out.write_all(body)?;
    out.flush()
}

/// The length of the next frame; `None` when the stream ended between frames.
fn read_len(input: &mut impl Read, max: usize) -> io::Result<Option<usize>> {
    let mut head = [0_u8; 4];
    match input.read_exact(&mut head) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(head) as usize;
    if len > max {
        return Err(invalid("frame too long"));
    }
    Ok(Some(len))
}

/// The next reply frame body; `None` when the stream ended between frames.
fn read_frame(input: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let Some(len) = read_len(input, MAX_REPLY)? else {
        return Ok(None);
    };
    // Read what comes, not `vec![0; len]`: a wrong length reserves nothing.
    let mut body = Vec::new();
    input.take(len as u64).read_to_end(&mut body)?;
    if body.len() == len {
        Ok(Some(body))
    } else {
        Err(ended())
    }
}

fn get<const N: usize>(input: &mut impl Read) -> io::Result<[u8; N]> {
    let mut a = [0; N];
    input.read_exact(&mut a)?;
    Ok(a)
}

fn get_str(input: &mut impl Read) -> io::Result<String> {
    let n = u32::from_le_bytes(get(input)?) as usize;
    let mut s = Vec::new();
    input.take(n as u64).read_to_end(&mut s)?;
    if s.len() != n {
        return Err(ended());
    }
    String::from_utf8(s).map_err(|_| invalid("not utf-8"))
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&u32::try_from(s.len()).unwrap_or(u32::MAX).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}

fn put_opt_str(out: &mut Vec<u8>, s: Option<&str>) {
    out.push(u8::from(s.is_some()));
    if let Some(s) = s {
        put_str(out, s);
    }
}

fn put_opt_ms(out: &mut Vec<u8>, t: Option<Millis>) {
    out.push(u8::from(t.is_some()));
    if let Some(t) = t {
        out.extend_from_slice(&t.0.to_le_bytes());
    }
}

/// A reader over one frame body; a short or wrong body is `InvalidData`.
struct Cur<'a>(&'a [u8]);

impl<'a> Cur<'a> {
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        if self.0.len() < n {
            return Err(invalid("short frame"));
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        let mut a = [0; N];
        a.copy_from_slice(self.take(N)?);
        Ok(a)
    }

    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.array::<1>()?[0])
    }

    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn f32(&mut self) -> io::Result<f32> {
        Ok(f32::from_le_bytes(self.array()?))
    }

    fn ms(&mut self) -> io::Result<Millis> {
        Ok(Millis(u64::from_le_bytes(self.array()?)))
    }

    fn str(&mut self) -> io::Result<String> {
        let n = self.u32()? as usize;
        String::from_utf8(self.take(n)?.to_vec()).map_err(|_| invalid("not utf-8"))
    }

    fn opt_str(&mut self) -> io::Result<Option<String>> {
        if self.u8()? == 0 {
            return Ok(None);
        }
        self.str().map(Some)
    }

    fn opt_ms(&mut self) -> io::Result<Option<Millis>> {
        if self.u8()? == 0 {
            return Ok(None);
        }
        self.ms().map(Some)
    }

    /// A count that the rest of the frame could still hold at `each` bytes an item.
    fn count(&mut self, each: usize) -> io::Result<usize> {
        let n = self.u32()? as usize;
        if n.saturating_mul(each) > self.0.len() {
            return Err(invalid("count past the frame"));
        }
        Ok(n)
    }
}

// ---- requests ----

/// What the daemon asks of the child.
#[derive(Debug, Clone, PartialEq)]
pub enum Request<'a> {
    Load {
        path: PathBuf,
        choice: DeviceChoice,
        adv: Advanced,
        /// Present for "Auto": the child places the model itself ([`crate::Placing`]).
        placing: Option<Placing>,
    },
    SetAdvanced(Advanced),
    SetTokenTimes(bool),
    /// `id` names the run for a later [`Request::Cancel`].
    Transcribe {
        id: u32,
        language: Language,
        prompt: String,
        samples: Cow<'a, [f32]>,
    },
    Cancel(u32),
}

const LOAD: u8 = 1;
const SET_ADVANCED: u8 = 2;
const SET_TOKEN_TIMES: u8 = 3;
const TRANSCRIBE: u8 = 4;
const CANCEL: u8 = 5;

/// The start of a Transcribe body: the tag, the run id, the language and the prompt. The samples
/// follow it to the end of the frame.
fn transcribe_head(id: u32, language: Language, prompt: &str) -> Vec<u8> {
    let mut out = vec![TRANSCRIBE];
    out.extend_from_slice(&id.to_le_bytes());
    put_str(&mut out, language.as_str());
    put_str(&mut out, prompt);
    out
}

impl Request<'_> {
    /// The whole frame to `out`. A Transcribe goes out in pieces, straight from the caller's
    /// samples: no second copy of a recording (460.8 MB at 120 minutes) is made to send it.
    fn write_to(&self, out: &mut impl Write) -> io::Result<()> {
        let Self::Transcribe {
            id,
            language,
            prompt,
            samples,
        } = self
        else {
            return write_frame(out, &self.to_bytes());
        };
        let head = transcribe_head(*id, *language, prompt);
        let len =
            u32::try_from(head.len() + samples.len() * 4).map_err(|_| invalid("frame too long"))?;
        out.write_all(&len.to_le_bytes())?;
        out.write_all(&head)?;
        let mut piece = Vec::with_capacity(CHUNK);
        for part in samples.chunks(CHUNK / 4) {
            piece.clear();
            piece.extend(part.iter().flat_map(|s| s.to_le_bytes()));
            out.write_all(&piece)?;
        }
        out.flush()
    }

    fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        match self {
            Self::Load {
                path,
                choice,
                adv,
                placing,
            } => {
                out.push(LOAD);
                // Fails only for a path that is not UTF-8: the child then reads nothing it can
                // use, ends, and the load answers `Error::Worker`.
                out.extend(serde_json::to_vec(&(path, choice, adv, placing)).unwrap_or_default());
            }
            Self::SetAdvanced(adv) => {
                out.push(SET_ADVANCED);
                out.extend(serde_json::to_vec(adv).unwrap_or_default());
            }
            Self::SetTokenTimes(on) => out.extend([SET_TOKEN_TIMES, u8::from(*on)]),
            Self::Transcribe {
                id,
                language,
                prompt,
                samples,
            } => {
                out.reserve(samples.len() * 4 + prompt.len() + 32);
                out.extend(transcribe_head(*id, *language, prompt));
                for s in samples.iter() {
                    out.extend_from_slice(&s.to_le_bytes());
                }
            }
            Self::Cancel(id) => {
                out.push(CANCEL);
                out.extend_from_slice(&id.to_le_bytes());
            }
        }
        out
    }

    #[cfg(test)]
    fn from_bytes(body: &[u8]) -> io::Result<Request<'static>> {
        decode_request(&mut &*body, body.len())
    }
}

/// The next request; `None` when the stream ended between frames.
fn read_request(input: &mut impl Read) -> io::Result<Option<Request<'static>>> {
    match read_len(input, MAX_FRAME)? {
        Some(len) => decode_request(input, len).map(Some),
        None => Ok(None),
    }
}

/// The request in the next `len` bytes of `input`. The samples of a Transcribe are read into the
/// one `Vec<f32>` that the run uses, a piece at a time: never a second copy of the frame.
fn decode_request(input: &mut impl Read, len: usize) -> io::Result<Request<'static>> {
    let mut input = input.take(len as u64);
    let tag = get::<1>(&mut input)?[0];
    if tag == TRANSCRIBE {
        let id = u32::from_le_bytes(get(&mut input)?);
        let language = get_str(&mut input)?
            .parse()
            .map_err(|_| invalid("unknown language"))?;
        let prompt = get_str(&mut input)?;
        let mut left = usize::try_from(input.limit()).map_err(|_| invalid("frame too long"))?;
        if !left.is_multiple_of(4) {
            return Err(invalid("samples are not whole floats"));
        }
        let mut samples = Vec::new();
        samples
            .try_reserve_exact(left / 4)
            .map_err(|_| invalid("no room for the samples"))?;
        let mut piece = vec![0_u8; left.min(CHUNK)];
        while left > 0 {
            let n = left.min(piece.len());
            input.read_exact(&mut piece[..n])?;
            samples.extend(
                piece[..n]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|b| f32::from_le_bytes(*b)),
            );
            left -= n;
        }
        return Ok(Request::Transcribe {
            id,
            language,
            prompt,
            samples: Cow::Owned(samples),
        });
    }
    let mut rest = Vec::new();
    input.read_to_end(&mut rest)?;
    if rest.len() + 1 != len {
        return Err(ended());
    }
    let mut c = Cur(&rest);
    let bad_json = |_| invalid("bad json");
    Ok(match tag {
        LOAD => {
            let (path, choice, adv, placing) = serde_json::from_slice(c.0).map_err(bad_json)?;
            Request::Load {
                path,
                choice,
                adv,
                placing,
            }
        }
        SET_ADVANCED => Request::SetAdvanced(serde_json::from_slice(c.0).map_err(bad_json)?),
        SET_TOKEN_TIMES => Request::SetTokenTimes(c.u8()? != 0),
        CANCEL => Request::Cancel(c.u32()?),
        _ => return Err(invalid("unknown request")),
    })
}

// ---- replies ----

/// Why a request failed, as far as the daemon tells the causes apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailKind {
    Other,
    OutOfMemory,
    Cancelled,
}

impl FailKind {
    fn of(e: &Error) -> Self {
        match e {
            Error::OutOfMemory => Self::OutOfMemory,
            Error::Cancelled => Self::Cancelled,
            _ => Self::Other,
        }
    }

    /// The error the daemon sees: the same variants an in-process engine gives.
    #[must_use]
    pub fn error(self, message: String) -> Error {
        match self {
            Self::OutOfMemory => Error::OutOfMemory,
            Self::Cancelled => Error::Cancelled,
            Self::Other => Error::Worker(message),
        }
    }
}

/// What the child answers.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Loaded(LoadInfo),
    /// Percent of the run in hand.
    Progress(u8),
    Transcript(Transcript),
    Failed {
        kind: FailKind,
        message: String,
    },
    Devices(Vec<Device>),
    /// Unasked, while a model sits on a card: the OS cut the graphics memory budget below what the
    /// model needs (both in MiB). The client's reader thread takes it; no request waits for it.
    MemoryLow {
        budget_mib: u32,
        need_mib: u32,
    },
    /// Unasked, once, while a model runs off its card for lack of graphics memory (on the
    /// processor, or as its compact file): the card has room for the full model again (free and
    /// need, in MiB), enough above what a load takes that it will not flap.
    MemoryRoom {
        free_mib: u32,
        need_mib: u32,
    },
}

/// What the child tells a [`Client`]'s hook without being asked (in MiB).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Memory {
    /// The OS cut the budget below what the loaded model needs.
    Low { budget_mib: u32, need_mib: u32 },
    /// The card has room for the full model that now runs elsewhere.
    Room { free_mib: u32, need_mib: u32 },
}

const LOADED: u8 = 1;
const PROGRESS: u8 = 2;
const TRANSCRIPT: u8 = 3;
const FAILED: u8 = 4;
const DEVICES: u8 = 5;
const MEMORY_LOW: u8 = 6;
const MEMORY_ROOM: u8 = 7;

impl Reply {
    fn failed(e: &Error) -> Self {
        Self::Failed {
            kind: FailKind::of(e),
            message: chain(e),
        }
    }

    fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        match self {
            Self::Loaded(info) => {
                out.push(LOADED);
                put_opt_str(&mut out, info.device.as_deref());
                match &info.warning {
                    None => out.push(0),
                    Some(EngineWarning::CpuFallback { reason }) => {
                        out.push(1);
                        put_str(&mut out, reason);
                    }
                    Some(EngineWarning::GpuNotFound { name }) => {
                        out.push(2);
                        put_str(&mut out, name);
                    }
                    Some(EngineWarning::AutoPlaced { reason }) => {
                        out.push(3);
                        put_str(&mut out, reason);
                    }
                }
                out.push(u8::from(info.twin));
            }
            Self::MemoryLow {
                budget_mib,
                need_mib,
            } => {
                out.push(MEMORY_LOW);
                out.extend_from_slice(&budget_mib.to_le_bytes());
                out.extend_from_slice(&need_mib.to_le_bytes());
            }
            Self::MemoryRoom { free_mib, need_mib } => {
                out.push(MEMORY_ROOM);
                out.extend_from_slice(&free_mib.to_le_bytes());
                out.extend_from_slice(&need_mib.to_le_bytes());
            }
            Self::Progress(percent) => out.extend([PROGRESS, *percent]),
            Self::Transcript(t) => {
                out.push(TRANSCRIPT);
                out.extend_from_slice(&u32::try_from(t.segments.len()).unwrap_or(0).to_le_bytes());
                for s in &t.segments {
                    put_str(&mut out, &s.text);
                    out.extend_from_slice(&s.t0.0.to_le_bytes());
                    out.extend_from_slice(&s.t1.0.to_le_bytes());
                    out.extend_from_slice(&s.no_speech_prob.to_le_bytes());
                    out.extend_from_slice(&u32::try_from(s.words.len()).unwrap_or(0).to_le_bytes());
                    for w in &s.words {
                        put_str(&mut out, &w.text);
                        out.extend_from_slice(&w.p.to_le_bytes());
                        put_opt_ms(&mut out, w.t0);
                        put_opt_ms(&mut out, w.t1);
                    }
                }
            }
            Self::Failed { kind, message } => {
                out.extend([FAILED, *kind as u8]);
                put_str(&mut out, message);
            }
            Self::Devices(list) => {
                out.push(DEVICES);
                out.extend_from_slice(&u32::try_from(list.len()).unwrap_or(0).to_le_bytes());
                for d in list {
                    put_str(&mut out, &d.name);
                    put_str(&mut out, &d.description);
                    out.push(u8::from(d.uma));
                }
            }
        }
        out
    }

    fn from_bytes(body: &[u8]) -> io::Result<Self> {
        let mut c = Cur(body);
        Ok(match c.u8()? {
            LOADED => {
                let device = c.opt_str()?;
                let warning = match c.u8()? {
                    0 => None,
                    1 => Some(EngineWarning::CpuFallback { reason: c.str()? }),
                    2 => Some(EngineWarning::GpuNotFound { name: c.str()? }),
                    3 => Some(EngineWarning::AutoPlaced { reason: c.str()? }),
                    _ => return Err(invalid("unknown warning")),
                };
                Self::Loaded(LoadInfo {
                    device,
                    warning,
                    twin: c.u8()? != 0,
                })
            }
            MEMORY_LOW => Self::MemoryLow {
                budget_mib: c.u32()?,
                need_mib: c.u32()?,
            },
            MEMORY_ROOM => Self::MemoryRoom {
                free_mib: c.u32()?,
                need_mib: c.u32()?,
            },
            PROGRESS => Self::Progress(c.u8()?),
            TRANSCRIPT => {
                let mut segments = Vec::new();
                for _ in 0..c.count(24)? {
                    let text = c.str()?;
                    let (t0, t1, no_speech_prob) = (c.ms()?, c.ms()?, c.f32()?);
                    let mut words = Vec::new();
                    for _ in 0..c.count(10)? {
                        words.push(Word {
                            text: c.str()?,
                            p: c.f32()?,
                            t0: c.opt_ms()?,
                            t1: c.opt_ms()?,
                        });
                    }
                    segments.push(Segment {
                        text,
                        t0,
                        t1,
                        no_speech_prob,
                        words,
                    });
                }
                Self::Transcript(Transcript { segments })
            }
            FAILED => {
                let kind = match c.u8()? {
                    1 => FailKind::OutOfMemory,
                    2 => FailKind::Cancelled,
                    _ => FailKind::Other,
                };
                Self::Failed {
                    kind,
                    message: c.str()?,
                }
            }
            DEVICES => {
                let mut list = Vec::new();
                for _ in 0..c.count(9)? {
                    list.push(Device {
                        name: c.str()?,
                        description: c.str()?,
                        uma: c.u8()? != 0,
                    });
                }
                Self::Devices(list)
            }
            _ => return Err(invalid("unknown reply")),
        })
    }
}

// ---- the child ----

/// The child's whole life: [`CHILD_ARG`] was the first argument, `list` says [`LIST_ARG`] was
/// the second. Returns the process exit code.
#[must_use]
pub fn child_main(list: bool) -> i32 {
    let ended = if list {
        write_frame(
            &mut io::stdout(),
            &Reply::Devices(list_devices()).to_bytes(),
        )
    } else {
        serve(io::stdin(), io::stdout(), trim_memory)
    };
    i32::from(ended.is_err())
}

/// What the child's main loop is told: a request of the daemon, the budget wait's alarm, or the end
/// of the daemon's input.
enum Inbound {
    Request(Request<'static>),
    Alarm(placing::Alarm),
    End,
}

/// A `Load`: the model, the wait for the graphics memory budget while it sits on a card the OS
/// reported a budget for (its alarm comes back through `alarm`), and the reply.
fn load_request(
    path: &Path,
    choice: &DeviceChoice,
    adv: &Advanced,
    placing: Option<&Placing>,
    alarm: &mpsc::Sender<Inbound>,
) -> (Option<Engine>, Option<BudgetWatch>, Reply) {
    match placing::load(path, choice, adv, placing) {
        Ok(placed) => {
            let info = placed.engine.info().clone();
            let wait = placed.watch.and_then(|spec| {
                let alarm = alarm.clone();
                placing::start_watch(spec, move |a| {
                    let _ = alarm.send(Inbound::Alarm(a));
                })
            });
            (Some(placed.engine), wait, Reply::Loaded(info))
        }
        Err(e) => (None, None, Reply::failed(&e)),
    }
}

/// Whole MiB, saturating for the wire.
fn mib(bytes: u64) -> u32 {
    u32::try_from(bytes >> 20).unwrap_or(u32::MAX)
}

/// Answers the requests of `input` on `output` until `input` ends; the model is freed on return.
/// `after_reply` runs once each reply is written and flushed, told whether the model is on a GPU.
fn serve(
    input: impl Read + Send + 'static,
    mut output: impl Write,
    after_reply: fn(bool),
) -> io::Result<()> {
    let cancelled = Arc::new(AtomicU32::new(0));
    let (tx, requests) = mpsc::channel();
    let flag = Arc::clone(&cancelled);
    let wait_tx = tx.clone();
    thread::Builder::new()
        .name("whisper-requests".into())
        .spawn(move || {
            let mut input = BufReader::new(input);
            while let Ok(Some(request)) = read_request(&mut input) {
                match request {
                    Request::Cancel(id) => flag.store(id, Ordering::Release),
                    request => {
                        if tx.send(Inbound::Request(request)).is_err() {
                            break;
                        }
                    }
                }
            }
            // The budget wait holds a sender too, so the channel would not close by itself.
            let _ = tx.send(Inbound::End);
        })?;
    let mut engine: Option<Engine> = None;
    // Alive while the model sits on a card the OS reported a budget for; ends with it.
    let mut budget_wait: Option<BudgetWatch> = None;
    for inbound in requests {
        let request = match inbound {
            Inbound::Request(request) => request,
            Inbound::Alarm(alarm) => {
                // Between jobs only: a run in hand is answered first.
                let reply = match alarm {
                    placing::Alarm::Low { budget, need } => Reply::MemoryLow {
                        budget_mib: mib(budget),
                        need_mib: mib(need),
                    },
                    placing::Alarm::Room { free, need } => Reply::MemoryRoom {
                        free_mib: mib(free),
                        need_mib: mib(need),
                    },
                };
                write_frame(&mut output, &reply.to_bytes())?;
                continue;
            }
            Inbound::End => break,
        };
        let reply = match request {
            Request::Load {
                path,
                choice,
                adv,
                placing,
            } => {
                // The old model goes first: two would not fit the memory one needs.
                let _ = (engine.take(), budget_wait.take());
                let (loaded, wait, reply) =
                    load_request(&path, &choice, &adv, placing.as_ref(), &wait_tx);
                (engine, budget_wait) = (loaded, wait);
                reply
            }
            Request::SetAdvanced(adv) => {
                if let Some(e) = &mut engine {
                    e.set_advanced(&adv);
                }
                continue;
            }
            Request::SetTokenTimes(on) => {
                if let Some(e) = &mut engine {
                    e.set_token_times(on);
                }
                continue;
            }
            Request::Transcribe {
                id,
                language,
                prompt,
                samples,
            } => match &mut engine {
                None => Reply::Failed {
                    kind: FailKind::Other,
                    message: "no model loaded".into(),
                },
                Some(model) => {
                    // `Cancel` is 'static: the closure owns its handle on the flag.
                    let flag = Arc::clone(&cancelled);
                    let stop = move || flag.load(Ordering::Acquire) == id;
                    // A daemon that went away is seen on the reply that follows.
                    let mut progress = |percent| {
                        let _ = write_frame(&mut output, &Reply::Progress(percent).to_bytes());
                    };
                    let run = model.transcribe_with(
                        &samples,
                        language,
                        &prompt,
                        Some(&mut progress),
                        Some(&stop),
                    );
                    match run {
                        Ok(t) => Reply::Transcript(t),
                        Err(e) => Reply::failed(&e),
                    }
                }
            },
            Request::Cancel(_) => continue,
        };
        write_frame(&mut output, &reply.to_bytes())?;
        after_reply(runs_on_gpu(engine.as_ref().map(Engine::info)));
    }
    Ok(())
}

/// Whether a model with this load answer sits in VRAM (its weights are not host memory).
fn runs_on_gpu(info: Option<&LoadInfo>) -> bool {
    info.is_some_and(|i| i.device.is_some())
}

/// Hands the idle pages of a GPU child back to the OS once the reply is out (never before it, so the
/// daemon is not kept waiting): the weights sit in VRAM and a job touches about 60 MB of host memory,
/// but load staging and driver pages stayed resident for nothing. Measured: idle private working set
/// 128 MB to under 20 MB, no speed change. Never on the CPU: there the weights (1.5 to 3 GB) are
/// ordinary process memory, and the next job would fault them all back.
#[cfg(windows)]
fn trim_memory(on_gpu: bool) {
    use windows_sys::Win32::System::ProcessStatus::K32EmptyWorkingSet;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    if !on_gpu {
        return;
    }
    // SAFETY: the pseudo-handle of this process is always valid; a failure only leaves the pages.
    unsafe { K32EmptyWorkingSet(GetCurrentProcess()) };
}

#[cfg(not(windows))]
fn trim_memory(_on_gpu: bool) {}

// ---- the daemon's side ----

/// Called on the reader thread of a [`Client`] when the child, unasked, reports the graphics memory
/// changing for its model (see [`Memory`]). It must not block.
pub type MemoryHook = Box<dyn Fn(Memory) + Send>;

/// Reads replies of `out` on a thread of its own; the last item is the error that ended it. A
/// `MemoryLow` goes to `on_memory` and no further: no request waits for it, and the thread is the one
/// that is blocked on the pipe while the model is idle.
fn read_replies(
    out: impl Read + Send + 'static,
    on_memory: Option<MemoryHook>,
) -> Result<Receiver<io::Result<Reply>>, Error> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("whisper-replies".into())
        .spawn(move || {
            let mut out = BufReader::new(out);
            loop {
                let reply = match read_frame(&mut out) {
                    Ok(Some(body)) => Reply::from_bytes(&body),
                    Ok(None) => Err(ended()),
                    Err(e) => Err(e),
                };
                let told = match reply {
                    Ok(Reply::MemoryLow {
                        budget_mib,
                        need_mib,
                    }) => Some(Memory::Low {
                        budget_mib,
                        need_mib,
                    }),
                    Ok(Reply::MemoryRoom { free_mib, need_mib }) => {
                        Some(Memory::Room { free_mib, need_mib })
                    }
                    _ => None,
                };
                if let Some(told) = told {
                    if let Some(hook) = &on_memory {
                        hook(told);
                    }
                    continue;
                }
                let last = reply.is_err();
                if tx.send(reply).is_err() || last {
                    break;
                }
            }
        })
        .map_err(|e| Error::Worker(e.to_string()))?;
    Ok(rx)
}

/// `e` and every cause under it, `": "` apart: `Display` of a `thiserror` error alone drops the
/// whisper message that says why. Never holds dictated text.
fn chain(e: &dyn std::error::Error) -> String {
    let mut text = e.to_string();
    let mut cause = e.source();
    while let Some(c) = cause {
        text.push_str(": ");
        text.push_str(&c.to_string());
        cause = c.source();
    }
    text
}

/// The error of a worker process that could not be started: no memory for it (the commit limit,
/// the address space), or anything else the OS says (a policy that blocks it).
#[must_use]
pub fn start_error(e: &io::Error) -> Error {
    // ERROR_NOT_ENOUGH_MEMORY, ERROR_OUTOFMEMORY, ERROR_COMMITMENT_LIMIT
    const NO_MEMORY: [i32; 3] = [8, 14, 1455];
    if e.kind() == io::ErrorKind::OutOfMemory
        || e.raw_os_error().is_some_and(|c| NO_MEMORY.contains(&c))
    {
        Error::OutOfMemory
    } else {
        Error::Start(e.to_string())
    }
}

fn worker_error(e: &io::Error) -> Error {
    Error::Worker(e.to_string())
}

/// A loaded model in a child process. Dropping it is the unload: the child gets the end of its
/// input, frees the model and exits; one that stays is killed.
pub struct Client {
    child: Child,
    input: Option<ChildStdin>,
    replies: Receiver<io::Result<Reply>>,
    info: LoadInfo,
    last_run: u32,
    /// The child was killed (it did not answer in time): this client runs nothing more.
    dead: bool,
    /// How long a Cancel may go unanswered; `None` waits for the answer however long it takes.
    stop_wait: Option<Duration>,
    /// How long a Transcribe frame may go without a byte taken by the child ([`WRITE_STALL`]).
    write_wait: Duration,
}

/// A recording of `samples` is more than the frame limit holds (the 120-minute cap).
fn too_long(samples: usize) -> bool {
    samples > MAX_SAMPLES
}

/// How long a Cancel may go unanswered: `explicit` when given, else [`GPU_STOP_WAIT`] on a GPU
/// and no limit on the CPU.
fn cancel_wait(explicit: Option<Duration>, info: &LoadInfo) -> Option<Duration> {
    explicit.or_else(|| info.device.is_some().then_some(GPU_STOP_WAIT))
}

/// How long a load of the model file at `path` may take.
fn load_wait(path: &Path) -> Duration {
    let gib = std::fs::metadata(path).map_or(0, |m| m.len() >> 30);
    LOAD_WAIT + LOAD_WAIT_PER_GIB * u32::try_from(gib).unwrap_or(u32::MAX)
}

impl Client {
    /// Loads the model in `child`, a fresh process started with [`CHILD_ARG`] and piped stdin and
    /// stdout. `child` ends with the error too.
    ///
    /// # Errors
    /// The child's own load failure, or [`Error::Worker`] when it ended or spoke wrongly.
    pub fn load(
        child: Child,
        path: &Path,
        choice: &DeviceChoice,
        adv: &Advanced,
        placing: Option<Placing>,
        on_memory: Option<MemoryHook>,
    ) -> Result<Self, Error> {
        let wait = load_wait(path);
        Self::load_within(child, path, choice, adv, (placing, on_memory), wait, None)
    }

    /// [`Client::load`] with the waits spelled out: `load_wait` for the answer to the load, then
    /// `stop_wait` for the answer to each Cancel (`None`: [`GPU_STOP_WAIT`] when the model runs on
    /// a GPU, no limit on the CPU). A child that is silent that long is killed.
    fn load_within(
        mut child: Child,
        path: &Path,
        choice: &DeviceChoice,
        adv: &Advanced,
        (placing, on_memory): (Option<Placing>, Option<MemoryHook>),
        load_wait: Duration,
        stop_wait: Option<Duration>,
    ) -> Result<Self, Error> {
        let (Some(input), Some(out)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            return Err(Error::Worker("no pipes to the worker".into()));
        };
        let replies = read_replies(out, on_memory);
        // Built before the first send, so every way out below drops (and so ends) the child.
        let mut client = Self {
            child,
            input: Some(input),
            replies: replies?,
            info: LoadInfo {
                device: None,
                warning: None,
                twin: false,
            },
            last_run: 0,
            dead: false,
            stop_wait,
            write_wait: WRITE_STALL,
        };
        client.send(&Request::Load {
            path: path.to_owned(),
            choice: choice.clone(),
            adv: adv.clone(),
            placing,
        })?;
        match client.replies.recv_timeout(load_wait) {
            Ok(Ok(Reply::Loaded(info))) => {
                client.stop_wait = cancel_wait(stop_wait, &info);
                client.info = info;
                Ok(client)
            }
            Ok(Ok(Reply::Failed { kind, message })) => Err(kind.error(message)),
            Ok(Ok(_)) => Err(Error::Worker("unexpected reply to Load".into())),
            Ok(Err(e)) => Err(worker_error(&e)),
            Err(RecvTimeoutError::Timeout) => {
                client.kill();
                Err(Error::Worker(
                    "the speech engine did not finish loading in time".into(),
                ))
            }
            Err(RecvTimeoutError::Disconnected) => Err(worker_error(&ended())),
        }
    }

    pub fn info(&self) -> &LoadInfo {
        &self.info
    }

    /// False once the child was killed for not answering or its pipe broke; such a client is to be
    /// dropped.
    pub fn is_alive(&self) -> bool {
        !self.dead
    }

    fn kill(&mut self) {
        self.dead = true;
        drop(self.input.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// The child's pipe broke or it spoke wrongly: it is gone for good, so this client is dead
    /// (`is_alive` false) and the daemon starts a fresh child rather than blaming the GPU. A
    /// failure the child reports itself (`Reply::Failed`) does not come through here.
    fn lost(&mut self, e: Error) -> Error {
        self.kill();
        e
    }

    /// The child's process id (for tests and logs).
    pub fn process_id(&self) -> u32 {
        self.child.id()
    }

    fn send(&mut self, request: &Request<'_>) -> Result<(), Error> {
        let input = self.input.as_mut().ok_or_else(|| worker_error(&ended()))?;
        request.write_to(input).map_err(|e| worker_error(&e))
    }

    /// [`Client::send`] for a Transcribe, whose frame can fill the pipe: a write to a child that
    /// stopped reading blocks and cannot see a cancel, so it runs on a helper thread. The child is
    /// killed (which breaks the pipe and ends the write) after [`Client::write_wait`] with no byte
    /// taken ([`Error::Stalled`]), or after [`CANCEL_WRITE_WAIT`] of that once `cancel` is true
    /// ([`Error::Cancelled`]): a healthy child that is still reading is left to finish.
    fn send_run(&mut self, request: &Request<'_>, cancel: Option<&Cancel>) -> Result<(), Error> {
        let input = self.input.as_mut().ok_or_else(|| worker_error(&ended()))?;
        let (child, wait) = (&mut self.child, self.write_wait);
        let sent = AtomicUsize::new(0);
        // The writer thread's id, for `unblock`.
        let writer = AtomicU32::new(0);
        thread::scope(|scope| {
            let (done, result) = mpsc::channel();
            let (sent, writer) = (&sent, &writer);
            scope.spawn(move || {
                writer.store(thread_id(), Ordering::Relaxed);
                let mut out = Counted {
                    inner: input,
                    bytes: sent,
                };
                let _ = done.send(request.write_to(&mut out));
            });
            let (mut seen, mut since) = (0, Instant::now());
            let verdict = loop {
                match result.recv_timeout(POLL) {
                    Ok(written) => return written.map_err(|e| worker_error(&e)),
                    Err(RecvTimeoutError::Disconnected) => return Err(worker_error(&ended())),
                    Err(RecvTimeoutError::Timeout) => {}
                }
                let now = sent.load(Ordering::Relaxed);
                if now != seen {
                    (seen, since) = (now, Instant::now());
                }
                let stopped = cancel.is_some_and(|c| c());
                if since.elapsed()
                    > if stopped {
                        wait.min(CANCEL_WRITE_WAIT)
                    } else {
                        wait
                    }
                {
                    break if stopped {
                        Error::Cancelled
                    } else {
                        Error::Stalled
                    };
                }
            };
            let _ = child.kill();
            // The scope waits for the writer: a read end some other process still holds would keep
            // it blocked after the kill, so its I/O is cancelled until it returns.
            while matches!(result.recv_timeout(POLL), Err(RecvTimeoutError::Timeout)) {
                unblock(writer.load(Ordering::Relaxed));
            }
            Err(verdict)
        })
    }

    /// As [`Engine::set_advanced`]; a dead child shows at the next run.
    pub fn set_advanced(&mut self, adv: &Advanced) {
        let _ = self.send(&Request::SetAdvanced(adv.clone()));
    }

    /// As [`Engine::set_token_times`].
    pub fn set_token_times(&mut self, on: bool) {
        let _ = self.send(&Request::SetTokenTimes(on));
    }

    /// As [`Engine::transcribe_with`]: the child's progress goes to `progress`, and `cancel` is
    /// polled while it runs; true makes the child stop the run and this answer
    /// [`Error::Cancelled`].
    ///
    /// A GPU child that does not answer a Cancel within [`GPU_STOP_WAIT`] is hung (a driver stuck
    /// in the run): it is killed, the answer is [`Error::Cancelled`], and [`Client::is_alive`] turns
    /// false. A run longer than the 120-minute cap is refused ([`Error::TooLong`]) before
    /// anything is sent.
    ///
    /// # Errors
    /// The run's own failure, or [`Error::Worker`] when the child died or spoke wrongly.
    pub fn transcribe(
        &mut self,
        samples: &[f32],
        language: Language,
        prompt: &str,
        progress: &mut dyn FnMut(u8),
        cancel: Option<&Cancel>,
    ) -> Result<Transcript, Error> {
        if self.dead {
            return Err(worker_error(&ended()));
        }
        if too_long(samples.len()) {
            return Err(Error::TooLong);
        }
        self.last_run = self.last_run.wrapping_add(1).max(1);
        let id = self.last_run;
        self.send_run(
            &Request::Transcribe {
                id,
                language,
                prompt: prompt.to_owned(),
                samples: Cow::Borrowed(samples),
            },
            cancel,
        )
        .map_err(|e| self.lost(e))?;
        let stopped = || cancel.is_some_and(|c| c());
        let mut asked: Option<Instant> = None;
        loop {
            match asked {
                None if stopped() => {
                    asked = Some(Instant::now());
                    self.send(&Request::Cancel(id)).map_err(|e| self.lost(e))?;
                }
                Some(at) if self.stop_wait.is_some_and(|wait| at.elapsed() > wait) => {
                    self.kill();
                    return Err(Error::Cancelled);
                }
                _ => {}
            }
            match self.replies.recv_timeout(POLL) {
                Ok(Ok(Reply::Progress(percent))) => progress(percent),
                // As the engine does: a run that ended just as it was stopped is stopped.
                Ok(Ok(Reply::Transcript(_))) if stopped() => return Err(Error::Cancelled),
                Ok(Ok(Reply::Transcript(t))) => return Ok(t),
                Ok(Ok(Reply::Failed { kind, message })) => return Err(kind.error(message)),
                Ok(Ok(_)) => {
                    return Err(self.lost(Error::Worker("unexpected reply to Transcribe".into())));
                }
                Ok(Err(e)) => return Err(self.lost(worker_error(&e))),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(self.lost(worker_error(&ended())));
                }
            }
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        drop(self.input.take());
        let deadline = Instant::now() + EXIT_WAIT;
        while Instant::now() < deadline {
            if !matches!(self.child.try_wait(), Ok(None)) {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The GPU list from `child`, started with [`CHILD_ARG`] and [`LIST_ARG`] and a piped stdout. A
/// child that says nothing within `wait` is killed.
///
/// # Errors
/// [`Error::Worker`] when the child ended, was too slow or spoke wrongly.
pub fn read_devices(mut child: Child, wait: Duration) -> Result<Vec<Device>, Error> {
    let Some(out) = child.stdout.take() else {
        let _ = child.kill();
        return Err(Error::Worker("no pipe to the worker".into()));
    };
    let reply = read_replies(out, None).and_then(|rx| match rx.recv_timeout(wait) {
        Ok(Ok(Reply::Devices(list))) => Ok(list),
        Ok(Ok(_)) => Err(Error::Worker("unexpected reply to the device list".into())),
        Ok(Err(e)) => Err(worker_error(&e)),
        Err(_) => Err(Error::Worker("the device list took too long".into())),
    });
    // Killed in every case, after its one frame as well: ggml-vulkan's teardown at exit can
    // hang, and nothing is left to wait for.
    let _ = child.kill();
    let _ = child.wait();
    reply
}

#[cfg(test)]
mod tests;
