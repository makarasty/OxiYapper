//! The whisper worker's processes (`oxi_whisper::worker`, ARCHITECTURE section 8): each is the
//! daemon's own exe in the kill-on-close job of the decode child, so none outlives the daemon.

use std::io;
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, PoisonError};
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

/// The list a child answered, for the daemon's life; `None` until one did. An empty answer (no
/// GPU at all) is an answer too.
static DEVICES: Mutex<Option<Vec<Device>>> = Mutex::new(None);

/// The GPUs ggml sees, from a short-lived child: this process never starts the Vulkan loader. The
/// first answer stands until [`forget_devices`] (every Model page open and Test page would start a
/// child that loads Vulkan and every driver otherwise); a failed run is not kept, and the next
/// call asks again.
pub fn list_devices() -> Vec<Device> {
    cached(&DEVICES, || {
        start(true)
            .map_err(|e| e.to_string())
            .and_then(|child| read_devices(child, LIST_WAIT).map_err(|e| e.to_string()))
    })
}

/// A load found the configured GPU gone (or one that was not listed): the list may be stale, so
/// the next [`list_devices`] runs a child again.
pub(super) fn forget_devices() {
    *DEVICES.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

/// `cache`'s list, or what `scan` finds when there is none; a scan that fails leaves the cache
/// empty and answers no GPUs.
fn cached(
    cache: &Mutex<Option<Vec<Device>>>,
    scan: impl FnOnce() -> Result<Vec<Device>, String>,
) -> Vec<Device> {
    let mut held = cache.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(list) = &*held {
        return list.clone();
    }
    match scan() {
        Ok(found) => held.insert(found).clone(),
        Err(e) => {
            tracing::warn!("cannot list the GPUs: {e}");
            Vec::new()
        }
    }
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
    fn a_failed_scan_is_not_kept_and_an_empty_answer_is() {
        let cache = Mutex::new(None);
        let scans = std::cell::Cell::new(0);
        let ask = |found: Result<Vec<Device>, String>| {
            cached(&cache, || {
                scans.set(scans.get() + 1);
                found
            })
        };
        assert_eq!(ask(Err("child died".into())), Vec::<Device>::new());
        assert_eq!(ask(Err("again".into())), Vec::<Device>::new());
        assert_eq!(scans.get(), 2, "a failure asks again");
        assert_eq!(ask(Ok(Vec::new())), Vec::<Device>::new());
        assert_eq!(ask(Ok(vec![gpu("late")])), Vec::<Device>::new());
        assert_eq!(
            scans.get(),
            3,
            "no GPU at all is an answer: no child per page open"
        );
    }
}
