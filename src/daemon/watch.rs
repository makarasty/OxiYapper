//! Config file watcher (ARCHITECTURE section 6): watches the config directory, not the file, so
//! an atomic rename-over is seen. A bad `config.toml` never replaces the last good one.
//!
//! The `config-watch` thread owns the directory watch; `run.rs` keeps the returned [`Watcher`]
//! alive for the daemon's life. The thread sleeps with no timeout while nothing changes (no
//! polling, no tick), and with a deadline only while a burst of changes settles. `notify` is how
//! a tray notice reaches the UI (`run.rs` wraps `UiCmd::Notify` and the UI wake-up): once per
//! reload that failed (`ConfigInvalid`) or was corrected (`ConfigAdjusted`).

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::mem;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use oxi_core::config::{ConfigError, ConfigFile};
use oxi_core::ipc::{Push, WatchedFile};
use oxi_core::machine::Notice;
use oxi_core::paths::{CONFIG_FILE, DICTIONARY_FILE, Layout, REPLACE_FILE};
use oxi_platform::os::dirwatch::{DirWatch, Stop, Wake};

use super::cmd::Inbox;

/// How long a read that failed for another reason than "gone" or "not UTF-8" (an editor holding
/// the file at its flush) is retried: `READ_RETRIES` more tries, `READ_RETRY_DELAY` apart.
const READ_RETRIES: u32 = 3;
const READ_RETRY_DELAY: Duration = Duration::from_millis(100);
/// Watching again after an error or the directory's removal: the first `REWATCH_TRIES` waits
/// start at `REWATCH_FIRST` and double up to `REWATCH_CAP`; after that, one try per `REWATCH_SLOW`.
const REWATCH_TRIES: u32 = 8;
const REWATCH_FIRST: Duration = Duration::from_millis(100);
const REWATCH_CAP: Duration = Duration::from_secs(2);
const REWATCH_SLOW: Duration = Duration::from_secs(30);

const DEBOUNCE: Duration = Duration::from_millis(200);

/// Keeps the watch running; dropping it stops it.
pub struct Watcher {
    stop: Arc<Stop>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop.signal();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Write the default `config.toml` when there is none. `create_new`, so a file that exists (or
/// appears meanwhile) is never touched.
pub fn ensure_config(layout: &Layout) -> io::Result<()> {
    fs::create_dir_all(&layout.config_dir)?;
    let text = ConfigFile::default()
        .to_toml_string()
        .map_err(io::Error::other)?;
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(layout.config_file())
    {
        Ok(mut f) => f.write_all(text.as_bytes()),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

/// Start watching `layout.config_dir`.
pub fn spawn(
    layout: &Layout,
    inbox: Sender<Inbox>,
    notify: impl Fn(Notice) + Send + 'static,
) -> io::Result<Watcher> {
    start(layout, DEBOUNCE, inbox, notify)
}

fn start(
    layout: &Layout,
    debounce: Duration,
    inbox: Sender<Inbox>,
    notify: impl Fn(Notice) + Send + 'static,
) -> io::Result<Watcher> {
    let stop = Arc::new(Stop::new()?);
    let watch = DirWatch::open(&layout.config_dir)?;
    let dir = layout.config_dir.clone();
    let config_file = layout.config_file();
    let thread = thread::Builder::new().name("config-watch".into()).spawn({
        let stop = Arc::clone(&stop);
        move || run(&stop, watch, &dir, debounce, &config_file, &inbox, &notify)
    })?;
    Ok(Watcher {
        stop,
        thread: Some(thread),
    })
}

/// The watcher thread: reload what changed once a burst of changes has settled; after a watch
/// error or the removal of the directory, watch again and reload everything once.
fn run(
    stop: &Stop,
    mut watch: DirWatch,
    dir: &Path,
    debounce: Duration,
    config_file: &Path,
    inbox: &Sender<Inbox>,
    notify: &impl Fn(Notice),
) {
    let mut pending = Pending::default();
    loop {
        let (changed, lost) = match watch.wait(stop, pending.timeout(Instant::now())) {
            Wake::Stop => return,
            Wake::Timeout => (pending.take(), false),
            Wake::Changed(names) => {
                let now = Instant::now();
                for name in &names {
                    pending.note(name, now, debounce);
                }
                continue;
            }
            Wake::Overflow => {
                pending.note_all(Instant::now(), debounce);
                continue;
            }
            Wake::Lost(e) => {
                tracing::warn!("config watch lost: {:?}", e.kind());
                pending = Pending::default();
                (Changed::ALL, true)
            }
        };
        if lost {
            let Some(again) = rewatch(stop, dir, watch) else {
                return;
            };
            watch = again;
        }
        if changed.config {
            reload_config(config_file, inbox, notify);
            super::ipc::announce(Push::FileChanged {
                file: WatchedFile::Config,
            });
        }
        if changed.assets {
            let _ = inbox.send(Inbox::AssetsChanged);
            // One flag for both files: the window checks each of them.
            for file in [WatchedFile::Dictionary, WatchedFile::Replace] {
                super::ipc::announce(Push::FileChanged { file });
            }
        }
    }
}

/// The wait before re-watch try number `attempt` (0-based).
fn rewatch_delay(attempt: u32) -> Duration {
    if attempt >= REWATCH_TRIES {
        return REWATCH_SLOW;
    }
    REWATCH_FIRST.saturating_mul(1 << attempt).min(REWATCH_CAP)
}

/// Watch `dir` again, backing off, until it works. `None` when the owner stopped us meanwhile.
fn rewatch(stop: &Stop, dir: &Path, lost: DirWatch) -> Option<DirWatch> {
    // The deletion of a watched directory ends only when its last handle closes.
    drop(lost);
    let mut attempt = 0u32;
    loop {
        // The wait is also where a Stop gets through; changes made meanwhile are covered by
        // the full reload that follows.
        if stop.wait(rewatch_delay(attempt)) {
            return None;
        }
        match DirWatch::open(dir) {
            Ok(watch) => return Some(watch),
            Err(e) => tracing::warn!("config watch not re-armed: {:?}", e.kind()),
        }
        if attempt + 1 == REWATCH_TRIES {
            tracing::error!("config directory not watched; retrying every 30 s");
        }
        attempt = attempt.saturating_add(1);
    }
}

/// The changes seen since the last reload, and when the burst is over: `debounce` after the last
/// one. No deadline while nothing is pending, so an idle watcher has nothing to wake for.
#[derive(Default)]
struct Pending {
    changed: Changed,
    due: Option<Instant>,
}

impl Pending {
    /// A change to the file `name`; one that is not watched arms nothing.
    fn note(&mut self, name: &OsStr, now: Instant, debounce: Duration) {
        if self.changed.note(Path::new(name)) {
            self.due = Some(now + debounce);
        }
    }

    /// Changes were lost (an overflow): treat everything as changed.
    fn note_all(&mut self, now: Instant, debounce: Duration) {
        self.changed = Changed::ALL;
        self.due = Some(now + debounce);
    }

    /// How long to wait for more; `None`: nothing is pending, wait for ever.
    fn timeout(&self, now: Instant) -> Option<Duration> {
        self.due.map(|due| due.saturating_duration_since(now))
    }

    fn take(&mut self) -> Changed {
        self.due = None;
        mem::take(&mut self.changed)
    }
}

/// Which watched files a batch of changes touched.
#[derive(Default)]
struct Changed {
    config: bool,
    assets: bool,
}

impl Changed {
    const ALL: Self = Self {
        config: true,
        assets: true,
    };

    /// Records the change to `path`; false when the name is not a watched file.
    fn note(&mut self, path: &Path) -> bool {
        match path.file_name().and_then(|n| n.to_str()) {
            Some(CONFIG_FILE) => self.config = true,
            Some(DICTIONARY_FILE | REPLACE_FILE) => self.assets = true,
            _ => return false,
        }
        true
    }
}

/// `read_to_string`, retried when the failure may pass (a sharing violation).
pub(super) fn read_with_retry(path: &Path) -> io::Result<String> {
    let mut retries = 0;
    loop {
        match fs::read_to_string(path) {
            Err(e)
                if retries < READ_RETRIES
                    && !matches!(e.kind(), ErrorKind::NotFound | ErrorKind::InvalidData) =>
            {
                retries += 1;
                thread::sleep(READ_RETRY_DELAY);
            }
            result => return result,
        }
    }
}

/// Read and parse `config.toml`, send the result to the coordinator. A file that is gone or
/// unreadable right now (mid-rename) is skipped: the last good config stays.
fn reload_config(path: &Path, inbox: &Sender<Inbox>, notify: &impl Fn(Notice)) {
    let text = match read_with_retry(path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return,
        Err(e) if e.kind() == ErrorKind::InvalidData => {
            send_error(
                inbox,
                notify,
                ConfigError::Invalid("not valid UTF-8".into()),
            );
            return;
        }
        Err(e) => {
            tracing::warn!("config.toml not read: {:?}", e.kind());
            return;
        }
    };
    match ConfigFile::parse(&text) {
        Ok(file) => {
            if !file.warnings.is_empty() {
                notify(Notice::ConfigAdjusted);
            }
            let _ = inbox.send(Inbox::Config {
                config: Box::new(file.config),
                warnings: file.warnings,
            });
        }
        Err(e) => send_error(inbox, notify, e),
    }
}

fn send_error(inbox: &Sender<Inbox>, notify: &impl Fn(Notice), e: ConfigError) {
    notify(Notice::ConfigInvalid);
    let _ = inbox.send(Inbox::ConfigError(e));
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{self, Receiver};
    use std::sync::{Arc, Mutex};

    use oxi_platform::fs::write_atomic;

    use super::*;
    use crate::log::scratch::scratch_dir;

    fn layout(name: &str) -> Layout {
        let dir = scratch_dir(&format!("oxi-watch-{name}-{}", std::process::id()));
        Layout {
            config_dir: dir.clone(),
            data_dir: dir.clone(),
            logs_dir: dir,
        }
    }

    fn notices() -> (Arc<Mutex<Vec<Notice>>>, impl Fn(Notice) + Send + 'static) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        (seen, move |n| sink.lock().unwrap().push(n))
    }

    /// How long a message that must come may take. `recv_timeout` returns the moment it arrives,
    /// so this costs nothing when the box is idle and covers a starved watcher thread under load.
    const WAIT_MS: u64 = 15_000;

    /// Waits up to `WAIT_MS` for the config with `device`.
    fn config_for(rx: &Receiver<Inbox>, device: &str) -> bool {
        let deadline = Instant::now() + Duration::from_millis(WAIT_MS);
        while Instant::now() < deadline {
            if matches!(next(rx, 100), Some(Inbox::Config { config, .. }) if config.audio.device == device)
            {
                return true;
            }
        }
        false
    }

    /// The next message within `ms`, or `None`.
    fn next(rx: &Receiver<Inbox>, ms: u64) -> Option<Inbox> {
        rx.recv_timeout(Duration::from_millis(ms)).ok()
    }

    #[test]
    fn ensure_config_creates_defaults_and_never_overwrites() {
        let l = layout("ensure");
        let path = l.config_file();
        ensure_config(&l).unwrap();
        assert!(ConfigFile::parse(&fs::read_to_string(&path).unwrap()).is_ok());
        fs::write(&path, "# mine\n").unwrap();
        ensure_config(&l).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "# mine\n");
    }

    #[test]
    fn rewatch_backs_off_then_goes_slow() {
        let ms = |a| rewatch_delay(a).as_millis();
        assert_eq!(
            [ms(0), ms(1), ms(4), ms(5), ms(7)],
            [100, 200, 1600, 2000, 2000]
        );
        assert_eq!(rewatch_delay(REWATCH_TRIES), REWATCH_SLOW);
        assert_eq!(rewatch_delay(u32::MAX), REWATCH_SLOW);
    }

    #[test]
    fn changed_picks_watched_names_only() {
        let mut c = Changed::default();
        c.note(Path::new("d/config.toml.tmp"));
        c.note(Path::new("d/notes.txt"));
        assert!(!c.config && !c.assets);
        c.note(Path::new("d/replace.txt"));
        assert!(c.assets && !c.config);
        c.note(Path::new("d/config.toml"));
        assert!(c.config);
    }

    #[test]
    fn nothing_pending_means_no_deadline_and_a_burst_settles_after_its_last_change() {
        let (t0, d) = (Instant::now(), Duration::from_millis(200));
        let mut p = Pending::default();
        assert_eq!(p.timeout(t0), None, "idle: wait for ever");
        p.note(OsStr::new("notes.txt"), t0, d);
        assert_eq!(p.timeout(t0), None, "an unwatched name arms nothing");
        p.note(OsStr::new("config.toml.tmp"), t0, d);
        p.note(OsStr::new("config.toml"), t0, d);
        assert_eq!(p.timeout(t0 + d / 2), Some(d / 2));
        p.note(OsStr::new("dictionary.txt"), t0 + d / 2, d);
        assert_eq!(
            p.timeout(t0 + d),
            Some(d / 2),
            "the last change moves the deadline"
        );
        assert_eq!(
            p.timeout(t0 + d * 3),
            Some(Duration::ZERO),
            "overdue is now"
        );
        let c = p.take();
        assert!(c.config && c.assets);
        assert_eq!(p.timeout(t0 + d * 3), None);
        assert!(!p.take().config, "taken once");
    }

    #[test]
    fn an_overflow_reloads_everything_after_the_debounce() {
        let (t0, d) = (Instant::now(), Duration::from_millis(200));
        let mut p = Pending::default();
        p.note_all(t0, d);
        assert_eq!(p.timeout(t0), Some(d));
        let c = p.take();
        assert!(c.config && c.assets);
    }

    #[test]
    fn good_config_reloads_after_each_rename() {
        let l = layout("good");
        let (tx, rx) = mpsc::channel();
        let (seen, notify) = notices();
        let _w = start(&l, Duration::from_millis(50), tx, notify).unwrap();
        for device in ["Mic A", "Mic B"] {
            write_atomic(
                &l.config_file(),
                format!("[audio]\ndevice = \"{device}\"\n").as_bytes(),
            )
            .unwrap();
            match next(&rx, WAIT_MS) {
                Some(Inbox::Config { config, warnings }) => {
                    assert_eq!(config.audio.device, device);
                    assert_eq!(warnings, Vec::<String>::new());
                }
                _ => panic!("no config for {device}"),
            }
        }
        assert!(next(&rx, 200).is_none(), "exactly one reload per write");
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn broken_config_sends_error_with_line_and_no_config() {
        let l = layout("broken");
        let (tx, rx) = mpsc::channel();
        let (seen, notify) = notices();
        let _w = start(&l, Duration::from_millis(50), tx, notify).unwrap();
        write_atomic(&l.config_file(), b"[audio]\ngain_db = \n").unwrap();
        match next(&rx, WAIT_MS) {
            Some(Inbox::ConfigError(ConfigError::Syntax { line, .. })) => assert_eq!(line, 2),
            _ => panic!("expected a syntax error"),
        }
        assert!(next(&rx, 200).is_none(), "no Config follows an error");
        assert_eq!(*seen.lock().unwrap(), [Notice::ConfigInvalid]);
    }

    #[test]
    fn corrected_values_notify_once_and_carry_warnings() {
        let l = layout("warn");
        let (tx, rx) = mpsc::channel();
        let (seen, notify) = notices();
        let _w = start(&l, Duration::from_millis(50), tx, notify).unwrap();
        write_atomic(&l.config_file(), b"[audio]\nmeter_sensitivity_db = 99.0\n").unwrap();
        match next(&rx, WAIT_MS) {
            Some(Inbox::Config { warnings, .. }) => assert_eq!(warnings.len(), 1),
            _ => panic!("expected a config"),
        }
        assert_eq!(*seen.lock().unwrap(), [Notice::ConfigAdjusted]);
    }

    #[test]
    fn text_files_send_assets_changed_and_nothing_else() {
        let l = layout("assets");
        let (tx, rx) = mpsc::channel();
        let (_seen, notify) = notices();
        let _w = start(&l, Duration::from_millis(50), tx, notify).unwrap();
        write_atomic(&l.dictionary_file(), b"word\n").unwrap();
        assert!(matches!(next(&rx, WAIT_MS), Some(Inbox::AssetsChanged)));
        write_atomic(&l.config_dir.join("other.txt"), b"x").unwrap();
        assert!(next(&rx, 200).is_none());
    }

    #[test]
    fn watch_survives_the_directory_being_removed() {
        let l = layout("rearm");
        let (tx, rx) = mpsc::channel();
        let (_seen, notify) = notices();
        let _w = start(&l, Duration::from_millis(50), tx, notify).unwrap();
        fs::remove_dir_all(&l.config_dir).unwrap();
        thread::sleep(Duration::from_millis(250));
        fs::create_dir_all(&l.config_dir).unwrap();
        write_atomic(&l.config_file(), b"[audio]\ndevice = \"Mic R\"\n").unwrap();
        assert!(
            config_for(&rx, "Mic R"),
            "no config after the directory came back"
        );
        // Edits after the re-arm are still seen.
        write_atomic(
            &l.config_file(),
            b"[audio]
device = \"Mic S\"
",
        )
        .unwrap();
        assert!(config_for(&rx, "Mic S"), "edit after re-arm lost");
    }

    // Explorer's "delete" moves the folder to the Recycle Bin: its handle follows it and reports
    // nothing, so the parent says it went.
    #[test]
    fn watch_survives_the_directory_being_moved_away_and_replaced() {
        let l = layout("moved");
        let (tx, rx) = mpsc::channel();
        let (_seen, notify) = notices();
        let _w = start(&l, Duration::from_millis(50), tx, notify).unwrap();
        // A folder name the scratch guard removes when the test ends.
        let away = scratch_dir(&format!("oxi-watch-away-{}", std::process::id()));
        fs::remove_dir(&away).unwrap();
        fs::rename(&l.config_dir, &away).unwrap();
        thread::sleep(Duration::from_millis(250));
        fs::create_dir_all(&l.config_dir).unwrap();
        write_atomic(&l.config_file(), b"[audio]\ndevice = \"Mic M\"\n").unwrap();
        assert!(config_for(&rx, "Mic M"), "no config from the new folder");
        // The reload after a lost watch is of everything: the assets message follows, no second config.
        while let Some(msg) = next(&rx, 300) {
            assert!(!matches!(msg, Inbox::Config { .. }), "exactly one reload");
        }
        write_atomic(&l.config_file(), b"[audio]\ndevice = \"Mic N\"\n").unwrap();
        assert!(config_for(&rx, "Mic N"), "edit after re-arm lost");
    }

    /// An editor holding the file without sharing (Windows) fails the read for a moment.
    #[cfg(windows)]
    #[test]
    fn locked_file_is_retried_not_lost() {
        use std::os::windows::fs::OpenOptionsExt;
        let l = layout("locked");
        fs::write(
            l.config_file(),
            "[audio]
device = \"Mic L\"
",
        )
        .unwrap();
        let held = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(l.config_file())
            .unwrap();
        let release = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            drop(held);
        });
        let (tx, rx) = mpsc::channel();
        let (_seen, notify) = notices();
        reload_config(&l.config_file(), &tx, &notify);
        release.join().unwrap();
        assert!(
            matches!(next(&rx, 10), Some(Inbox::Config { config, .. }) if config.audio.device == "Mic L")
        );
    }
}
