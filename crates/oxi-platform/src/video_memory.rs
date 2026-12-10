//! The graphics memory the OS lets this process use on each adapter (DXGI 1.4
//! `QueryVideoMemoryInfo`, local segment) for "Run on: Auto" (`oxi_core::placement`), and a wait
//! for the OS to change that budget. `Budget` is what the OS offers the asking process now: it
//! falls when another program (a game) takes memory. `CurrentUsage` is the asking process's
//! own, so the daemon's is about zero. The budget does not shrink for other processes' plain use,
//! so what the card has free system-wide comes from the PDH counter `Dedicated Usage`.

use oxi_core::placement::VideoMemory;

/// A hardware adapter by the name DXGI gives it, with what it offers now.
pub type Budgets = Vec<(String, VideoMemory)>;

/// The budget of every hardware adapter, and what is free on the card system-wide; empty when
/// DXGI fails. A handful of OS calls per load, never a timer.
#[cfg(windows)]
pub fn budgets() -> Budgets {
    let usage = system_usage();
    adapters()
        .into_iter()
        .filter_map(|found| {
            let mut memory = query(&found.adapter)?;
            // A card that shares system memory has a small dedicated slice that says nothing of
            // what it can use; the caller clears this for those.
            memory.adapter_free = usage
                .as_ref()
                .and_then(|u| u.iter().find(|(luid, _)| *luid == found.luid))
                .map(|(_, held)| found.dedicated.saturating_sub(*held));
            Some((found.name, memory))
        })
        .collect()
}

/// Dedicated graphics memory held on each adapter by every process, by adapter LUID, from the
/// performance counter `\GPU Adapter Memory(*)\Dedicated Usage` (PDH: vendor-neutral, no driver
/// SDK). The value is a raw count, so one collect is enough. `None` when the counter is missing
/// (a machine without WDDM 2 drivers) or PDH fails.
#[cfg(windows)]
fn system_usage() -> Option<Vec<(u64, u64)>> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::System::Performance::{
        PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_LARGE, PDH_MORE_DATA, PdhAddEnglishCounterW,
        PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhOpenQueryW,
    };
    let path: Vec<u16> = r"\GPU Adapter Memory(*)\Dedicated Usage"
        .encode_utf16()
        .chain([0])
        .collect();
    let mut query = null_mut();
    // SAFETY: plain PDH calls on handles made here and closed before returning; `path` is
    // NUL-terminated; the item buffer is as large as PDH said and 8-aligned (a `Vec<u64>`), and
    // each name pointer in it points inside that buffer.
    unsafe {
        if PdhOpenQueryW(null(), 0, &raw mut query) != 0 {
            return None;
        }
        let mut counter = null_mut();
        let read = (|| {
            if PdhAddEnglishCounterW(query, path.as_ptr(), 0, &raw mut counter) != 0
                || PdhCollectQueryData(query) != 0
            {
                return None;
            }
            let (mut bytes, mut count) = (0u32, 0u32);
            let first = PdhGetFormattedCounterArrayW(
                counter,
                PDH_FMT_LARGE,
                &raw mut bytes,
                &raw mut count,
                null_mut(),
            );
            if first != PDH_MORE_DATA {
                return None;
            }
            let mut buffer = vec![0u64; usize::try_from(bytes).ok()?.div_ceil(8)];
            let items = buffer.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
            if PdhGetFormattedCounterArrayW(
                counter,
                PDH_FMT_LARGE,
                &raw mut bytes,
                &raw mut count,
                items,
            ) != 0
            {
                return None;
            }
            let mut held: Vec<(u64, u64)> = Vec::new();
            for item in std::slice::from_raw_parts(items, usize::try_from(count).ok()?) {
                let mut len = 0;
                while *item.szName.add(len) != 0 {
                    len += 1;
                }
                let name = String::from_utf16_lossy(std::slice::from_raw_parts(item.szName, len));
                // PDH_CSTATUS_VALID_DATA (0) and PDH_CSTATUS_NEW_DATA (1) both carry a good value.
                let (Some(luid), true) = (luid_of(&name), matches!(item.FmtValue.CStatus, 0 | 1))
                else {
                    continue;
                };
                let bytes = u64::try_from(item.FmtValue.Anonymous.largeValue).unwrap_or(0);
                // An adapter may list several physical nodes: their usage adds up.
                match held.iter_mut().find(|(l, _)| *l == luid) {
                    Some((_, sum)) => *sum += bytes,
                    None => held.push((luid, bytes)),
                }
            }
            Some(held)
        })();
        PdhCloseQuery(query);
        read
    }
}

/// The adapter LUID of a counter instance name, `luid_0x<high>_0x<low>_phys_<n>`.
#[cfg(windows)]
fn luid_of(instance: &str) -> Option<u64> {
    let mut parts = instance.strip_prefix("luid_0x")?.split("_0x");
    let high = u64::from_str_radix(parts.next()?, 16).ok()?;
    let low = u64::from_str_radix(parts.next()?.split('_').next()?, 16).ok()?;
    Some(high << 32 | low)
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
        adapter_free: None,
    })
}

/// A hardware adapter that answers DXGI 1.4.
#[cfg(windows)]
struct Found {
    name: String,
    adapter: windows::Win32::Graphics::Dxgi::IDXGIAdapter3,
    /// `AdapterLuid` as one number, high part first, as the counter names write it.
    luid: u64,
    /// `DedicatedVideoMemory`.
    dedicated: u64,
}

/// Hardware adapters that answer DXGI 1.4; the software rasterizer has no memory of its own to
/// offer a model.
#[cfg(windows)]
fn adapters() -> Vec<Found> {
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
            out.push(Found {
                name: String::from_utf16_lossy(&desc.Description[..end]),
                adapter,
                luid: u64::from(desc.AdapterLuid.HighPart.cast_unsigned()) << 32
                    | u64::from(desc.AdapterLuid.LowPart),
                dedicated: u64::try_from(desc.DedicatedVideoMemory).unwrap_or(u64::MAX),
            });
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
/// `adapter` (as [`budgets`] names it; the `nth` of the adapters that go by that name, in DXGI's
/// order), on a thread of its own. `None` when the adapter is not found or the OS refuses the
/// registration.
#[cfg(windows)]
pub fn watch(
    adapter: &str,
    nth: usize,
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
            let Some(Found { adapter, .. }) =
                adapters().into_iter().filter(|a| a.name == name).nth(nth)
            else {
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
    _nth: usize,
    _on_change: impl FnMut(VideoMemory) + Send + 'static,
) -> Option<BudgetWatch> {
    None
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn a_counter_instance_names_its_adapter_luid() {
        assert_eq!(luid_of("luid_0x00000000_0x0000F7A4_phys_0"), Some(0xF7A4));
        assert_eq!(
            luid_of("luid_0x00000001_0x00000002_phys_1"),
            Some(0x1_0000_0002)
        );
        assert_eq!(luid_of("_Total"), None);
        assert_eq!(luid_of("luid_0xZZ_0x01_phys_0"), None);
    }

    #[test]
    fn every_adapter_that_answers_has_a_budget_and_a_wait_starts_and_stops() {
        let timer = std::time::Instant::now();
        let found = budgets();
        eprintln!("budgets() took {:?}", timer.elapsed());
        let again = std::time::Instant::now();
        let _ = budgets();
        eprintln!("a second budgets() took {:?}", again.elapsed());
        eprintln!("budgets: {found:?}");
        // A VM may list no hardware adapter; a listed one has a name and a budget.
        assert!(found.iter().all(|(n, m)| !n.is_empty() && m.budget > 0));
        if let Some((name, _)) = found.first() {
            let started = std::time::Instant::now();
            let watch = watch(name, 0, |_| {}).expect("the first adapter takes a registration");
            drop(watch);
            assert!(started.elapsed() < std::time::Duration::from_secs(5));
        }
        assert!(watch("no such adapter", 0, |_| {}).is_none());
    }
}
