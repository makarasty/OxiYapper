//! Windows implementations of the platform traits (ARCHITECTURE section 4).

pub mod clipboard;
pub mod dirwatch;
pub mod display;
pub mod foreground;
pub mod hook;
pub mod input;
pub mod instance;
pub mod keys;
pub mod launchers;
pub mod mapped;
pub mod overlay;
pub mod pin;
pub mod pipe;
pub(crate) mod ring;
pub mod shortcuts;
pub mod tray;

/// `s` as a NUL-terminated UTF-16 string for a `W` API.
pub(crate) fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.as_ref().encode_wide().chain([0]).collect()
}

/// Gives this process's resident pages back to the system now; each returns on its next use.
pub fn trim_working_set() {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
    // SAFETY: the pseudo handle is always valid; (MAX, MAX) is the documented trim request.
    unsafe {
        SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

/// Gives back the pages that count as this process's own memory (heaps, stacks, the written
/// pages of the exe and its DLLs) and keeps the code that is only mapped from files: Task
/// Manager's "Memory" is the private working set, and the code a key-down runs then needs no
/// page fault. `VirtualUnlock` on a page that is not locked removes it from the working set (and
/// on a locked one it unlocks it, so the pages of [`pin`] are cut out of every range). The walk
/// stops at the first range after `keep_going` turns false: a key-down that arrives meanwhile
/// is not trimmed under. The written pages of the exe and of the system DLLs a key hook runs
/// through (`ntdll`, `kernelbase`, `kernel32`, `user32`, `win32u`) stay: the hook reaches them
/// before any Rust code, so none of them can be pinned one by one.
pub fn trim_private_pages(keep_going: impl Fn() -> bool) {
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_IMAGE, MEM_PRIVATE, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE,
        PAGE_EXECUTE_READ, PAGE_READONLY, VirtualQuery,
    };
    let kept_modules: Vec<usize> = [
        None,
        Some("ntdll.dll"),
        Some("kernelbase.dll"),
        Some("kernel32.dll"),
        Some("user32.dll"),
        Some("win32u.dll"),
    ]
    .into_iter()
    .map(|name| {
        let name = name.map(wide);
        let name = name.as_ref().map_or(std::ptr::null(), Vec::as_ptr);
        // SAFETY: null (the exe) or a NUL-terminated name that lives across the call.
        unsafe { GetModuleHandleW(name) as usize }
    })
    .filter(|&base| base != 0)
    .collect();
    let mut at = 0usize;
    loop {
        // SAFETY: an all-zero MEMORY_BASIC_INFORMATION is a valid out-parameter for the call.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is valid for the size passed; any address may be queried.
        let got = unsafe {
            VirtualQuery(
                at as *const _,
                &raw mut info,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if got == 0 || !keep_going() {
            return;
        }
        let kept_image = info.Type == MEM_IMAGE
            && (info.Protect & (PAGE_READONLY | PAGE_EXECUTE | PAGE_EXECUTE_READ) != 0
                || kept_modules.contains(&(info.AllocationBase as usize)));
        if info.State == MEM_COMMIT
            && (info.Type == MEM_PRIVATE || info.Type == MEM_IMAGE)
            && !kept_image
        {
            let base = info.BaseAddress as usize;
            pin::drop_unpinned(base, base.saturating_add(info.RegionSize));
        }
        let Some(next) = (info.BaseAddress as usize).checked_add(info.RegionSize) else {
            return;
        };
        at = next;
    }
}

/// Windows "Animation effects" is off.
pub fn reduced_motion() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW,
    };
    let mut animate: i32 = 1;
    // SAFETY: this action writes one BOOL through the pointer, which lives across the call.
    let ok = unsafe {
        SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, (&raw mut animate).cast(), 0)
    };
    ok != 0 && animate == 0
}
