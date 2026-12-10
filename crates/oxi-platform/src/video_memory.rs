//! The graphics memory the OS lets this process use on each adapter (DXGI 1.4
//! `QueryVideoMemoryInfo`, local segment) for "Run on: Auto" (`oxi_core::placement`), and a wait
//! for the OS to change that budget. `Budget` is what the OS offers the asking process now: it
//! falls when another program (a game) takes memory. `CurrentUsage` is the asking process's
//! own, so the daemon's is about zero and the budget alone says what is free for a model.

use oxi_core::placement::VideoMemory;

/// A hardware adapter by the name DXGI gives it, with what it offers now.
pub type Budgets = Vec<(String, VideoMemory)>;

/// The budget of every hardware adapter; empty when DXGI fails. One OS call per adapter, so it
/// is for a model load, never a timer.
#[cfg(windows)]
pub fn budgets() -> Budgets {
    adapters()
        .into_iter()
        .filter_map(|(name, adapter)| Some((name, query(&adapter)?)))
        .collect()
}

#[cfg(windows)]
fn query(adapter: &windows::Win32::Graphics::Dxgi::IDXGIAdapter3) -> Option<VideoMemory> {
    use windows::Win32::Graphics::Dxgi::{
        DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO,
    };
    let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
    // SAFETY: `info` is a valid out structure; node 0 is the only node of a single adapter.
    unsafe { adapter.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &raw mut info) }
        .ok()?;
    Some(VideoMemory {
        budget: info.Budget,
        used: info.CurrentUsage,
    })
}

/// Hardware adapters that answer DXGI 1.4, by name; the software rasterizer has no memory of its
/// own to offer a model.
#[cfg(windows)]
fn adapters() -> Vec<(String, windows::Win32::Graphics::Dxgi::IDXGIAdapter3)> {
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIAdapter3, IDXGIFactory1,
    };
    use windows::core::Interface;
    // SAFETY: a plain factory creation; no COM apartment is needed for DXGI.
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut index = 0;
    // EnumAdapters1 fails (DXGI_ERROR_NOT_FOUND) past the last adapter.
    // SAFETY: `factory` is live; each adapter it returns is a live IDXGIAdapter1.
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(index) } {
        index += 1;
        // SAFETY: `adapter` is live.
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0.cast_unsigned() != 0 {
            continue;
        }
        let end = desc.Description.iter().position(|&c| c == 0).unwrap_or(128);
        if let Ok(adapter) = adapter.cast::<IDXGIAdapter3>() {
            out.push((String::from_utf16_lossy(&desc.Description[..end]), adapter));
        }
    }
    out
}

/// A running wait for budget changes of one adapter; dropping it stops the wait and frees the
/// thread. Idle it is one thread blocked in the kernel: no timer, no wakeups.
#[cfg(windows)]
pub struct BudgetWatch {
    stop: isize,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// The wait thread's stack: it only calls the OS and `on_change`.
#[cfg(windows)]
const WATCH_STACK: usize = 128 * 1024;

/// Calls `on_change` with the new budget each time the OS changes it for the adapter named
/// `adapter` (as [`budgets`] names it), on a thread of its own. `None` when the adapter is
/// not found or the OS refuses the registration.
#[cfg(windows)]
pub fn watch(
    adapter: &str,
    mut on_change: impl FnMut(VideoMemory) + Send + 'static,
) -> Option<BudgetWatch> {
    use std::ffi::c_void;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForMultipleObjects};
    // SAFETY: plain event creation; manual-reset so a stop is never lost.
    let stop = unsafe { CreateEventW(None, true, false, None) }.ok()?;
    let stop_raw = stop.0 as isize;
    let name = adapter.to_owned();
    let (ready, started) = std::sync::mpsc::channel::<bool>();
    let spawned = std::thread::Builder::new()
        .name("vram-budget".into())
        .stack_size(WATCH_STACK)
        .spawn(move || {
            let stop = HANDLE(stop_raw as *mut c_void);
            let found = adapters().into_iter().find(|(n, _)| *n == name);
            let Some((_, adapter)) = found else {
                let _ = ready.send(false);
                return;
            };
            // SAFETY: auto-reset: each wake consumes one signal.
            let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
                let _ = ready.send(false);
                return;
            };
            // SAFETY: `event` stays open until after the unregistration below.
            let cookie = unsafe { adapter.RegisterVideoMemoryBudgetChangeNotificationEvent(event) };
            let Ok(cookie) = cookie else {
                let _ = ready.send(false);
                // SAFETY: opened above, not registered.
                let _ = unsafe { CloseHandle(event) };
                return;
            };
            let _ = ready.send(true);
            loop {
                // SAFETY: both handles are open for the whole loop.
                let woke = unsafe { WaitForMultipleObjects(&[event, stop], false, INFINITE) };
                if woke != WAIT_OBJECT_0 {
                    break;
                }
                if let Some(now) = query(&adapter) {
                    on_change(now);
                }
            }
            // SAFETY: `cookie` came from the registration above; `event` is ours.
            unsafe {
                adapter.UnregisterVideoMemoryBudgetChangeNotification(cookie);
                let _ = CloseHandle(event);
            }
        });
    let thread = spawned.ok();
    if thread.is_some() && started.recv().unwrap_or(false) {
        return Some(BudgetWatch {
            stop: stop_raw,
            thread,
        });
    }
    drop(BudgetWatch {
        stop: stop_raw,
        thread,
    });
    None
}

#[cfg(windows)]
impl Drop for BudgetWatch {
    fn drop(&mut self) {
        use std::ffi::c_void;
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        use windows::Win32::System::Threading::SetEvent;
        let stop = HANDLE(self.stop as *mut c_void);
        // SAFETY: `stop` is the open event this value owns; the thread is joined before it closes.
        unsafe {
            let _ = SetEvent(stop);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        // SAFETY: the thread that waited on it is gone.
        unsafe {
            let _ = CloseHandle(stop);
        }
    }
}

/// See [`budgets`]: no DXGI here, so Auto trusts the card as it did before the rule.
#[cfg(not(windows))]
pub const fn budgets() -> Budgets {
    Vec::new()
}

/// A wait for budget changes; there is none on this OS.
#[cfg(not(windows))]
pub struct BudgetWatch;

/// See [`watch`].
#[cfg(not(windows))]
pub fn watch(
    _adapter: &str,
    _on_change: impl FnMut(VideoMemory) + Send + 'static,
) -> Option<BudgetWatch> {
    None
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn every_adapter_that_answers_has_a_budget_and_a_wait_starts_and_stops() {
        let found = budgets();
        eprintln!("budgets: {found:?}");
        // A VM may list no hardware adapter; a listed one has a name and a budget.
        assert!(found.iter().all(|(n, m)| !n.is_empty() && m.budget > 0));
        if let Some((name, _)) = found.first() {
            let started = std::time::Instant::now();
            let watch = watch(name, |_| {}).expect("the first adapter takes a registration");
            drop(watch);
            assert!(started.elapsed() < std::time::Duration::from_secs(5));
        }
        assert!(watch("no such adapter", |_| {}).is_none());
    }
}
