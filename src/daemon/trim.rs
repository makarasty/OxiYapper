//! Idle memory (ROADMAP R7.1, SPEC round 7): a few seconds after the daemon's last activity (start-up,
//! the end of a dictation, a closed settings window, a model unload) its own pages (heaps, stacks,
//! written image pages) go back to the OS, which is what Task Manager's "Memory" column shows. No timer runs while idle: the thread
//! blocks on a channel until something calls [`soon`].

use std::sync::OnceLock;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::Duration;

use oxi_core::machine::{Phase, PhaseCell};

/// How long the daemon must stay quiet before its pages are trimmed. A trim makes the next key-down
/// fault its data pages back (2026-12-10: hook callback +40 us, mic open +0 to 4 ms), so it stays
/// out of the tail of a dictation (clipboard restore, history write, overlay hide) and of a person
/// who dictates twice in a row.
const QUIET: Duration = Duration::from_secs(5);

static POKE: OnceLock<Sender<()>> = OnceLock::new();

/// Starts the trim thread. A second call does nothing.
pub fn spawn(phase: PhaseCell) -> std::io::Result<()> {
    let (tx, rx) = mpsc::channel();
    if POKE.set(tx).is_err() {
        return Ok(());
    }
    thread::Builder::new().name("trim".into()).spawn(move || {
        run(&rx, QUIET, || {
            // A recording or a job that began in the meantime owns its pages; its end pokes again.
            if phase.load() == Phase::Idle {
                oxi_platform::trim_private_pages();
            }
        });
    })?;
    Ok(())
}

/// Asks for a trim once the daemon has been quiet for [`QUIET`]; every call restarts the wait.
/// Does nothing before [`spawn`] (tests).
pub fn soon() {
    if let Some(tx) = POKE.get() {
        let _ = tx.send(());
    }
}

fn run(rx: &Receiver<()>, quiet: Duration, trim: impl Fn()) {
    while rx.recv().is_ok() {
        loop {
            match rx.recv_timeout(quiet) {
                Ok(()) => {}
                Err(RecvTimeoutError::Timeout) => {
                    trim();
                    break;
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, mpsc};

    use super::*;

    const QUIET_TEST: Duration = Duration::from_millis(150);
    const LONG: Duration = Duration::from_secs(5);

    fn start() -> (Sender<()>, Receiver<()>, Arc<AtomicUsize>) {
        let (tx, rx) = mpsc::channel();
        let (done_tx, done) = mpsc::channel();
        let count = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&count);
        thread::spawn(move || {
            run(&rx, QUIET_TEST, || {
                seen.fetch_add(1, Ordering::SeqCst);
                let _ = done_tx.send(());
            });
        });
        (tx, done, count)
    }

    #[test]
    fn nothing_is_trimmed_without_a_poke() {
        let (_tx, done, count) = start();
        assert!(done.recv_timeout(QUIET_TEST * 3).is_err());
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn pokes_inside_the_quiet_time_give_one_trim_after_the_last() {
        let (tx, done, count) = start();
        let first = std::time::Instant::now();
        for _ in 0..4 {
            tx.send(()).unwrap();
            thread::sleep(QUIET_TEST / 3);
        }
        done.recv_timeout(LONG).unwrap();
        // The wait restarted at the last poke, so the trim is later than one quiet time after the first.
        assert!(first.elapsed() > QUIET_TEST + QUIET_TEST / 3);
        assert!(done.recv_timeout(QUIET_TEST * 3).is_err());
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_poke_after_a_trim_asks_for_the_next_one() {
        let (tx, done, count) = start();
        tx.send(()).unwrap();
        done.recv_timeout(LONG).unwrap();
        tx.send(()).unwrap();
        done.recv_timeout(LONG).unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn the_thread_ends_with_its_sender() {
        let (tx, rx) = mpsc::channel();
        let ended = thread::spawn(move || run(&rx, QUIET_TEST, || {}));
        drop(tx);
        ended.join().unwrap();
    }
}
