//! A file mapped read-only into memory: its pages are the file's own (shared with the system's
//! cache, never private commit) and only the parts read are ever loaded. Used for the overlay
//! font, which is 0.9 MB of which a label touches a few pages.

use std::fs::File;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::{ptr, slice};

use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_READ, MapViewOfFile, PAGE_READONLY, UnmapViewOfFile,
};

/// The bytes of a file while this value lives. The file cannot be written or deleted meanwhile.
pub struct Mapped {
    view: *const u8,
    len: usize,
}

// SAFETY: the view is read-only memory that nothing else in this process writes.
unsafe impl Send for Mapped {}
// SAFETY: as above; shared reads only.
unsafe impl Sync for Mapped {}

impl Mapped {
    /// Maps `path`; an empty file or one that cannot be mapped is an error.
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = usize::try_from(file.metadata()?.len()).map_err(io::Error::other)?;
        // SAFETY: a live file handle, read-only, no name and no security attributes.
        let mapping = unsafe {
            CreateFileMappingW(
                file.as_raw_handle(),
                ptr::null(),
                PAGE_READONLY,
                0,
                0,
                ptr::null(),
            )
        };
        if mapping.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a new handle nothing else owns; the view below keeps the mapping alive, so
        // this and `file` can close at the end of the function.
        let mapping = unsafe { OwnedHandle::from_raw_handle(mapping) };
        // SAFETY: the whole file, read-only.
        let view = unsafe { MapViewOfFile(mapping.as_raw_handle(), FILE_MAP_READ, 0, 0, 0) };
        if view.Value.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            view: view.Value.cast(),
            len,
        })
    }

    /// The bytes for the rest of the process: the view is never unmapped.
    pub fn leak(self) -> &'static [u8] {
        let me = std::mem::ManuallyDrop::new(self);
        // SAFETY: `view` maps `len` bytes and stays mapped, as `drop` will not run.
        unsafe { slice::from_raw_parts(me.view, me.len) }
    }
}

impl std::ops::Deref for Mapped {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: `view` maps `len` readable bytes until `drop`.
        unsafe { slice::from_raw_parts(self.view, self.len) }
    }
}

impl Drop for Mapped {
    fn drop(&mut self) {
        // SAFETY: the base address `MapViewOfFile` returned, unmapped once.
        unsafe {
            UnmapViewOfFile(
                windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.view.cast_mut().cast(),
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch::scratch_dir;

    #[test]
    fn maps_a_file_and_lets_it_go() {
        let dir = scratch_dir(&format!("oxi-mapped-{}", std::process::id()));
        let path = dir.join("f.bin");
        std::fs::write(&path, b"abcdef").unwrap();
        let mapped = Mapped::open(&path).unwrap();
        assert_eq!(&*mapped, b"abcdef");
        drop(mapped);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn an_empty_or_missing_file_is_an_error() {
        let dir = scratch_dir(&format!("oxi-mapped-e-{}", std::process::id()));
        std::fs::write(dir.join("empty"), b"").unwrap();
        assert!(Mapped::open(&dir.join("empty")).is_err());
        assert!(Mapped::open(&dir.join("none")).is_err());
    }
}
