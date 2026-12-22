//! Link to the daemon (ARCHITECTURE section 5).
//!
//! One worker thread owns the connection: it connects, says `Hello`, writes what the pages
//! `send` and reads pushes. Both go through channels, so the UI thread never touches the pipe.
//! Pushes reach [`Ipc`] subscribers on the UI thread through `slint::invoke_from_event_loop`.
//! With no daemon the window keeps working from the config file and shows [`Link::Offline`].

use std::cell::{Cell, RefCell};
use std::io;
use std::rc::{Rc, Weak};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use oxi_core::ipc::{Attention, PROTO, Push, Request, Target};
use oxi_core::strings;
use oxi_platform::ipc::{Client, Error, default_name};

/// How long the worker waits on the pipe before it looks at the commands again. Pushes wake
/// it at once; only a request from a page can wait this long (the first one after idle), and
/// each wait costs a watchdog thread in `Conn::recv` on Windows.
// Known limit: `Conn` cannot be split into a reader and a writer, so a timed-out `recv` is
// retried instead of dropping the connection; split it in oxi-platform if the latency matters.
const POLL: Duration = Duration::from_millis(250);
/// `Hello` write and reply, and the wait for the old daemon to close on a restart.
const REPLY_WAIT: Duration = Duration::from_secs(2);
const MIN_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(5);
/// Pause between probes of a pipe that should be going away.
const PROBE_PAUSE: Duration = Duration::from_millis(50);
/// Retry interval while a daemon we just started comes up.
const STARTUP_RETRY: Duration = Duration::from_millis(100);

/// What the window knows about the daemon.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Link {
    Connecting,
    Online,
    /// No daemon answers; offer Start.
    #[default]
    Offline,
    /// The daemon speaks another protocol version (exe updated, old daemon still running).
    Mismatch {
        daemon_proto: u32,
    },
    /// The pipe exists but nothing answers in time.
    Busy,
    /// A restart closed the old daemon's connection but its pipe never freed up.
    Stuck,
    /// A low-integrity program holds the pipe. Nothing is sent to it.
    Untrusted,
    /// Another account holds the pipe. Nothing is sent to it.
    Foreign,
}

impl Link {
    /// Why a control that needs the daemon is off on this link; empty while it is on. `needs_daemon`
    /// is the control's own words for "no daemon yet", the states the banner explains in full.
    #[must_use]
    pub fn off_reason(self, needs_daemon: &'static str) -> &'static str {
        match self {
            Link::Online => "",
            Link::Connecting | Link::Offline | Link::Stuck => needs_daemon,
            Link::Mismatch { .. } => strings::PREVIEW_MISMATCH,
            Link::Busy => strings::DAEMON_BUSY,
            Link::Untrusted => strings::PIPE_UNTRUSTED,
            Link::Foreign => strings::PIPE_FOREIGN,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Link(Link),
    Push(Push),
}

/// What a page or the banner asks of the worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    /// Dropped while there is no connection or the protocol differs.
    Send(Request),
    /// Spawn the daemon and reconnect.
    Start,
    /// Send `Shutdown`, wait for the old daemon to close, then spawn a new one.
    Restart,
}

/// How far the daemon is from doing its job, for the status chip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// Nothing to do; the chip has no hover and no click.
    Ok,
    /// Dictation works or can be fixed in a click: the chip leads to `Chip::target`.
    Attention,
    /// The daemon cannot be reached.
    Down,
}

/// The one status the window shows: what it says, how it looks and where a click goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chip {
    pub text: &'static str,
    pub level: Level,
    /// Hover text with the reason and the fix; empty at [`Level::Ok`] and [`Level::Down`], where
    /// the banner has the words.
    pub tooltip: String,
    /// The page (and tab) that fixes it; `None` when nothing in the settings does.
    pub target: Option<Target>,
    /// The Model sub-tab a Model target opens (ia-map 3.8): 2, Speed, whose "Run the model on"
    /// fixes a GPU fallback or a graphics card out of memory; else 0, Models.
    pub model_tab: i32,
}

/// The Model sub-tab that fixes `a`: the device row on Speed, else the gallery on Models.
#[must_use]
pub const fn model_tab(a: &Attention) -> i32 {
    match a {
        Attention::CpuFallback { .. } | Attention::OutOfMemory { cpu: false } => 2,
        _ => 0,
    }
}

/// The chip for `link` and the daemon's last `Attention` list. A daemon that does not answer
/// shows no attention: what it told us last is stale.
#[must_use]
pub fn chip(link: Link, attention: &[Attention]) -> Chip {
    let (text, level) = match link {
        Link::Online | Link::Mismatch { .. } => (strings::HEALTH_RUNNING, Level::Ok),
        Link::Connecting | Link::Offline => (strings::HEALTH_NOT_RUNNING, Level::Down),
        Link::Busy | Link::Stuck | Link::Untrusted | Link::Foreign => {
            (strings::HEALTH_NOT_ANSWERING, Level::Down)
        }
    };
    match (level, attention.first()) {
        (Level::Ok, Some(first)) => Chip {
            text: strings::attention_chip(first),
            level: Level::Attention,
            tooltip: strings::attention_text(first),
            target: Some(first.target()),
            model_tab: model_tab(first),
        },
        _ => Chip {
            text,
            level,
            tooltip: String::new(),
            target: None,
            model_tab: 0,
        },
    }
}

/// A banner text and the button that goes with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub text: String,
    pub action: Option<Action>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// "Start": [`Ipc::start_daemon`].
    Start,
    /// "Restart": [`Ipc::restart_daemon`].
    Restart,
}

/// The banner an event calls for; `None` leaves the banner as it is.
pub fn notice(event: &Event) -> Option<Notice> {
    let (text, action) = match event {
        Event::Link(Link::Offline) => (strings::DAEMON_OFFLINE.to_owned(), Some(Action::Start)),
        Event::Link(Link::Mismatch { .. }) => {
            (strings::DAEMON_MISMATCH.to_owned(), Some(Action::Restart))
        }
        Event::Link(Link::Busy) => (strings::DAEMON_BUSY.to_owned(), None),
        Event::Link(Link::Stuck) => (strings::DAEMON_STUCK.to_owned(), Some(Action::Start)),
        Event::Link(Link::Untrusted) => (strings::PIPE_UNTRUSTED.to_owned(), None),
        Event::Link(Link::Foreign) => (strings::PIPE_FOREIGN.to_owned(), None),
        Event::Push(Push::ConfigError {
            file,
            line,
            message,
        }) => (strings::config_error(file, *line, message), None),
        _ => return None,
    };
    Some(Notice { text, action })
}

pub struct Options {
    /// Pipe or socket name.
    pub name: String,
    /// Starts a detached daemon. Called when nothing answers at first and on Start.
    pub spawn: Box<dyn Fn() -> io::Result<()> + Send>,
    /// How long to keep retrying after `spawn` before reporting [`Link::Offline`].
    pub grace: Duration,
    /// How long a restart (or Start while [`Link::Stuck`]) waits for the old daemon's pipe to
    /// go away before it gives up; also how often a stuck link looks again.
    pub exit_wait: Duration,
}

impl Options {
    /// This user's daemon: its pipe, started from this executable.
    pub fn daemon() -> io::Result<Self> {
        Ok(Self {
            name: default_name()?,
            spawn: Box::new(spawn_daemon),
            grace: Duration::from_secs(2),
            exit_wait: Duration::from_secs(3),
        })
    }
}

/// A test or probe instance (`OXI_PIPE_SUFFIX`, tests only) must not start a daemon: it would
/// install the keyboard hook and react to the owner's real hotkey.
fn refuse_test_instance(suffix: Option<&std::ffi::OsStr>) -> io::Result<()> {
    if suffix.is_some() {
        return Err(io::Error::other("test instance: no daemon is started"));
    }
    Ok(())
}

/// How long a second settings process waits for the first to end before it leaves the window to
/// it. A window that is closing saves first: the daemon gives it 1.5 s on an update or a quit.
#[cfg(windows)]
const TAKEOVER: Duration = Duration::from_secs(2);

/// This process's right to be the settings window; `None` when another one is open and the
/// daemon was asked to raise it. The daemon keeps one settings connection, so two windows would
/// take it from each other for ever. An error is the reason the open window was not raised.
#[cfg(windows)]
pub(crate) fn claim_window() -> io::Result<Option<oxi_platform::os::instance::Instance>> {
    let name = default_name()?;
    claim_window_at(&name, TAKEOVER, || {
        // This launch has the user's input; the daemon can only pass on a permission it was given.
        let _ = oxi_platform::os::foreground::allow_any();
        oxi_platform::ipc::forward_open_settings(&name)
    })
}

#[cfg(windows)]
fn claim_window_at(
    name: &str,
    takeover: Duration,
    raise: impl FnOnce() -> Result<(), Error>,
) -> io::Result<Option<oxi_platform::os::instance::Instance>> {
    let claim = |wait| oxi_platform::os::instance::Instance::acquire(name, "settings", wait);
    if let Some(claimed) = claim(Duration::ZERO)? {
        return Ok(Some(claimed));
    }
    let raised = raise();
    // The other window may be closing: the daemon still answers for it, and leaving now would
    // leave the user with none.
    match claim(takeover)? {
        Some(claimed) => Ok(Some(claimed)),
        None => raised.map(|()| None).map_err(|e| {
            io::Error::other(format!("settings is already open and was not raised: {e}"))
        }),
    }
}

/// `current_exe` with no argument is the daemon.
fn spawn_daemon() -> io::Result<()> {
    use std::process::{Command, Stdio};
    refuse_test_instance(std::env::var_os(oxi_platform::ipc::PIPE_SUFFIX_ENV).as_deref())?;
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
    }
    cmd.spawn().map(drop)
}

/// Starts the worker. `post` runs on the worker thread for every event; the worker ends when
/// the last clone of the returned sender is dropped.
pub fn spawn_worker(
    options: Options,
    post: impl Fn(Event) + Send + 'static,
) -> io::Result<Sender<Cmd>> {
    let (tx, rx) = mpsc::channel();
    let out = Out {
        post,
        link: Cell::new(None),
    };
    thread::Builder::new()
        .name("settings-ipc".into())
        .spawn(move || run(&options, &rx, &out))?;
    Ok(tx)
}

/// Posts a link event only when the link changed.
struct Out<F> {
    post: F,
    link: Cell<Option<Link>>,
}

impl<F: Fn(Event)> Out<F> {
    fn set(&self, link: Link) {
        if self.link.replace(Some(link)) != Some(link) {
            (self.post)(Event::Link(link));
        }
    }
}

fn run(o: &Options, rx: &Receiver<Cmd>, out: &Out<impl Fn(Event)>) {
    let mut backoff = MIN_BACKOFF;
    let mut grace: Option<Instant> = None;
    let mut launched = false;
    let mut stuck = false;
    out.set(Link::Connecting);
    loop {
        if stuck {
            // Keep the note until the name frees or the user acts; no probing of the old
            // daemon, which would replace it with Busy or Mismatch.
            let start = match wait(rx, o.exit_wait) {
                Waited::Stopped => return,
                Waited::Start => true,
                Waited::Elapsed => false,
            };
            match pipe_freed(&o.name, rx, o.exit_wait) {
                Probe::Stopped => return,
                Probe::Held => {}
                Probe::Free => {
                    stuck = false;
                    if start {
                        launch(o, &mut grace);
                        out.set(Link::Connecting);
                    } else {
                        out.set(Link::Offline);
                    }
                }
            }
            continue;
        }
        match open(&o.name) {
            Ok((mut conn, daemon_proto)) => {
                backoff = MIN_BACKOFF;
                // From now on a missing daemon was quit on purpose: show Start, never relaunch.
                launched = true;
                let mismatch = daemon_proto != PROTO;
                out.set(if mismatch {
                    Link::Mismatch { daemon_proto }
                } else {
                    Link::Online
                });
                match serve(&mut conn, rx, &out.post, mismatch) {
                    Served::Stopped => return,
                    Served::Restart => {
                        out.set(Link::Connecting);
                        // A new daemon started while the old one still holds the name would
                        // find it, forward OpenSettings to it and exit.
                        match pipe_freed(&o.name, rx, o.exit_wait) {
                            Probe::Stopped => return,
                            Probe::Free => launch(o, &mut grace),
                            Probe::Held => {
                                stuck = true;
                                out.set(Link::Stuck);
                                continue;
                            }
                        }
                    }
                    Served::Dropped => out.set(Link::Offline),
                }
            }
            Err(e) => {
                let mut link = link_of(&e);
                // A missing daemon is started once; a dropped one may have been quit on purpose.
                if link == Link::Offline && !launched {
                    launched = true;
                    launch(o, &mut grace);
                }
                if link == Link::Offline && in_grace(grace) {
                    link = Link::Connecting;
                }
                out.set(link);
            }
        }
        let graced = in_grace(grace);
        let pause = if graced { STARTUP_RETRY } else { backoff };
        match wait(rx, pause) {
            Waited::Stopped => return,
            Waited::Start => {
                launch(o, &mut grace);
                out.set(Link::Connecting);
            }
            Waited::Elapsed if !graced => backoff = (backoff * 2).min(MAX_BACKOFF),
            Waited::Elapsed => {}
        }
    }
}

fn in_grace(grace: Option<Instant>) -> bool {
    grace.is_some_and(|end| Instant::now() < end)
}

fn launch(o: &Options, grace: &mut Option<Instant>) {
    // A failed spawn shows as Offline with Start once the grace runs out; there is no
    // channel for the reason yet.
    let _ = (o.spawn)();
    *grace = Some(Instant::now() + o.grace);
}

enum Probe {
    Free,
    Held,
    Stopped,
}

/// Polls until no server answers on `name`, at most `limit` in all (a probe that blocks on a
/// busy pipe is abandoned on its own thread). Dropped commands do not end the wait; a closed
/// command channel does.
fn pipe_freed(name: &str, rx: &Receiver<Cmd>, limit: Duration) -> Probe {
    let end = Instant::now() + limit;
    loop {
        let (done, result) = mpsc::channel();
        let name = name.to_owned();
        thread::spawn(move || {
            let gone = matches!(
                Client::connect(&name),
                Err(Error::Io(e)) if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                )
            );
            let _ = done.send(gone);
        });
        match result.recv_timeout(end.saturating_duration_since(Instant::now())) {
            Ok(true) => return Probe::Free,
            Ok(false) => {}
            Err(_) => return Probe::Held,
        }
        match wait(
            rx,
            PROBE_PAUSE.min(end.saturating_duration_since(Instant::now())),
        ) {
            Waited::Stopped => return Probe::Stopped,
            Waited::Start | Waited::Elapsed => {}
        }
        if Instant::now() >= end {
            return Probe::Held;
        }
    }
}

enum Waited {
    Stopped,
    Start,
    Elapsed,
}

/// Sleeps `pause` while offline; commands for the daemon are dropped.
fn wait(rx: &Receiver<Cmd>, pause: Duration) -> Waited {
    let end = Instant::now() + pause;
    loop {
        match rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
            Ok(Cmd::Start | Cmd::Restart) => return Waited::Start,
            Ok(Cmd::Send(_)) => {}
            Err(RecvTimeoutError::Timeout) => return Waited::Elapsed,
            Err(RecvTimeoutError::Disconnected) => return Waited::Stopped,
        }
    }
}

/// Connects and says `Hello`; returns the connection and the daemon's protocol version.
fn open(name: &str) -> Result<(Client, u32), Error> {
    let mut conn = Client::connect(name)?;
    conn.set_write_timeout(Some(REPLY_WAIT))?;
    conn.set_read_timeout(Some(REPLY_WAIT))?;
    conn.send(&Request::Hello {
        proto: PROTO,
        version: oxi_core::VERSION.into(),
    })?;
    let Some(Push::HelloAck { proto, .. }) = conn.recv()? else {
        return Err(io::Error::from(io::ErrorKind::InvalidData).into());
    };
    conn.set_read_timeout(Some(POLL))?;
    Ok((conn, proto))
}

fn link_of(e: &Error) -> Link {
    match e {
        Error::Untrusted => Link::Untrusted,
        Error::ForeignServer => Link::Foreign,
        Error::Busy => Link::Busy,
        Error::Io(e) => match e.kind() {
            io::ErrorKind::PermissionDenied => Link::Foreign,
            io::ErrorKind::TimedOut => Link::Busy,
            _ => Link::Offline,
        },
        Error::AlreadyRunning => Link::Offline,
    }
}

enum Served {
    Stopped,
    Restart,
    Dropped,
}

/// A read that found nothing yet, or one bad line (the decoder carries on with the next).
fn is_transient(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        // WouldBlock is how a Unix socket timeout reads.
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock | io::ErrorKind::InvalidData
    )
}

/// Runs one connection until it closes, fails, restarts or the commands end. On a protocol
/// mismatch nothing is sent or passed on except the restart.
fn serve(conn: &mut Client, rx: &Receiver<Cmd>, post: &impl Fn(Event), mismatch: bool) -> Served {
    loop {
        loop {
            match rx.try_recv() {
                Ok(Cmd::Send(request)) => {
                    if !mismatch && conn.send(&request).is_err() {
                        return Served::Dropped;
                    }
                }
                Ok(Cmd::Restart) => {
                    shutdown(conn);
                    return Served::Restart;
                }
                Ok(Cmd::Start) => {}
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Served::Stopped,
            }
        }
        match conn.recv::<Push>() {
            Ok(Some(push)) => {
                if !mismatch {
                    post(Event::Push(push));
                }
            }
            Err(e) if is_transient(&e) => {}
            Ok(None) | Err(_) => return Served::Dropped,
        }
    }
}

/// Asks the daemon to exit and waits until it closes the connection.
fn shutdown(conn: &mut Client) {
    if conn.send(&Request::Shutdown).is_err() {
        return;
    }
    let end = Instant::now() + REPLY_WAIT;
    while Instant::now() < end {
        match conn.recv::<Push>() {
            Ok(Some(_)) => {}
            Err(e) if is_transient(&e) => {}
            Ok(None) | Err(_) => return,
        }
    }
}

type Subscriber = Rc<dyn Fn(&Event)>;

#[derive(Default)]
struct Inner {
    tx: Option<Sender<Cmd>>,
    /// Each with the id its [`Subscription`] removes it by.
    subs: RefCell<Vec<(u64, Subscriber)>>,
    next_sub: Cell<u64>,
    link: Cell<Link>,
    /// The last `Push::Attention`; cleared when the link is not up.
    attention: RefCell<Vec<Attention>>,
}

/// Keeps an [`Ipc::subscribe`] callback alive; dropping it unsubscribes.
#[must_use = "dropping the subscription unsubscribes at once"]
pub struct Subscription {
    inner: Weak<Inner>,
    id: u64,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.upgrade() {
            inner.subs.borrow_mut().retain(|(id, _)| *id != self.id);
        }
    }
}

thread_local! {
    /// The `Ipc` started on this (UI) thread; worker events are delivered to it.
    // Known limit: one started link per UI thread, which is all the settings window has.
    static CURRENT: RefCell<Weak<Inner>> = const { RefCell::new(Weak::new()) };
}

/// The window's handle on the daemon; clones share one link. `Ipc::default()` is offline and
/// never connects. Use from the UI thread only.
#[derive(Clone, Default)]
pub struct Ipc(Rc<Inner>);

impl std::fmt::Debug for Ipc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ipc")
            .field("link", &self.link())
            .finish_non_exhaustive()
    }
}

impl Ipc {
    /// Starts the worker; its events arrive through [`Ipc::subscribe`]. Needs a running
    /// Slint event loop to deliver them.
    pub fn connect(options: Options) -> io::Result<Self> {
        let tx = spawn_worker(options, |event| {
            // Err means the event loop is gone: the window is closing.
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(inner) = CURRENT.with_borrow(Weak::upgrade) {
                    Ipc(inner).deliver(&event);
                }
            });
        })?;
        let ipc = Self(Rc::new(Inner {
            tx: Some(tx),
            link: Cell::new(Link::Connecting),
            ..Inner::default()
        }));
        CURRENT.set(Rc::downgrade(&ipc.0));
        Ok(ipc)
    }

    /// An `Ipc` with no worker, for tests: the receiver gets what would go to the daemon, and
    /// [`Ipc::deliver`] plays the daemon's side.
    pub fn fake() -> (Self, Receiver<Cmd>) {
        let (tx, rx) = mpsc::channel();
        let inner = Inner {
            tx: Some(tx),
            link: Cell::new(Link::Online),
            ..Inner::default()
        };
        (Self(Rc::new(inner)), rx)
    }

    pub fn link(&self) -> Link {
        self.0.link.get()
    }

    /// The status chip now: the link, then the daemon's last `Attention` list.
    #[must_use]
    pub fn chip(&self) -> Chip {
        chip(self.link(), &self.0.attention.borrow())
    }

    /// Calls `f` for every event from now on, on the UI thread, until the returned
    /// [`Subscription`] is dropped. Read [`Ipc::link`] for the state before the call.
    pub fn subscribe(&self, f: impl Fn(&Event) + 'static) -> Subscription {
        let id = self.0.next_sub.get();
        self.0.next_sub.set(id + 1);
        self.0.subs.borrow_mut().push((id, Rc::new(f)));
        Subscription {
            inner: Rc::downgrade(&self.0),
            id,
        }
    }

    #[cfg(test)]
    pub(crate) fn subscribers(&self) -> usize {
        self.0.subs.borrow().len()
    }

    pub fn deliver(&self, event: &Event) {
        match event {
            Event::Link(link) => {
                self.0.link.set(*link);
                if *link != Link::Online {
                    self.0.attention.borrow_mut().clear();
                }
            }
            Event::Push(Push::Attention { items }) => {
                self.0.attention.borrow_mut().clone_from(items);
            }
            Event::Push(_) => {}
        }
        // A copy: a callback may subscribe or drop a subscription.
        let subs: Vec<Subscriber> = self
            .0
            .subs
            .borrow()
            .iter()
            .map(|(_, f)| f.clone())
            .collect();
        for sub in subs {
            sub(event);
        }
    }

    /// Queues `request` for the daemon; dropped unless the link is [`Link::Online`].
    pub fn send(&self, request: Request) {
        self.cmd(Cmd::Send(request));
    }

    /// The Start button.
    pub fn start_daemon(&self) {
        self.cmd(Cmd::Start);
    }

    /// The update banner's button: shut the old daemon down and start a new one.
    pub fn restart_daemon(&self) {
        self.cmd(Cmd::Restart);
    }

    fn cmd(&self, cmd: Cmd) {
        if let Some(tx) = &self.0.tx {
            // Err: the worker ended, which only happens once every sender is gone.
            let _ = tx.send(cmd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_test_instance_starts_no_daemon() {
        assert!(refuse_test_instance(Some("probe".as_ref())).is_err());
        assert!(refuse_test_instance(None).is_ok());
    }

    /// Holds the settings window of `name` on a thread of its own, as another process does, until
    /// the returned sender is dropped.
    #[cfg(windows)]
    fn other_window(name: &str) -> (Sender<()>, thread::JoinHandle<()>) {
        let (close, closed) = mpsc::channel::<()>();
        let (opened, open) = mpsc::channel();
        let name = name.to_owned();
        let window = thread::spawn(move || {
            let held = claim_window_at(&name, Duration::ZERO, || Ok(())).unwrap();
            opened.send(held.is_some()).unwrap();
            let _ = closed.recv();
        });
        assert!(open.recv().unwrap());
        (close, window)
    }

    #[cfg(windows)]
    #[test]
    fn claim_window_raises_the_open_one_and_leaves() {
        let name = format!("oxi-settings-open-{}", std::process::id());
        let (close, window) = other_window(&name);
        let raised = Cell::new(0);
        let second = claim_window_at(&name, Duration::from_millis(50), || {
            raised.set(raised.get() + 1);
            Ok(())
        });
        assert!(second.unwrap().is_none());
        assert_eq!(raised.get(), 1);
        let unraised = claim_window_at(&name, Duration::ZERO, || Err(Error::Busy));
        assert!(
            unraised.is_err(),
            "the user is told, not left without a word"
        );
        drop(close);
        window.join().unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn claim_window_takes_over_from_a_closing_one() {
        let name = format!("oxi-settings-closing-{}", std::process::id());
        let (close, window) = other_window(&name);
        // The daemon answers for the old window, which ends right after.
        let second = claim_window_at(&name, Duration::from_secs(20), || {
            drop(close);
            Ok(())
        });
        assert!(second.unwrap().is_some());
        window.join().unwrap();
    }

    #[test]
    fn errors_map_to_links() {
        let io = |k| Error::Io(io::Error::from(k));
        let table = [
            (Error::Untrusted, Link::Untrusted),
            (Error::ForeignServer, Link::Foreign),
            (Error::Busy, Link::Busy),
            (io(io::ErrorKind::PermissionDenied), Link::Foreign),
            (io(io::ErrorKind::TimedOut), Link::Busy),
            (io(io::ErrorKind::NotFound), Link::Offline),
            (io(io::ErrorKind::UnexpectedEof), Link::Offline),
        ];
        for (error, link) in table {
            assert_eq!(link_of(&error), link, "{error}");
        }
    }

    #[test]
    fn notices_for_the_blocked_states() {
        let n = notice(&Event::Link(Link::Mismatch { daemon_proto: 9 })).unwrap();
        assert_eq!(n.text, strings::DAEMON_MISMATCH);
        assert_eq!(n.action, Some(Action::Restart));
        let n = notice(&Event::Link(Link::Untrusted)).unwrap();
        assert!(n.text.contains("untrusted") && n.action.is_none());
        assert!(notice(&Event::Link(Link::Online)).is_none());
    }

    #[test]
    fn each_link_and_attention_gives_one_chip() {
        let none: [Attention; 0] = [];
        let table = [
            (Link::Online, strings::HEALTH_RUNNING, Level::Ok),
            (
                Link::Mismatch { daemon_proto: 1 },
                strings::HEALTH_RUNNING,
                Level::Ok,
            ),
            (Link::Offline, strings::HEALTH_NOT_RUNNING, Level::Down),
            (Link::Connecting, strings::HEALTH_NOT_RUNNING, Level::Down),
            (Link::Busy, strings::HEALTH_NOT_ANSWERING, Level::Down),
            (Link::Stuck, strings::HEALTH_NOT_ANSWERING, Level::Down),
            (Link::Untrusted, strings::HEALTH_NOT_ANSWERING, Level::Down),
            (Link::Foreign, strings::HEALTH_NOT_ANSWERING, Level::Down),
        ];
        for (link, text, level) in table {
            let c = chip(link, &none);
            assert_eq!((c.text, c.level, c.target), (text, level, None), "{link:?}");
            assert_eq!(c.tooltip, "");
        }
    }

    #[test]
    fn attention_leads_the_chip_to_its_page_only_while_the_daemon_answers() {
        use oxi_core::ipc::{SettingsPage, SettingsTab};
        let items = [Attention::NoMicrophone, Attention::NoModel];
        let c = chip(Link::Online, &items);
        assert_eq!(c.text, "No microphone");
        assert_eq!(c.level, Level::Attention);
        let target = c.target.unwrap();
        assert_eq!(
            (target.page, target.tab),
            (SettingsPage::Audio, Some(SettingsTab::Microphone))
        );
        assert_ne!(c.tooltip, "");
        // The list is stale once the daemon is gone.
        assert_eq!(
            chip(Link::Offline, &items).text,
            strings::HEALTH_NOT_RUNNING
        );
        assert_eq!(chip(Link::Busy, &items).target, None);
    }

    #[test]
    fn the_window_keeps_the_last_attention_until_the_link_drops() {
        let (ipc, _rx) = Ipc::fake();
        assert_eq!(ipc.chip().text, strings::HEALTH_RUNNING);
        ipc.deliver(&Event::Push(Push::Attention {
            items: vec![Attention::ModelDamaged],
        }));
        assert_eq!(ipc.chip().text, "Model damaged");
        ipc.deliver(&Event::Push(Push::Attention { items: vec![] }));
        assert_eq!(ipc.chip().text, strings::HEALTH_RUNNING);
        ipc.deliver(&Event::Push(Push::Attention {
            items: vec![Attention::NoModel],
        }));
        ipc.deliver(&Event::Link(Link::Offline));
        ipc.deliver(&Event::Link(Link::Online));
        assert_eq!(
            ipc.chip().text,
            strings::HEALTH_RUNNING,
            "cleared by the drop"
        );
    }

    #[test]
    fn dropping_a_subscription_unsubscribes() {
        let (ipc, _rx) = Ipc::fake();
        let seen = Rc::new(Cell::new(0));
        let s = Rc::clone(&seen);
        let first = ipc.subscribe(move |_| s.set(s.get() + 1));
        let s = Rc::clone(&seen);
        let second = ipc.subscribe(move |_| s.set(s.get() + 10));
        ipc.deliver(&Event::Link(Link::Online));
        assert_eq!(seen.get(), 11);
        drop(first);
        ipc.deliver(&Event::Link(Link::Online));
        assert_eq!(seen.get(), 21);
        assert_eq!(ipc.subscribers(), 1);
        drop(second);
        assert_eq!(ipc.subscribers(), 0);
    }

    #[test]
    fn unix_and_windows_read_timeouts_are_transient() {
        for (kind, transient) in [
            (io::ErrorKind::TimedOut, true),
            (io::ErrorKind::WouldBlock, true),
            (io::ErrorKind::InvalidData, true),
            (io::ErrorKind::BrokenPipe, false),
        ] {
            assert_eq!(is_transient(&io::Error::from(kind)), transient, "{kind:?}");
        }
    }
}
