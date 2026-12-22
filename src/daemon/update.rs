//! Update check and self-update (ARCHITECTURE section 12, docs/RELEASING.md "Assets and tags").
//!
//! One thread checks a minute after the start, then once a day, and on the System page's "Check
//! now", while `[system] update_check` is on. A newer release (`oxi_core::update`) with
//! `auto_update` on is downloaded next to the exe as `<stem>.new.exe`: SHA256 from the release's
//! `SHA256SUMS`, then one `--version` run to see that it starts. The swap waits until no dictation
//! and no background job ([`Hold`]) runs ([`Inbox::UpdateReady`], run by the coordinator): `<exe>`
//! is renamed `<stem>.old.exe` (Windows lets a running exe be renamed), `.new.exe` takes its name,
//! and the daemon quits. A watchdog
//! run from the `.old` ([`relaunch`], [`watch_update`]) then starts the new daemon and waits for
//! it to serve the pipe; if it does not within [`READY_LIMIT`], the watchdog kills it, puts the old
//! exe back, starts it, and records the version so it is only offered from then on. The first
//! check of the next daemon deletes the `.old`. A folder that cannot be written, a release without
//! the files, or any failure leaves the running exe in place and offers the release page instead.
//! Files beside the exe (the portable marker, `data\`, DLLs) are never touched.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::Context;
use oxi_core::config::{ConfigFile, System};
use oxi_core::ipc::Push;
use oxi_core::machine::Event;
use oxi_core::paths::part_path;
use oxi_core::update::{self, Release, Status, Version};

use super::cmd::Inbox;
use super::ipc::{Pushes, SystemHost};
use super::lock;
use crate::net::{self, DownloadError};

/// The first argument of a daemon started by [`relaunch`]: wait for the old process to end, then
/// say "Updated".
pub const AFTER_UPDATE_ARG: &str = "--after-update";
/// With [`AFTER_UPDATE_ARG`]: a settings window was open, open it again.
pub const OPEN_SETTINGS_ARG: &str = "--open-settings";
/// The first argument of the watchdog [`relaunch`] starts: `--update-watch <exe> <version>
/// [--open-settings]`.
pub const WATCH_ARG: &str = "--update-watch";

const FIRST_CHECK: Duration = Duration::from_secs(60);
/// With the test hook set, the end-to-end check should not wait a minute.
const FIRST_CHECK_FAKE: Duration = Duration::from_secs(5);
const EVERY: Duration = Duration::from_hours(24);
const MAX_LIST: u64 = 1 << 20;
const MAX_SUMS: u64 = 64 << 10;
const MAX_EXE: u64 = 512 << 20;
/// `--version` of a good exe answers in well under a second.
const PROBE_LIMIT: Duration = Duration::from_secs(20);
/// How long a relaunched daemon waits for the old one to end (its quit grace is 2 s).
const PARENT_LIMIT: Duration = Duration::from_secs(30);
/// How long the watchdog gives the new daemon to serve the pipe. A good start takes a second or
/// two; a failed one shows its error box until the watchdog kills it.
const READY_LIMIT: Duration = Duration::from_secs(30);
/// How often the watchdog looks for the ready marker and the new daemon's end.
const READY_POLL: Duration = Duration::from_millis(100);
/// How long the swap still waits after the last job. The window asks for the next run of a
/// comparison, or stores the text of a run, only once it has the result: the job count is 0 for
/// that moment, but the work is not done.
const SETTLE: Duration = Duration::from_secs(2);

/// The jobs a swap would cut short: a file or test run, a model download.
struct Jobs {
    running: usize,
    /// When the last one ended.
    ended: Option<Instant>,
    /// Set once a swap waits: the end of the last job wakes the coordinator through it.
    waker: Option<Sender<Inbox>>,
}

static JOBS: Mutex<Jobs> = Mutex::new(Jobs::new());

impl Jobs {
    const fn new() -> Self {
        Self {
            running: 0,
            ended: None,
            waker: None,
        }
    }

    fn wait(&self, now: Instant) -> Option<Duration> {
        if self.running > 0 {
            return Some(Duration::MAX);
        }
        let left = SETTLE.saturating_sub(now.saturating_duration_since(self.ended?));
        (!left.is_zero()).then_some(left)
    }
}

/// How long a swap must wait for the background jobs: `None` when it may run now, `MAX` while a
/// job runs (its end sends the coordinator a message).
pub fn wait_for_jobs() -> Option<Duration> {
    lock(&JOBS).wait(Instant::now())
}

/// Keeps an update from being installed while it lives. The job owns it, so a job that fails or
/// is dropped unrun releases it too.
pub struct Hold(&'static Mutex<Jobs>);

impl Hold {
    #[must_use]
    pub fn start() -> Self {
        Self::on(&JOBS)
    }

    fn on(jobs: &'static Mutex<Jobs>) -> Self {
        lock(jobs).running += 1;
        Self(jobs)
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        let mut jobs = lock(self.0);
        jobs.running -= 1;
        if jobs.running == 0 {
            jobs.ended = Some(Instant::now());
            if let Some(waker) = &jobs.waker {
                // Err: the coordinator is gone, the daemon quits anyway.
                let _ = waker.send(Inbox::Event(Event::Tick));
            }
        }
    }
}

/// What the update thread hears, through the io worker.
pub enum UpdateCmd {
    /// "Check now".
    Check,
    /// A settings window connected: it gets the current status.
    Subscribed,
}

/// The network and the start check, so the tests run without either.
pub struct Net {
    pub text: Box<TextFn>,
    pub file: Box<FileFn>,
    pub probe: Box<ProbeFn>,
}

type TextFn = dyn Fn(&str, u64) -> Result<String, DownloadError> + Send;
type ProbeFn = dyn Fn(&Path) -> anyhow::Result<()> + Send;
type FileFn =
    dyn Fn(&str, &Path, u64, &str, &mut dyn FnMut(u64, u64)) -> Result<(), DownloadError> + Send;

impl Net {
    fn real() -> Self {
        Self {
            text: Box::new(net::get_text),
            file: Box::new(net::download_file),
            probe: Box::new(probe),
        }
    }
}

/// The status, shared by the thread and the swap, and pushed to the window on every change.
#[derive(Clone)]
struct Reporter {
    status: Arc<Mutex<Status>>,
    pushes: Pushes,
}

impl Reporter {
    fn set(&self, status: Status) {
        lock(&self.status).clone_from(&status);
        self.pushes.send(Push::Update { status });
    }

    fn get(&self) -> Status {
        lock(&self.status).clone()
    }
}

/// Starts the update thread. Never joined: like the io worker, it ends with the process.
pub fn spawn(
    rx: Receiver<UpdateCmd>,
    inbox: Sender<Inbox>,
    pushes: Pushes,
    host: Arc<SystemHost>,
    config: PathBuf,
    updated: bool,
) -> io::Result<JoinHandle<()>> {
    let exe = std::env::current_exe()?;
    let fake = std::env::var(update::FAKE_VERSION_ENV).ok();
    let current = fake
        .as_deref()
        .and_then(Version::parse)
        .or_else(|| Version::parse(oxi_core::VERSION));
    // A test daemon (its own pipe) never goes online; a debug build never replaces itself unless
    // the test hook asks for it.
    let online = std::env::var_os(oxi_platform::ipc::PIPE_SUFFIX_ENV).is_none();
    let mut checker = Updater {
        net: Net::real(),
        exe,
        config,
        report: Reporter {
            status: Arc::new(Mutex::new(if updated {
                Status::Updated
            } else {
                Status::Unknown
            })),
            pushes,
        },
        current,
        may_install: !cfg!(debug_assertions) || fake.is_some(),
        updated,
        last_system: NOT_READ,
    };
    if let Some(v) = &fake {
        tracing::info!(fake = %v, "update check takes a fake running version");
    }
    let first = if fake.is_some() {
        FIRST_CHECK_FAKE
    } else {
        FIRST_CHECK
    };
    thread::Builder::new().name("update".into()).spawn(move || {
        let mut next = Instant::now() + first;
        let mut leftovers = true;
        loop {
            let manual = match rx.recv_timeout(next.saturating_duration_since(Instant::now())) {
                Ok(UpdateCmd::Subscribed) => {
                    checker.report.set(checker.report.get());
                    continue;
                }
                Ok(UpdateCmd::Check) => true,
                Err(RecvTimeoutError::Timeout) => {
                    next = Instant::now() + EVERY;
                    false
                }
                Err(RecvTimeoutError::Disconnected) => return,
            };
            // Not at the start: the watchdog of the update that started this daemon runs the
            // `.old` until the daemon is ready.
            if std::mem::take(&mut leftovers) {
                remove_leftovers(&checker.exe);
            }
            if !online {
                continue;
            }
            if let Some(staged) = checker.check(manual) {
                let apply = apply(
                    staged,
                    checker.report.clone(),
                    Arc::clone(&host),
                    inbox.clone(),
                );
                // Before the swap is handed over: a job that ends after it must wake it.
                lock(&JOBS).waker = Some(inbox.clone());
                if inbox.send(Inbox::UpdateReady(Box::new(apply))).is_err() {
                    return;
                }
            }
        }
    })
}

/// A downloaded, checked exe waiting for its swap.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Staged {
    exe: PathBuf,
    new: PathBuf,
    version: String,
    page: String,
}

struct Updater {
    net: Net,
    /// The running exe's path.
    exe: PathBuf,
    config: PathBuf,
    report: Reporter,
    /// `None` when the running version does not parse: no check then.
    current: Option<Version>,
    may_install: bool,
    /// This start finished an update: "Up to date" reads "Updated to" until the next one.
    updated: bool,
    /// `[system]` of the last `config.toml` that could be read.
    last_system: System,
}

/// `[system]` before any `config.toml` was read: a broken file may have both switches off, so
/// nothing is checked or installed on a guess.
const NOT_READ: System = System {
    autostart: true,
    update_check: false,
    auto_update: false,
};

impl Updater {
    /// `[system]` of `config.toml` as it is now: the defaults without a file, the last good one
    /// when the file cannot be read or parsed.
    fn system(&mut self) -> System {
        let parsed = match fs::read_to_string(&self.config) {
            Ok(text) => ConfigFile::parse(&text).map_err(|e| e.to_string()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return System::default(),
            Err(e) => Err(e.to_string()),
        };
        match parsed {
            Ok(file) => self.last_system = file.config.system,
            Err(e) => tracing::warn!("update settings not read, keeping the last ones: {e}"),
        }
        self.last_system.clone()
    }

    /// One check; `Some` when a newer exe is staged and waits for the swap.
    fn check(&mut self, manual: bool) -> Option<Staged> {
        if matches!(
            self.report.get(),
            Status::Ready { .. } | Status::Downloading { .. }
        ) {
            return None;
        }
        let system = self.system();
        if !system.update_check && !manual {
            self.report.set(Status::Off);
            return None;
        }
        let current = self.current.clone()?;
        self.report.set(Status::Checking);
        let found = (self.net.text)(update::RELEASES_URL, MAX_LIST).and_then(|text| {
            update::parse_releases(&text).map_err(|e| DownloadError::Network(io::Error::other(e)))
        });
        let releases = match found {
            Ok(releases) => releases,
            Err(e) => {
                // Offline or rate-limited: quiet, the next try is tomorrow (item 53).
                tracing::info!("update check failed: {e}");
                self.report.set(Status::Failed);
                return None;
            }
        };
        let Some(release) = update::newest(releases, &current) else {
            self.report.set(if self.updated {
                Status::Updated
            } else {
                Status::UpToDate
            });
            return None;
        };
        let version = release.version.to_string();
        tracing::info!(%version, running = %current, "update available");
        // A version whose daemon did not start here ([`watch_update`]) is never installed again.
        let failed =
            fs::read_to_string(failed_marker(&self.exe)).is_ok_and(|v| v.trim() == version);
        if failed {
            tracing::warn!(%version, "this version did not start here before, offered only");
        }
        if failed || !(system.auto_update && self.may_install) {
            self.offer(&release);
            return None;
        }
        match self.stage(&release) {
            Ok(new) => {
                self.report.set(Status::Ready {
                    version: version.clone(),
                });
                Some(Staged {
                    exe: self.exe.clone(),
                    new,
                    version,
                    page: release.page(),
                })
            }
            Err(e) => {
                tracing::warn!(%version, "update not downloaded: {e:#}");
                self.offer(&release);
                None
            }
        }
    }

    fn offer(&self, release: &Release) {
        self.report.set(Status::Available {
            version: release.version.to_string(),
            page: release.page(),
        });
    }

    /// Downloads and checks the release's exe as `<stem>.new.exe`.
    fn stage(&self, release: &Release) -> anyhow::Result<PathBuf> {
        let name = update::exe_name(&release.version);
        let exe = release.exe.as_ref().context("the release has no exe")?;
        let sums = release
            .sums
            .as_ref()
            .context("the release has no SHA256SUMS")?;
        anyhow::ensure!(exe.size <= MAX_EXE, "the exe is {} bytes", exe.size);
        let sums = (self.net.text)(&sums.url, MAX_SUMS)?;
        let sha = update::checksum(&sums, &name).context("the exe is not in SHA256SUMS")?;
        let new = staged(&self.exe);
        let version = release.version.to_string();
        let mut shown = None;
        // A folder that cannot be written fails here, at the `.part`: the page is offered then.
        (self.net.file)(&exe.url, &new, exe.size, &sha, &mut |done, total| {
            let percent = u8::try_from(done.saturating_mul(100) / total.max(1)).unwrap_or(100);
            if shown != Some(percent) {
                shown = Some(percent);
                self.report.set(Status::Downloading {
                    version: version.clone(),
                    percent,
                });
            }
        })?;
        if let Err(e) = (self.net.probe)(&new) {
            let _ = fs::remove_file(&new);
            return Err(e.context("the new exe does not start"));
        }
        Ok(new)
    }
}

/// `<stem>.new.exe`: the downloaded exe until the swap. It must end in `.exe`: `Command` appends
/// that to any other name, so [`probe`] would run a different file than the checked one.
fn staged(exe: &Path) -> PathBuf {
    beside(exe, ".new.exe")
}

/// `<stem>.old.exe`: the replaced exe, deleted by the next daemon's first check.
fn retired(exe: &Path) -> PathBuf {
    beside(exe, ".old.exe")
}

/// `<stem>.update-ready`: made by the new daemon once it serves, taken by the watchdog.
fn ready_marker(exe: &Path) -> PathBuf {
    beside(exe, ".update-ready")
}

/// `<stem>.update-failed`: the version whose daemon did not start, written by the watchdog.
fn failed_marker(exe: &Path) -> PathBuf {
    beside(exe, ".update-failed")
}

fn beside(exe: &Path, suffix: &str) -> PathBuf {
    let mut name = exe.file_stem().unwrap_or_default().to_os_string();
    name.push(suffix);
    exe.with_file_name(name)
}

/// Puts `new` where `exe` is; `exe` becomes `old`. On any failure `exe` is what it was.
fn swap(exe: &Path, new: &Path, old: &Path) -> io::Result<()> {
    match fs::remove_file(old) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    fs::rename(exe, old)?;
    if let Err(e) = fs::rename(new, exe) {
        if let Err(back) = fs::rename(old, exe) {
            tracing::error!("the replaced exe could not be put back: {back}");
        }
        return Err(e);
    }
    Ok(())
}

/// Undoes [`swap`]: the new exe goes back to `new`, `old` to `exe`. On a failure of the second
/// step the new exe is put back, so a working exe stays at `exe`.
fn unswap(exe: &Path, new: &Path, old: &Path) -> io::Result<()> {
    fs::rename(exe, new)?;
    fs::rename(old, exe).inspect_err(|_| {
        let _ = fs::rename(new, exe);
    })
}

/// Runs `exe --version` once: it must start, answer with the app name and exit 0.
fn probe(exe: &Path) -> anyhow::Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut child = Command::new(exe)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    let mut out = child.stdout.take().context("no stdout")?;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut text = String::new();
        let _ = io::Read::read_to_string(&mut out, &mut text);
        let _ = tx.send(text);
    });
    // The pipe closes when the child exits, so the answer is the wait.
    let Ok(text) = rx.recv_timeout(PROBE_LIMIT) else {
        let _ = child.kill();
        anyhow::bail!("no answer in {PROBE_LIMIT:?}");
    };
    let status = child.wait()?;
    anyhow::ensure!(
        status.success() && text.starts_with(oxi_core::APP_NAME),
        "answered {status} {:?}",
        text.trim()
    );
    Ok(())
}

/// What the quit leaves to [`relaunch`].
struct Relaunch {
    exe: PathBuf,
    new: PathBuf,
    old: PathBuf,
    version: String,
    settings: bool,
}

static RELAUNCH: Mutex<Option<Relaunch>> = Mutex::new(None);

/// The swap, run by the coordinator once no dictation and no [`Hold`] is left: on success it closes the settings
/// window and quits the daemon; [`relaunch`] starts the new exe after the quit.
fn apply(
    staged: Staged,
    report: Reporter,
    host: Arc<SystemHost>,
    inbox: Sender<Inbox>,
) -> impl FnOnce() + Send {
    move || {
        let Staged {
            exe,
            new,
            version,
            page,
        } = staged;
        let old = retired(&exe);
        if let Err(e) = swap(&exe, &new, &old) {
            tracing::warn!(%version, "update not installed: {e}");
            let _ = fs::remove_file(&new);
            report.set(Status::Available { version, page });
            return;
        }
        tracing::info!(%version, "update installed, restarting");
        *lock(&RELAUNCH) = Some(Relaunch {
            exe,
            new,
            old,
            version,
            settings: report.pushes.connected(),
        });
        host.close_settings();
        let _ = inbox.send(Inbox::Shutdown);
    }
}

/// After the daemon's quit: starts the watchdog ([`watch_update`]) from the replaced exe, which ran
/// as a daemon until now; the new one never has. If it cannot start, the old exe is put back and
/// started instead.
pub fn relaunch() {
    let Some(r) = lock(&RELAUNCH).take() else {
        return;
    };
    let mut cmd = Command::new(&r.old);
    cmd.arg(WATCH_ARG).arg(&r.exe).arg(&r.version);
    if r.settings {
        cmd.arg(OPEN_SETTINGS_ARG);
    }
    // Its stdin closes when this process ends: then the pipe is free for the new daemon.
    match without_hook(&mut cmd).stdin(Stdio::piped()).spawn() {
        Ok(child) => return std::mem::forget(child),
        Err(e) => tracing::error!("update watchdog not started, putting the old exe back: {e}"),
    }
    match unswap(&r.exe, &r.new, &r.old) {
        // Known limit: the old exe says "Updated" too, rare (its own exe did not start); add an
        // argument if it is ever seen.
        // Forgotten, not dropped: its stdin must stay open until this process ends, or it takes
        // the pipe while this daemon still holds it and exits as already running.
        Ok(()) => {
            if let Ok(child) = start(&r.exe, r.settings, Stdio::piped()) {
                std::mem::forget(child);
            }
        }
        Err(e) => tracing::error!("the old exe could not be put back: {e}"),
    }
}

/// The watchdog, in a process of the replaced exe: `args` follow [`WATCH_ARG`]. Once the old
/// daemon has ended (the pipe is free) it starts the new one and waits up to [`READY_LIMIT`] for
/// its ready marker ([`signal_ready`]). Without it the new daemon is killed, the old exe put back
/// and started, and the version written to the failed marker, so it is only offered from then on.
pub fn watch_update(args: &[String]) {
    let [exe, version, rest @ ..] = args else {
        return;
    };
    let _log = oxi_platform::dirs::layout()
        .ok()
        .map(|layout| crate::log::init(&layout.logs_dir));
    let exe = PathBuf::from(exe);
    let ready = ready_marker(&exe);
    let _ = fs::remove_file(&ready);
    wait_for_parent();
    let settings = rest.iter().any(|a| a == OPEN_SETTINGS_ARG);
    let kept = match start(&exe, settings, Stdio::null()) {
        Ok(mut child) => supervise(&mut child, &ready, READY_LIMIT),
        Err(_) => false,
    };
    if kept {
        tracing::info!(%version, "the updated daemon is ready");
        return;
    }
    tracing::error!(%version, "the updated daemon did not get ready, putting the old exe back");
    match roll_back(&exe, version) {
        Ok(()) => {
            if let Err(e) = without_hook(&mut Command::new(&exe))
                .stdin(Stdio::null())
                .spawn()
            {
                tracing::error!("the old exe did not start: {e}");
            }
        }
        Err(e) => tracing::error!("the old exe could not be put back: {e}"),
    }
}

/// Waits until `ready` appears (taken then) or `child` ends; `true` keeps the new daemon. An end
/// with success is a hand-over to a daemon a launch in the gap started; a failure, or no marker
/// within `limit`, is no start, and a child still running is killed.
fn supervise(child: &mut Child, ready: &Path, limit: Duration) -> bool {
    let end = Instant::now() + limit;
    loop {
        if fs::remove_file(ready).is_ok() {
            return true;
        }
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < end => thread::sleep(READY_POLL),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// Puts the old exe back after a failed update and records `version` as failed.
fn roll_back(exe: &Path, version: &str) -> io::Result<()> {
    unswap(exe, &staged(exe), &retired(exe))?;
    if let Err(e) = fs::write(failed_marker(exe), version) {
        tracing::warn!("failed update not recorded, it may be installed again: {e}");
    }
    Ok(())
}

/// In a daemon started with [`AFTER_UPDATE_ARG`], once it serves the pipe: tells the watchdog the
/// update works. The file's existence is the signal, so one create is atomic.
pub fn signal_ready() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    if let Err(e) = fs::write(ready_marker(&exe), b"") {
        tracing::warn!("update ready marker not written: {e}");
    }
}

/// Starts `exe` as a daemon after an update. With `stdin` piped it waits for this process to end;
/// with null it takes the pipe at once.
fn start(exe: &Path, settings: bool, stdin: Stdio) -> io::Result<Child> {
    let mut cmd = Command::new(exe);
    cmd.arg(AFTER_UPDATE_ARG).stdin(stdin);
    if settings {
        cmd.arg(OPEN_SETTINGS_ARG);
    }
    without_hook(&mut cmd)
        .spawn()
        .inspect_err(|e| tracing::error!("new daemon not started: {e}"))
}

/// The test hook would make the next daemon update itself again, in a loop.
fn without_hook(cmd: &mut Command) -> &mut Command {
    cmd.env_remove(update::FAKE_VERSION_ENV)
}

/// In a daemon started by [`relaunch`]: returns once the old daemon ended (its end closes our
/// stdin), or after [`PARENT_LIMIT`].
pub fn wait_for_parent() {
    let (tx, rx) = mpsc::channel();
    let reader = thread::Builder::new()
        .name("wait-parent".into())
        .spawn(move || {
            let _ = io::copy(&mut io::stdin(), &mut io::sink());
            let _ = tx.send(());
        });
    if reader.is_ok() {
        let _ = rx.recv_timeout(PARENT_LIMIT);
    }
}

/// Before the first check: the `.old` of the last update, a `.new` never swapped in (downloaded
/// again by the check) and a ready marker no watchdog took are deleted.
fn remove_leftovers(exe: &Path) {
    let new = staged(exe);
    // Builds up to 2026-12 staged as `<exe>.new`; their rollback leaves that file here.
    let mut former = exe.as_os_str().to_os_string();
    former.push(".new");
    let former = PathBuf::from(former);
    for path in [
        retired(exe),
        part_path(&new),
        new,
        part_path(&former),
        former,
        ready_marker(exe),
    ] {
        match fs::remove_file(&path) {
            Ok(()) => tracing::info!(file = ?path.file_name(), "update leftover removed"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(file = ?path.file_name(), "update leftover not removed: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::scratch::scratch_dir;

    fn dir(name: &str) -> PathBuf {
        scratch_dir(&format!("oxi-update-{}-{name}", std::process::id()))
    }

    #[test]
    fn names_beside_the_exe() {
        let exe = Path::new(r"C:\apps\OxiYapper\OxiYapper.exe");
        assert_eq!(
            staged(exe),
            Path::new(r"C:\apps\OxiYapper\OxiYapper.new.exe")
        );
        assert_eq!(
            retired(exe),
            Path::new(r"C:\apps\OxiYapper\OxiYapper.old.exe")
        );
        let single = Path::new(r"C:\d\OxiYapper-0.1.0-pre.12-windows-x64.exe");
        assert_eq!(
            retired(single),
            Path::new(r"C:\d\OxiYapper-0.1.0-pre.12-windows-x64.old.exe")
        );
        assert_eq!(
            ready_marker(exe),
            Path::new(r"C:\apps\OxiYapper\OxiYapper.update-ready")
        );
        assert_eq!(
            failed_marker(exe),
            Path::new(r"C:\apps\OxiYapper\OxiYapper.update-failed")
        );
    }

    #[test]
    fn leftovers_of_this_and_of_earlier_builds_go_and_the_rest_stays() {
        let (d, exe, new, old) = folder("leftovers");
        let gone = [
            old,
            part_path(&new),
            new,
            d.join("OxiYapper.exe.new"),
            d.join("OxiYapper.exe.new.part"),
            ready_marker(&exe),
        ];
        for path in &gone {
            fs::write(path, b"x").unwrap();
        }
        fs::write(failed_marker(&exe), "0.2.0").unwrap();
        remove_leftovers(&exe);
        for path in &gone {
            assert!(!path.exists(), "{path:?}");
        }
        assert!(exe.exists() && failed_marker(&exe).exists());
        assert!(d.join("vcruntime140.dll").exists());
    }

    #[test]
    fn a_swap_waits_for_every_job_and_the_last_end_wakes_it() {
        static ON: Mutex<Jobs> = Mutex::new(Jobs::new());
        let wait = |later| lock(&ON).wait(Instant::now() + later);
        assert_eq!(wait(Duration::ZERO), None, "nothing ran");
        let (tx, woken) = mpsc::channel();
        lock(&ON).waker = Some(tx);
        let (one, two) = (Hold::on(&ON), Hold::on(&ON));
        drop(one);
        assert_eq!(wait(SETTLE), Some(Duration::MAX));
        assert!(woken.try_recv().is_err(), "one job still runs");
        // A job that panics releases it too.
        let died = thread::spawn(move || {
            let _hold = two;
            panic!("the job of this test dies");
        });
        assert!(died.join().is_err());
        assert!(matches!(woken.try_recv(), Ok(Inbox::Event(Event::Tick))));
        // The next run of a comparison comes only after the result of this one.
        assert!(wait(Duration::ZERO).is_some_and(|left| left <= SETTLE));
        assert_eq!(wait(SETTLE), None);
    }

    /// A stand-in for the new daemon: `cmd /C <script>`, its stdin held open by the test.
    fn fake_daemon(script: &str) -> Child {
        Command::new("cmd")
            .args(["/C", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    #[test]
    fn the_watchdog_keeps_a_ready_daemon_and_kills_a_silent_one() {
        let d = dir("ready");
        let exe = d.join("OxiYapper.exe");
        let ready = ready_marker(&exe);

        // `pause` waits for its stdin, like a daemon that runs on.
        let mut serving = fake_daemon("pause");
        fs::write(&ready, b"").unwrap();
        assert!(supervise(&mut serving, &ready, Duration::from_secs(20)));
        assert!(!ready.exists(), "the marker is taken");
        assert!(
            serving.try_wait().unwrap().is_none(),
            "a ready daemon runs on"
        );
        let _ = serving.kill();
        let _ = serving.wait();

        let mut silent = fake_daemon("pause");
        let start = Instant::now();
        assert!(!supervise(&mut silent, &ready, Duration::from_millis(300)));
        assert!(start.elapsed() >= Duration::from_millis(300));
        assert!(silent.try_wait().unwrap().is_some(), "killed");

        // A start that fails is seen at once, not after the limit.
        let start = Instant::now();
        assert!(!supervise(
            &mut fake_daemon("exit 3"),
            &ready,
            Duration::from_secs(20)
        ));
        assert!(start.elapsed() < Duration::from_secs(10));
        // A clean end handed over to a daemon already running: kept.
        assert!(supervise(
            &mut fake_daemon("exit 0"),
            &ready,
            Duration::from_secs(20)
        ));
    }

    #[test]
    fn a_rollback_puts_the_old_exe_back_and_records_the_version() {
        let (d, exe, new, old) = folder("rollback-ready");
        fs::write(&new, b"new exe").unwrap();
        swap(&exe, &new, &old).unwrap();
        roll_back(&exe, "0.2.0").unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"old exe");
        assert_eq!(fs::read(&new).unwrap(), b"new exe");
        assert!(!old.exists());
        assert_eq!(fs::read_to_string(failed_marker(&exe)).unwrap(), "0.2.0");
        assert_eq!(fs::read(d.join("vcruntime140.dll")).unwrap(), b"dll");
        // Nothing to put back: an error, and the exe stays.
        assert!(roll_back(&exe, "0.2.0").is_err());
        assert_eq!(fs::read(&exe).unwrap(), b"old exe");
    }

    #[test]
    fn a_version_that_did_not_start_is_offered_not_installed() {
        let mut r = rig(
            "failed",
            "0.1.0-pre.12",
            releases("0.1.0-pre.13"),
            sums("0.1.0-pre.13"),
            good_file(),
        );
        fs::write(failed_marker(&r.updater.exe), "0.1.0-pre.13").unwrap();
        assert!(r.updater.check(false).is_none());
        assert!(matches!(
            statuses(&r.pushes).last(),
            Some(Status::Available { .. })
        ));
        assert!(!staged(&r.updater.exe).exists());
        // Another version installs.
        fs::write(failed_marker(&r.updater.exe), "0.1.0-pre.11").unwrap();
        assert!(r.updater.check(false).is_some());
    }

    /// The exe folder of the portable zip, with KB-sized fakes.
    fn folder(name: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        let d = dir(name);
        let exe = d.join("OxiYapper.exe");
        fs::write(&exe, b"old exe").unwrap();
        fs::write(d.join("vcruntime140.dll"), b"dll").unwrap();
        fs::write(d.join("portable"), b"").unwrap();
        (d.clone(), exe.clone(), staged(&exe), retired(&exe))
    }

    #[test]
    fn swap_puts_the_new_exe_in_place_and_keeps_the_rest() {
        let (d, exe, new, old) = folder("swap");
        fs::write(&new, b"new exe").unwrap();
        fs::write(&old, b"stale old").unwrap();
        swap(&exe, &new, &old).unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"new exe");
        assert_eq!(fs::read(&old).unwrap(), b"old exe");
        assert!(!new.exists());
        assert_eq!(fs::read(d.join("vcruntime140.dll")).unwrap(), b"dll");
        assert!(d.join("portable").exists());

        unswap(&exe, &new, &old).unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"old exe");
        assert_eq!(fs::read(&new).unwrap(), b"new exe");
        assert!(!old.exists());
    }

    #[test]
    fn a_failed_swap_leaves_the_running_exe() {
        let (_d, exe, new, old) = folder("rollback");
        // No `.new`: the second rename fails, the first is undone.
        assert!(swap(&exe, &new, &old).is_err());
        assert_eq!(fs::read(&exe).unwrap(), b"old exe");
        assert!(!old.exists());
        // An `.old` that cannot be removed (a folder here) stops it before anything moves.
        fs::create_dir(&old).unwrap();
        fs::write(old.join("x"), b"x").unwrap();
        fs::write(&new, b"new exe").unwrap();
        assert!(swap(&exe, &new, &old).is_err());
        assert_eq!(fs::read(&exe).unwrap(), b"old exe");
        assert_eq!(fs::read(&new).unwrap(), b"new exe");
    }

    const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn releases(tag: &str) -> String {
        let base = format!("https://github.com/makarasty/OxiYapper/releases/download/v{tag}");
        format!(
            r#"[{{"tag_name": "v{tag}", "draft": false, "prerelease": true, "assets": [
                {{"name": "OxiYapper-{tag}-windows-x64.exe", "size": 8, "browser_download_url": "{base}/OxiYapper-{tag}-windows-x64.exe"}},
                {{"name": "SHA256SUMS", "size": 100, "browser_download_url": "{base}/SHA256SUMS"}}
            ]}}]"#
        )
    }

    struct Rig {
        updater: Updater,
        pushes: Receiver<Push>,
        dir: PathBuf,
    }

    /// An updater for `exe` in a temp folder whose network serves `list`, `SHA256SUMS` with `sums`
    /// and an exe through `file`.
    fn rig(name: &str, current: &str, list: String, sums: String, file: Box<FileFn>) -> Rig {
        let (dir, exe, _, _) = folder(name);
        let pushes = Pushes::default();
        let (_, rx) = pushes.claim(0);
        let updater = Updater {
            net: Net {
                text: Box::new(move |url, _| {
                    Ok(if url.ends_with("SHA256SUMS") {
                        sums.clone()
                    } else {
                        list.clone()
                    })
                }),
                file,
                probe: Box::new(|_| Ok(())),
            },
            exe,
            config: dir.join("config.toml"),
            report: Reporter {
                status: Arc::default(),
                pushes,
            },
            current: Version::parse(current),
            may_install: true,
            updated: false,
            last_system: NOT_READ,
        };
        Rig {
            updater,
            pushes: rx,
            dir,
        }
    }

    fn good_file() -> Box<FileFn> {
        Box::new(|_, dest, size, sha, progress| {
            assert_eq!(sha, SHA);
            progress(size / 2, size);
            progress(size, size);
            fs::write(dest, b"new exe").unwrap();
            Ok(())
        })
    }

    fn sums(tag: &str) -> String {
        format!("{SHA}  OxiYapper-{tag}-windows-x64.exe\n")
    }

    fn statuses(rx: &Receiver<Push>) -> Vec<Status> {
        rx.try_iter()
            .filter_map(|p| match p {
                Push::Update { status } => Some(status),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_newer_release_is_downloaded_checked_and_staged() {
        let mut r = rig(
            "stage",
            "0.1.0-pre.12",
            releases("0.1.0-pre.13"),
            sums("0.1.0-pre.13"),
            good_file(),
        );
        let staged = r.updater.check(false).expect("staged");
        assert_eq!(staged.version, "0.1.0-pre.13");
        assert_eq!(fs::read(&staged.new).unwrap(), b"new exe");
        assert_eq!(
            fs::read(&staged.exe).unwrap(),
            b"old exe",
            "nothing swapped yet"
        );
        let seen = statuses(&r.pushes);
        assert_eq!(seen.first(), Some(&Status::Checking));
        assert!(seen.contains(&Status::Downloading {
            version: "0.1.0-pre.13".into(),
            percent: 50
        }));
        assert_eq!(
            seen.last(),
            Some(&Status::Ready {
                version: "0.1.0-pre.13".into()
            })
        );
        // Waiting for the swap: a second check does nothing.
        assert!(r.updater.check(true).is_none());
    }

    #[test]
    fn the_same_or_an_older_release_is_up_to_date() {
        let mut r = rig(
            "same",
            "0.1.0-pre.13",
            releases("0.1.0-pre.13"),
            String::new(),
            good_file(),
        );
        assert!(r.updater.check(false).is_none());
        assert_eq!(statuses(&r.pushes).last(), Some(&Status::UpToDate));
        r.updater.updated = true;
        assert!(r.updater.check(false).is_none());
        assert_eq!(statuses(&r.pushes).last(), Some(&Status::Updated));
    }

    #[test]
    fn an_exe_missing_from_the_sums_is_offered_not_downloaded() {
        let file: Box<FileFn> = Box::new(|_, _, _, _, _| panic!("no download without a checksum"));
        let mut r = rig(
            "nosum",
            "0.1.0-pre.12",
            releases("0.1.0-pre.13"),
            sums("0.1.0-pre.99"),
            file,
        );
        assert!(r.updater.check(false).is_none());
        assert_eq!(
            statuses(&r.pushes).last(),
            Some(&Status::Available {
                version: "0.1.0-pre.13".into(),
                page: "https://github.com/makarasty/OxiYapper/releases/tag/v0.1.0-pre.13".into()
            })
        );
        assert!(!staged(&r.updater.exe).exists());
    }

    #[test]
    fn a_checksum_mismatch_or_an_unwritable_folder_leaves_the_exe_and_offers_the_page() {
        for (name, err) in [
            (
                "mismatch",
                (|| DownloadError::Hash {
                    expected: SHA.into(),
                    actual: "b".repeat(64),
                }) as fn() -> DownloadError,
            ),
            ("readonly", || {
                DownloadError::Io(io::ErrorKind::PermissionDenied.into())
            }),
        ] {
            let file: Box<FileFn> = Box::new(move |_, _, _, _, _| Err(err()));
            let mut r = rig(
                name,
                "0.1.0-pre.12",
                releases("0.1.0-pre.13"),
                sums("0.1.0-pre.13"),
                file,
            );
            assert!(r.updater.check(false).is_none(), "{name}");
            assert!(
                matches!(statuses(&r.pushes).last(), Some(Status::Available { .. })),
                "{name}"
            );
            assert_eq!(fs::read(&r.updater.exe).unwrap(), b"old exe");
        }
    }

    #[test]
    fn an_exe_that_does_not_start_is_deleted_and_offered() {
        let mut r = rig(
            "probe",
            "0.1.0-pre.12",
            releases("0.1.0-pre.13"),
            sums("0.1.0-pre.13"),
            good_file(),
        );
        r.updater.net.probe = Box::new(|_| anyhow::bail!("exit 1"));
        assert!(r.updater.check(false).is_none());
        assert!(!staged(&r.updater.exe).exists());
        assert!(matches!(
            statuses(&r.pushes).last(),
            Some(Status::Available { .. })
        ));
    }

    #[test]
    fn automatic_install_off_or_checks_off_follow_the_config() {
        let mut r = rig(
            "config",
            "0.1.0-pre.12",
            releases("0.1.0-pre.13"),
            sums("0.1.0-pre.13"),
            good_file(),
        );
        fs::write(r.dir.join("config.toml"), "[system]\nauto_update = false\n").unwrap();
        assert!(r.updater.check(false).is_none());
        assert!(matches!(
            statuses(&r.pushes).last(),
            Some(Status::Available { .. })
        ));
        fs::write(
            r.dir.join("config.toml"),
            "[system]\nupdate_check = false\n",
        )
        .unwrap();
        assert!(r.updater.check(false).is_none());
        assert_eq!(statuses(&r.pushes), [Status::Off]);
        // "Check now" still checks.
        assert!(r.updater.check(true).is_some());
    }

    #[test]
    fn a_config_that_cannot_be_read_never_turns_updates_back_on() {
        let mut r = rig(
            "badconfig",
            "0.1.0-pre.12",
            releases("0.1.0-pre.13"),
            sums("0.1.0-pre.13"),
            good_file(),
        );
        let config = r.dir.join("config.toml");
        let switches = |u: &mut Updater| {
            let s = u.system();
            (s.update_check, s.auto_update)
        };
        assert_eq!(switches(&mut r.updater), (true, true), "no file: defaults");
        // Broken before any good read: both off.
        fs::write(&config, "[system\n").unwrap();
        assert!(r.updater.check(false).is_none());
        assert_eq!(statuses(&r.pushes), [Status::Off]);
        // Broken after a good read: what the user chose, on or off.
        fs::write(&config, "[system]\nauto_update = false\n").unwrap();
        assert_eq!(switches(&mut r.updater), (true, false));
        fs::write(&config, "[system\n").unwrap();
        assert_eq!(switches(&mut r.updater), (true, false));
        // Not readable at all (a folder in its place) is no missing file.
        fs::remove_file(&config).unwrap();
        fs::create_dir(&config).unwrap();
        assert_eq!(switches(&mut r.updater), (true, false));
    }

    #[test]
    fn no_answer_is_a_quiet_failure() {
        let mut r = rig(
            "offline",
            "0.1.0",
            String::new(),
            String::new(),
            good_file(),
        );
        r.updater.net.text = Box::new(|_, _| Err(DownloadError::Http(403)));
        assert!(r.updater.check(false).is_none());
        assert_eq!(statuses(&r.pushes), [Status::Checking, Status::Failed]);
    }

    #[test]
    fn the_probe_refuses_a_file_that_is_no_program() {
        let d = dir("probe-real");
        let fake = d.join("fake.exe");
        fs::write(&fake, b"not a program").unwrap();
        assert!(probe(&fake).is_err());
    }
}
