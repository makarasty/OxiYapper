//! A directory watch that sleeps with no timeout: `ReadDirectoryChangesW` and a stop event are
//! waited on together, so a daemon with nothing changing does not wake at all (ARCHITECTURE
//! section 6). Names only: the caller decides which files matter and when a burst is over.

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::time::{Duration, Instant};
use std::{mem, ptr, slice};

use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE,
    FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
    FILE_NOTIFY_CHANGE_SIZE, FILE_NOTIFY_INFORMATION, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, ReadDirectoryChangesW,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};

/// The change buffer, in `u32`s so that `FILE_NOTIFY_INFORMATION` entries are aligned. A burst
/// that does not fit comes back as [`Wake::Overflow`].
const BUF_WORDS: usize = 1024;

fn manual_reset_event() -> io::Result<OwnedHandle> {
    // SAFETY: no security attributes and no name; the handle is checked and then owned.
    let handle = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `CreateEventW` returned a new handle that nothing else owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

/// Ends a [`DirWatch::wait`] from another thread. Stays signalled once set.
pub struct Stop(OwnedHandle);

impl Stop {
    pub fn new() -> io::Result<Self> {
        manual_reset_event().map(Self)
    }

    pub fn signal(&self) {
        // SAFETY: the handle is a live event owned by `self`.
        unsafe { SetEvent(self.0.as_raw_handle()) };
    }

    /// Sleeps up to `timeout`; true when stopped meanwhile.
    pub fn wait(&self, timeout: Duration) -> bool {
        // SAFETY: the handle is a live event owned by `self`.
        unsafe { WaitForSingleObject(self.0.as_raw_handle(), millis(timeout)) == WAIT_OBJECT_0 }
    }
}

/// `timeout` in whole milliseconds, rounded up, never `INFINITE`.
fn millis(timeout: Duration) -> u32 {
    u32::try_from(timeout.as_millis().saturating_add(1))
        .map_or(INFINITE - 1, |ms| ms.min(INFINITE - 1))
}

/// Why [`DirWatch::wait`] returned.
#[derive(Debug)]
pub enum Wake {
    Stop,
    Timeout,
    /// File names (relative to the directory) that were added, removed, renamed or written.
    Changed(Vec<OsString>),
    /// Changes were lost (buffer full): everything may have changed. The watch goes on.
    Overflow,
    /// The watch is dead or on the wrong folder (deleted, renamed, replaced, the volume went
    /// away); open it again.
    Lost(io::Error),
}

/// One directory, not its subfolders, with a read always pending.
struct Reader {
    dir: File,
    event: OwnedHandle,
    /// Boxed: the kernel writes to both until the pending read ends, so they must not move.
    overlapped: Box<OVERLAPPED>,
    buf: Box<[u32; BUF_WORDS]>,
    /// Which changes complete the read.
    filter: FILE_NOTIFY_CHANGE,
    /// A read is pending; `drop` cancels it before the buffer goes.
    armed: bool,
}

impl Reader {
    fn open(dir: &Path, filter: FILE_NOTIFY_CHANGE) -> io::Result<Self> {
        let dir = OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED)
            .open(dir)?;
        let event = manual_reset_event()?;
        // SAFETY: an all-zero OVERLAPPED is the documented start state.
        let mut overlapped: Box<OVERLAPPED> = Box::new(unsafe { mem::zeroed() });
        overlapped.hEvent = event.as_raw_handle();
        let mut reader = Self {
            dir,
            event,
            overlapped,
            buf: Box::new([0; BUF_WORDS]),
            filter,
            armed: false,
        };
        reader.arm()?;
        Ok(reader)
    }

    fn arm(&mut self) -> io::Result<()> {
        // SAFETY: the handle, buffer and OVERLAPPED are owned by `self` and stay put until the
        // read ends (`collect` takes it, `drop` cancels it).
        let ok = unsafe {
            ReadDirectoryChangesW(
                self.dir.as_raw_handle(),
                self.buf.as_mut_ptr().cast(),
                u32::try_from(size_of_val(&*self.buf)).unwrap_or(u32::MAX),
                0,
                self.filter,
                ptr::null_mut(),
                &raw mut *self.overlapped,
                None,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        self.armed = true;
        Ok(())
    }

    /// The finished read's names (`None`: the buffer overflowed), and a new read.
    fn collect(&mut self) -> io::Result<Option<Vec<OsString>>> {
        let mut bytes = 0u32;
        // SAFETY: the OVERLAPPED is the one of the read that signalled the event.
        let ok = unsafe {
            GetOverlappedResult(
                self.dir.as_raw_handle(),
                &raw const *self.overlapped,
                &raw mut bytes,
                0,
            )
        };
        self.armed = false;
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let names = self.names(bytes as usize);
        self.arm()?;
        // A completed read with no bytes is the system's "the buffer overflowed".
        Ok((!names.is_empty()).then_some(names))
    }

    /// The `FILE_NOTIFY_INFORMATION` chain in the first `len` bytes of the buffer.
    fn names(&self, len: usize) -> Vec<OsString> {
        let base = self.buf.as_ptr().cast::<u8>();
        let header = mem::offset_of!(FILE_NOTIFY_INFORMATION, FileName);
        let len = len.min(size_of_val(&*self.buf));
        let (mut at, mut names) = (0usize, Vec::new());
        while at + header <= len {
            // SAFETY: `at` is in the buffer and the header fits in `len`, which the system filled.
            let info =
                unsafe { ptr::read_unaligned(base.add(at).cast::<FILE_NOTIFY_INFORMATION>()) };
            let name_len = info.FileNameLength as usize;
            if at + header + name_len > len {
                break;
            }
            // SAFETY: the name's `name_len` bytes are inside the filled part of the buffer.
            let name = unsafe { slice::from_raw_parts(base.add(at + header), name_len) };
            let wide: Vec<u16> = name
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&c| u16::from_le_bytes(c))
                .collect();
            names.push(OsString::from_wide(&wide));
            if info.NextEntryOffset == 0 {
                break;
            }
            at += info.NextEntryOffset as usize;
        }
        names
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        if self.armed {
            let mut bytes = 0u32;
            // SAFETY: the read still writes to the buffer; wait for its end before it is freed.
            unsafe {
                CancelIoEx(self.dir.as_raw_handle(), &raw const *self.overlapped);
                GetOverlappedResult(
                    self.dir.as_raw_handle(),
                    &raw const *self.overlapped,
                    &raw mut bytes,
                    1,
                );
            }
        }
    }
}

/// A directory's files, and the directory itself through its parent. A handle on a directory
/// that is renamed or moved to the Recycle Bin follows it and reports nothing, so the folder-name
/// changes of the parent are read too. The folder can still be deleted (the handle shares delete).
pub struct DirWatch {
    files: Reader,
    /// The parent's read and the name of the watched directory in it. `None` for a root, or
    /// when the parent cannot be opened.
    parent: Option<(Reader, OsString)>,
}

// SAFETY: the raw pointers inside `OVERLAPPED` point at the event handle and nothing else;
// all of it is used by one thread at a time (it moves with the watch).
unsafe impl Send for DirWatch {}

impl DirWatch {
    /// Starts watching `dir`. Fails when it is not there.
    pub fn open(dir: &Path) -> io::Result<Self> {
        let files = Reader::open(
            dir,
            FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_LAST_WRITE | FILE_NOTIFY_CHANGE_SIZE,
        )?;
        let parent = dir
            .parent()
            .zip(dir.file_name())
            .and_then(|(parent, name)| {
                let reader = Reader::open(parent, FILE_NOTIFY_CHANGE_DIR_NAME).ok()?;
                Some((reader, name.to_owned()))
            });
        Ok(Self { files, parent })
    }

    /// Sleeps until something changes, `stop` is signalled or `timeout` passes (`None`: no timeout,
    /// the thread does not wake until one of the other two). Changes to other folders of the
    /// parent wake the thread for a moment and it sleeps on with the time that is left.
    pub fn wait(&mut self, stop: &Stop, timeout: Option<Duration>) -> Wake {
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            let parent_event = self.parent.as_ref().map(|(p, _)| p.event.as_raw_handle());
            let handles = [
                stop.0.as_raw_handle(),
                self.files.event.as_raw_handle(),
                parent_event.unwrap_or(ptr::null_mut()),
            ];
            let count = if parent_event.is_some() { 3 } else { 2 };
            let ms = deadline.map_or(INFINITE, |d| {
                millis(d.saturating_duration_since(Instant::now()))
            });
            // SAFETY: `count` live handles owned by `stop` and `self`.
            let woke = unsafe { WaitForMultipleObjects(count, handles.as_ptr(), 0, ms) };
            match woke {
                WAIT_OBJECT_0 => return Wake::Stop,
                x if x == WAIT_OBJECT_0 + 1 => {
                    return match self.files.collect() {
                        Ok(Some(names)) => Wake::Changed(names),
                        Ok(None) => Wake::Overflow,
                        Err(e) => Wake::Lost(e),
                    };
                }
                x if x == WAIT_OBJECT_0 + 2 && count == 3 => {
                    if let Some(lost) = self.parent_changed() {
                        return lost;
                    }
                }
                WAIT_TIMEOUT => return Wake::Timeout,
                _ => return Wake::Lost(io::Error::last_os_error()),
            }
        }
    }

    /// The parent saw folders change. Ours added, removed or renamed (or an overflow, which may
    /// hide it) is a lost watch: the handle may be on a folder that is no longer at this path.
    /// `None` when it was other folders only.
    fn parent_changed(&mut self) -> Option<Wake> {
        let (reader, ours) = self.parent.as_mut()?;
        match reader.collect() {
            Ok(Some(names)) => {
                let ours = ours.to_string_lossy();
                names
                    .iter()
                    .any(|n| n.to_string_lossy().eq_ignore_ascii_case(&ours))
                    .then(|| Wake::Lost(io::Error::other("the watched folder was replaced")))
            }
            Ok(None) => Some(Wake::Lost(io::Error::other("folder changes were lost"))),
            Err(e) => Some(Wake::Lost(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::scratch::scratch_dir;

    const SECOND: Option<Duration> = Some(Duration::from_secs(5));

    #[test]
    fn a_new_file_is_named_and_idle_times_out() {
        let dir = scratch_dir(&format!("oxi-dirwatch-a-{}", std::process::id()));
        let stop = Stop::new().unwrap();
        let mut watch = DirWatch::open(&dir).unwrap();
        assert!(matches!(
            watch.wait(&stop, Some(Duration::from_millis(20))),
            Wake::Timeout
        ));
        fs::write(dir.join("a.txt"), b"x").unwrap();
        let mut seen = Vec::new();
        while !seen.iter().any(|n| n == "a.txt") {
            match watch.wait(&stop, SECOND) {
                Wake::Changed(names) => seen.extend(names),
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn stop_wakes_a_wait_with_no_timeout() {
        let dir = scratch_dir(&format!("oxi-dirwatch-s-{}", std::process::id()));
        let stop = Stop::new().unwrap();
        let mut watch = DirWatch::open(&dir).unwrap();
        stop.signal();
        assert!(matches!(watch.wait(&stop, None), Wake::Stop));
        assert!(stop.wait(Duration::ZERO));
    }

    #[test]
    fn a_deleted_directory_is_reported_and_released() {
        let dir = scratch_dir(&format!("oxi-dirwatch-d-{}", std::process::id()));
        let stop = Stop::new().unwrap();
        let mut watch = DirWatch::open(&dir).unwrap();
        fs::remove_dir_all(&dir).unwrap();
        loop {
            match watch.wait(&stop, SECOND) {
                Wake::Changed(_) => {}
                Wake::Lost(_) => break,
                other => panic!("{other:?}"),
            }
        }
        drop(watch);
        fs::create_dir(&dir).unwrap();
    }

    // Explorer's "delete" is a move to the Recycle Bin: the handle follows the folder and says nothing.
    #[test]
    fn a_renamed_directory_is_lost_and_other_folders_are_not() {
        let dir = scratch_dir(&format!("oxi-dirwatch-r-{}", std::process::id()));
        let ours = dir.join("ours");
        fs::create_dir(&ours).unwrap();
        let stop = Stop::new().unwrap();
        let mut watch = DirWatch::open(&ours).unwrap();
        fs::create_dir(dir.join("other")).unwrap();
        assert!(
            matches!(
                watch.wait(&stop, Some(Duration::from_millis(100))),
                Wake::Timeout
            ),
            "a sibling folder is not ours"
        );
        fs::rename(&ours, dir.join("moved")).unwrap();
        assert!(matches!(watch.wait(&stop, SECOND), Wake::Lost(_)));
    }
    #[test]
    fn a_missing_directory_does_not_open() {
        let dir = scratch_dir(&format!("oxi-dirwatch-m-{}", std::process::id()));
        assert!(DirWatch::open(&dir.join("nope")).is_err());
    }

    #[test]
    fn timeouts_round_up_and_never_mean_infinite() {
        assert_eq!(millis(Duration::ZERO), 1);
        assert_eq!(millis(Duration::from_micros(1500)), 2);
        assert_eq!(millis(Duration::from_secs(u64::MAX / 2)), INFINITE - 1);
    }
}
