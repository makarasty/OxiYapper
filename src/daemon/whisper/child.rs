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

/// The GPUs ggml sees, from a short-lived child: this process never starts the Vulkan loader. One
/// run per call; the last list that worked stands in when a run fails.
pub fn list_devices() -> Vec<Device> {
    static LAST: Mutex<Vec<Device>> = Mutex::new(Vec::new());
    let listed = start(true)
        .map_err(|e| e.to_string())
        .and_then(|child| read_devices(child, LIST_WAIT).map_err(|e| e.to_string()));
    let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
    match listed {
        Ok(found) => *last = found,
        Err(e) => tracing::warn!("cannot list the GPUs: {e}"),
    }
    last.clone()
}
