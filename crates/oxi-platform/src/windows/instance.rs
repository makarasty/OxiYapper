//! One process at a time in a role: a named mutex Windows frees when its holder ends, a crash
//! included.

use std::io;
use std::marker::PhantomData;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::time::Duration;

use interprocess::os::windows::security_descriptor::AsSecurityDescriptor;
use windows_sys::Win32::Foundation::{WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};

use super::wide;

/// Holds the role until dropped. Not `Send`: Windows lets only the thread that took a mutex
/// release it.
#[derive(Debug)]
pub struct Instance {
    mutex: OwnedHandle,
    _this_thread: PhantomData<*const ()>,
}

impl Instance {
    /// Takes role `role` of the daemon behind pipe `pipe`, waiting up to `wait` for a holder to
    /// end; `None` when it did not. The pipe's name keeps users and test daemons apart.
    pub fn acquire(pipe: &str, role: &str, wait: Duration) -> io::Result<Option<Self>> {
        // `Local\`: this desktop session only, since a window in another one cannot be raised here.
        let name = wide(format!(
            r"Local\{}-{role}",
            pipe.trim_start_matches(r"\\.\pipe\")
        ));
        // As on the pipe: without it a normal process could not open the mutex of an elevated one.
        let sd = super::pipe::owner_only()?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(0),
            lpSecurityDescriptor: sd.as_sd().cast_mut().cast(),
            bInheritHandle: 0,
        };
        // SAFETY: `attributes`, the descriptor in it and the NUL-terminated `name` outlive the call.
        let raw = unsafe { CreateMutexW(&raw const attributes, 0, name.as_ptr()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CreateMutexW succeeded, so we own the handle.
        let mutex = unsafe { OwnedHandle::from_raw_handle(raw) };
        // `u32::MAX` would wait for ever.
        let ms = u32::try_from(wait.as_millis()).unwrap_or(u32::MAX - 1);
        // SAFETY: `mutex` is open.
        match unsafe { WaitForSingleObject(mutex.as_raw_handle(), ms) } {
            // Abandoned: the holder ended without a release, and the mutex is ours all the same.
            WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Some(Self {
                mutex,
                _this_thread: PhantomData,
            })),
            WAIT_TIMEOUT => Ok(None),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        // SAFETY: this thread took the mutex in `acquire` (the type is not `Send`).
        unsafe { ReleaseMutex(self.mutex.as_raw_handle()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What another thread gets for `pipe`, since a mutex never refuses the thread that has it.
    fn other_gets(pipe: &str) -> bool {
        std::thread::scope(|s| {
            s.spawn(|| {
                Instance::acquire(pipe, "test", Duration::ZERO)
                    .unwrap()
                    .is_some()
            })
            .join()
            .unwrap()
        })
    }

    #[test]
    fn instance_has_one_holder_per_pipe_name() {
        let pipe = format!(r"\\.\pipe\OxiYapper-instance-{}", std::process::id());
        let held = Instance::acquire(&pipe, "test", Duration::ZERO).unwrap();
        assert!(held.is_some());
        assert!(!other_gets(&pipe));
        assert!(
            other_gets(&format!("{pipe}-suffix")),
            "a test daemon's own name"
        );
        drop(held);
        assert!(other_gets(&pipe));
    }

    #[test]
    fn instance_passes_on_when_its_holder_ends_without_a_release() {
        let pipe = format!(r"\\.\pipe\OxiYapper-abandoned-{}", std::process::id());
        std::thread::scope(|s| {
            s.spawn(|| std::mem::forget(Instance::acquire(&pipe, "test", Duration::ZERO)));
        });
        assert!(other_gets(&pipe));
    }
}
