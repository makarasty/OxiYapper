//! The whisper worker's processes (`oxi_whisper::worker`, ARCHITECTURE section 8): each is the
//! daemon's own exe in the kill-on-close job of the decode child, so none outlives the daemon.

use std::io;
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use oxi_core::device::Device;
use oxi_whisper::worker::{CHILD_ARG, LIST_ARG, read_devices};

/// No console window for a child of the console-subsystem debug build.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// Listing the GPUs starts the Vulkan loader and every driver: seconds on a bad machine.
const LIST_WAIT: Duration = Duration::from_secs(15);

/// A new `--whisper-child` (`list`: with `--list-devices`), stdin and stdout piped.
fn start(list: bool) -> io::Result<Child> {
    let mut command = Command::new(std::env::current_exe()?);
    command.arg(CHILD_ARG);
    if list {
        command.arg(LIST_ARG);
    }
    let child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    oxi_platform::decode::guard_child(&child);
    Ok(child)
}

/// A worker that has no model yet; `Client::load` gives it one.
pub(super) fn start_worker() -> io::Result<Child> {
    start(false)
}

/// The last list a child answered, an empty one too; `None` until one did. A machine that got its
/// GPU (an eGPU, a driver update) is offered it after the refresh at the next settings window: a
/// PC with no GPU must not start the Vulkan loader on every Model or Test page open.
static DEVICES: Mutex<Option<Vec<Device>>> = Mutex::new(None);
/// A background refresh is under way.
static REFRESHING: AtomicBool = AtomicBool::new(false);

fn scan() -> Result<Vec<Device>, String> {
    start(true)
        .map_err(|e| e.to_string())
        .and_then(|child| read_devices(child, LIST_WAIT).map_err(|e| e.to_string()))
}

/// The GPUs ggml sees, from a short-lived child: this process never starts the Vulkan loader. The
/// kept list stands, so opening the Model or Test page starts no child; with none kept a child
/// runs now. A failed run is not kept either.
pub fn list_devices() -> Vec<Device> {
    cached(&DEVICES, scan)
}

/// A settings window connected: ask a child again in the background (the IPC thread never waits for
/// it) and keep its list for the pages of this session; the list kept meanwhile is served as it
/// is. One refresh at a time.
pub fn refresh_devices() {
    start_once(&REFRESHING, || {
        refresh(&DEVICES, scan());
    });
}

/// A load found the configured GPU gone (or one that was not listed): the list may be stale, so
/// the next [`list_devices`] runs a child again.
pub(super) fn forget_devices() {
    *DEVICES.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

/// `cache`'s list, or what `scan` finds when there is none; a find is kept, empty or not, and a
/// scan that fails answers no GPUs and keeps nothing.
fn cached(
    cache: &Mutex<Option<Vec<Device>>>,
    scan: impl FnOnce() -> Result<Vec<Device>, String>,
) -> Vec<Device> {
    let mut held = cache.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(list) = &*held {
        return list.clone();
    }
    match scan() {
        Ok(found) => {
            *held = Some(found.clone());
            found
        }
        Err(e) => {
            tracing::warn!("cannot list the GPUs: {e}");
            Vec::new()
        }
    }
}

/// A scan's answer for `cache`: a list (an empty one too) replaces what was kept, a failed run
/// leaves it.
fn refresh(cache: &Mutex<Option<Vec<Device>>>, found: Result<Vec<Device>, String>) {
    match found {
        Ok(list) => {
            *cache.lock().unwrap_or_else(PoisonError::into_inner) = Some(list);
        }
        Err(e) => tracing::warn!("cannot list the GPUs: {e}"),
    }
}

/// Runs `job` on a thread of its own unless `busy` says one is running; true when it started.
fn start_once(busy: &'static AtomicBool, job: impl FnOnce() + Send + 'static) -> bool {
    if busy.swap(true, Ordering::AcqRel) {
        return false;
    }
    let spawned = thread::Builder::new()
        .name("gpu-list".into())
        .spawn(move || {
            job();
            busy.store(false, Ordering::Release);
        });
    if spawned.is_err() {
        busy.store(false, Ordering::Release);
    }
    spawned.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gpu(name: &str) -> Device {
        Device {
            name: name.into(),
            description: String::new(),
            uma: false,
        }
    }

    #[test]
    fn the_first_good_list_stands_until_it_is_forgotten() {
        let cache = Mutex::new(None);
        let scans = std::cell::Cell::new(0);
        let ask = |found: Result<Vec<Device>, String>| {
            cached(&cache, || {
                scans.set(scans.get() + 1);
                found
            })
        };
        assert_eq!(ask(Ok(vec![gpu("Vulkan0")])), [gpu("Vulkan0")]);
        // Three more page opens: no scan, the same list.
        for _ in 0..3 {
            assert_eq!(ask(Ok(vec![gpu("other")])), [gpu("Vulkan0")]);
        }
        assert_eq!(scans.get(), 1);
        *cache.lock().unwrap() = None; // what `forget_devices` does to the static
        assert_eq!(ask(Ok(vec![gpu("Vulkan1")])), [gpu("Vulkan1")]);
        assert_eq!(scans.get(), 2);
    }

    #[test]
    fn a_failed_scan_is_not_kept_and_an_empty_one_is() {
        let cache = Mutex::new(None);
        let scans = std::cell::Cell::new(0);
        let ask = |found: Result<Vec<Device>, String>| {
            cached(&cache, || {
                scans.set(scans.get() + 1);
                found
            })
        };
        assert_eq!(ask(Err("child died".into())), Vec::<Device>::new());
        assert_eq!(ask(Ok(Vec::new())), Vec::<Device>::new());
        assert_eq!(
            scans.get(),
            2,
            "a failed run is not kept: the next call asks again"
        );
        // No GPU is an answer: more page opens start no Vulkan child.
        assert_eq!(ask(Ok(vec![gpu("late")])), Vec::<Device>::new());
        assert_eq!(scans.get(), 2);
        // A machine that gets a GPU later is offered it after the session refresh.
        refresh(&cache, Ok(vec![gpu("late")]));
        assert_eq!(ask(Ok(Vec::new())), [gpu("late")]);
        assert_eq!(scans.get(), 2);
    }

    #[test]
    fn a_session_refresh_replaces_clears_or_keeps_the_list() {
        let cache = Mutex::new(Some(vec![gpu("old")]));
        let kept = || cache.lock().unwrap().clone();
        refresh(&cache, Ok(vec![gpu("new"), gpu("igpu")]));
        assert_eq!(
            kept(),
            Some(vec![gpu("new"), gpu("igpu")]),
            "an eGPU appears"
        );
        refresh(&cache, Err("timeout".into()));
        assert_eq!(
            kept().map(|l| l.len()),
            Some(2),
            "a failed run keeps the list"
        );
        refresh(&cache, Ok(Vec::new()));
        assert_eq!(kept(), Some(Vec::new()), "no GPU left is kept as such");
    }

    #[test]
    fn one_background_refresh_at_a_time() {
        static BUSY: AtomicBool = AtomicBool::new(false);
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (started, ready) = std::sync::mpsc::channel::<()>();
        assert!(start_once(&BUSY, move || {
            started.send(()).unwrap();
            held.recv().unwrap();
        }));
        ready.recv().unwrap();
        assert!(!start_once(&BUSY, || panic!("a second refresh ran")));
        release.send(()).unwrap();
        // Done: the flag clears and another can start.
        while BUSY.load(Ordering::Acquire) {
            thread::yield_now();
        }
        assert!(start_once(&BUSY, || {}));
    }
}
