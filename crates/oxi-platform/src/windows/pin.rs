//! Pages the idle trim ([`super::trim_private_pages`]) must leave alone: what the keyboard hook's
//! callback touches. A page trimmed from the working set can reach the pagefile under memory
//! pressure, and a hard fault inside a `WH_KEYBOARD_LL` callback that outlasts
//! `LowLevelHooksTimeout` makes Windows pass the key on and, on Win7 and later, drop the hook
//! silently (ARCHITECTURE section 11 item 12 reinstalls it only on unlock or resume). A locked page
//! is also kept by other tools that empty working sets.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::System::Memory::VirtualLock;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThreadStackLimits, GetProcessWorkingSetSize,
    SetProcessWorkingSetSize,
};

const PAGE: usize = 4096;
/// `ERROR_WORKING_SET_QUOTA`: more locked pages than the working-set minimum allows.
const WORKING_SET_QUOTA: u32 = 1453;
/// How much of the top of the hook thread's stack is locked: the message loop and the callback sit
/// in its first few KB; the rest is margin for the tracker and the channel send.
const STACK_TOP: usize = 64 * 1024;

/// Page-aligned `[start, end)` ranges locked so far, sorted and merged.
static PINNED: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());
static WARNED: AtomicBool = AtomicBool::new(false);

fn pinned() -> std::sync::MutexGuard<'static, Vec<(usize, usize)>> {
    PINNED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The page-aligned span covering `len` bytes at `addr`.
fn page_span(addr: usize, len: usize) -> (usize, usize) {
    let start = addr & !(PAGE - 1);
    if len == 0 {
        return (start, start);
    }
    let end = addr.saturating_add(len).saturating_add(PAGE - 1) & !(PAGE - 1);
    (start, end.max(start))
}

/// The parts of `[start, end)` that no range of `pinned` (sorted, merged) covers.
pub(super) fn outside(pinned: &[(usize, usize)], start: usize, end: usize) -> Vec<(usize, usize)> {
    let mut parts = Vec::new();
    let mut at = start;
    for &(s, e) in pinned {
        if e <= at {
            continue;
        }
        if s >= end {
            break;
        }
        if s > at {
            parts.push((at, s));
        }
        at = at.max(e);
    }
    if at < end {
        parts.push((at, end));
    }
    parts
}

fn insert(ranges: &mut Vec<(usize, usize)>, start: usize, end: usize) {
    ranges.push((start, end));
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for &(s, e) in ranges.iter() {
        match merged.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => merged.push((s, e)),
        }
    }
    *ranges = merged;
}

/// `ranges` without `[start, end)`.
fn remove(ranges: &[(usize, usize)], start: usize, end: usize) -> Vec<(usize, usize)> {
    ranges
        .iter()
        .flat_map(|&(s, e)| outside(&[(start, end)], s, e))
        .collect()
}

/// Drops the parts of `[start, end)` that are not pinned from the working set. It holds the lock
/// [`pin`] holds, so a range is never pinned and dropped at once.
pub(super) fn drop_unpinned(start: usize, end: usize) {
    use windows_sys::Win32::System::Memory::VirtualUnlock;
    let pins = pinned();
    for (s, e) in outside(&pins, start, end) {
        // SAFETY: a committed range of this process; the call only drops it from the working set.
        unsafe { VirtualUnlock(s as *const _, e - s) };
    }
}

/// Locks the pages of `len` bytes at `addr` into the working set and keeps the trim off them. A
/// failure leaves them trimmable and is logged once.
pub fn pin(addr: usize, len: usize) {
    let (start, end) = page_span(addr, len);
    if start == end {
        return;
    }
    let mut pins = pinned();
    let mut ok = lock(start, end);
    if !ok && unsafe_last_error() == WORKING_SET_QUOTA {
        let held: usize = pins.iter().map(|&(s, e)| e - s).sum();
        raise_minimum(held + (end - start));
        ok = lock(start, end);
    }
    if ok {
        insert(&mut pins, start, end);
    } else if !WARNED.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            error = unsafe_last_error(),
            "hook pages not locked, the idle trim may page them out"
        );
    }
}

fn unsafe_last_error() -> u32 {
    // SAFETY: no arguments; reads this thread's last error.
    unsafe { GetLastError() }
}

fn lock(start: usize, end: usize) -> bool {
    // SAFETY: a range of this process; a failure only leaves it unlocked.
    unsafe { VirtualLock(start as *const _, end - start) != 0 }
}

/// A lock past the working-set minimum fails: the minimum becomes what `locked` bytes need plus a
/// margin (Windows keeps 8 pages of the minimum unlockable), the maximum at least that. A minimum
/// that is big enough already is left alone.
fn raise_minimum(locked: usize) {
    let want = locked + 32 * PAGE;
    let (mut min, mut max) = (0usize, 0usize);
    // SAFETY: the pseudo handle of this process and two valid out-pointers.
    unsafe {
        let me = GetCurrentProcess();
        if GetProcessWorkingSetSize(me, &raw mut min, &raw mut max) != 0 && min < want {
            SetProcessWorkingSetSize(me, want, max.max(want + 64 * PAGE));
        }
    }
}

/// Unlocks the pages of `len` bytes at `addr` and forgets them, for a buffer that moved or went. A
/// neighbour that shared one of the pages is unlocked too: the caller pins its pages again.
pub fn unpin(addr: usize, len: usize) {
    use windows_sys::Win32::System::Memory::VirtualUnlock;
    let (start, end) = page_span(addr, len);
    if start == end {
        return;
    }
    let mut pins = pinned();
    // SAFETY: a range of this process; a page that is not locked only makes the call fail.
    unsafe { VirtualUnlock(start as *const _, end - start) };
    *pins = remove(&pins, start, end);
}

/// Address of the calling thread's TEB.
#[must_use]
#[cfg(target_arch = "x86_64")]
pub fn teb() -> usize {
    let teb: usize;
    // SAFETY: on x64 Windows `gs:[0x30]` holds the address of the thread's own TEB.
    unsafe {
        std::arch::asm!("mov {}, gs:[0x30]", out(reg) teb, options(nostack, preserves_flags, readonly));
    }
    teb
}

/// Address of the calling thread's TEB.
#[must_use]
#[cfg(target_arch = "aarch64")]
pub fn teb() -> usize {
    let teb: usize;
    // SAFETY: on Arm64 Windows `x18` holds the address of the thread's own TEB.
    unsafe {
        std::arch::asm!("mov {}, x18", out(reg) teb, options(nostack, preserves_flags, nomem));
    }
    teb
}

/// Bytes of a TEB (0x1838 on current Windows) and of a PEB (0x7d0), rounded up.
const TEB_LEN: usize = 0x1840;
const PEB_LEN: usize = 0x800;
/// Offsets in the TEB that `winternl.h` documents: the TLS pointer array and the PEB.
const TEB_TLS_ARRAY: usize = 0x58;
const TEB_PEB: usize = 0x60;

/// Locks what the system reads on its own before a callback's Rust code runs: the calling thread's
/// TEB, its TLS pointer array (every thread-local access goes through it) and the process's PEB
/// (`KiUserCallbackDispatcher` reads its callback table).
pub fn pin_thread_block() {
    let teb = teb();
    pin(teb, TEB_LEN);
    // SAFETY: the TEB is readable memory of this thread, and both fields are pointers at these
    // documented offsets.
    let (tls, peb) = unsafe {
        (
            ((teb + TEB_TLS_ARRAY) as *const usize).read(),
            ((teb + TEB_PEB) as *const usize).read(),
        )
    };
    pin(tls, 32 * size_of::<usize>());
    pin(peb, PEB_LEN);
}

/// The process's PEB, for tests.
#[cfg(test)]
pub fn peb() -> usize {
    // SAFETY: as in `pin_thread_block`.
    unsafe { ((teb() + TEB_PEB) as *const usize).read() }
}

/// Locks the top [`STACK_TOP`] bytes of the calling thread's stack, committing them first (a stack
/// commits as it grows, and a range that is not committed cannot be locked).
pub fn pin_stack_top() {
    commit_stack();
    let (mut low, mut high) = (0usize, 0usize);
    // SAFETY: two valid out-pointers.
    unsafe { GetCurrentThreadStackLimits(&raw mut low, &raw mut high) };
    if high - low >= STACK_TOP * 2 {
        pin(high - STACK_TOP, STACK_TOP);
    }
}

#[inline(never)]
#[allow(
    clippy::large_stack_arrays,
    reason = "touching these bytes is the point: it commits the stack range before it is locked"
)]
fn commit_stack() {
    let mut pad = [0u8; STACK_TOP];
    pad[0] = 1;
    std::hint::black_box(&mut pad);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_span_covers_whole_pages() {
        assert_eq!(page_span(0x1000, 1), (0x1000, 0x2000));
        assert_eq!(page_span(0x1fff, 2), (0x1000, 0x3000));
        assert_eq!(page_span(0x1234, 0), (0x1000, 0x1000));
    }

    #[test]
    fn the_trim_keeps_off_pinned_ranges_and_takes_the_rest() {
        let pins = [(0x3000, 0x5000), (0x8000, 0x9000)];
        assert_eq!(
            outside(&pins, 0x1000, 0xa000),
            [(0x1000, 0x3000), (0x5000, 0x8000), (0x9000, 0xa000)]
        );
        assert_eq!(outside(&pins, 0x3000, 0x5000), []);
        assert_eq!(outside(&pins, 0x4000, 0x6000), [(0x5000, 0x6000)]);
        assert_eq!(outside(&[], 0x1000, 0x2000), [(0x1000, 0x2000)]);
    }

    #[test]
    fn forgetting_a_range_leaves_the_rest_of_the_pins() {
        let pins = [(0x1000, 0x2000), (0x3000, 0x6000)];
        assert_eq!(
            remove(&pins, 0x4000, 0x5000),
            [(0x1000, 0x2000), (0x3000, 0x4000), (0x5000, 0x6000)]
        );
        assert_eq!(remove(&pins, 0x1000, 0x2000), [(0x3000, 0x6000)]);
        assert_eq!(remove(&pins, 0x7000, 0x8000), pins);
    }

    #[test]
    fn ranges_that_touch_merge() {
        let mut r = vec![(0x3000, 0x4000)];
        insert(&mut r, 0x1000, 0x2000);
        insert(&mut r, 0x4000, 0x5000);
        insert(&mut r, 0x1000, 0x2000);
        assert_eq!(r, [(0x1000, 0x2000), (0x3000, 0x5000)]);
    }
}
