//! A fixed single-producer single-consumer queue for the keyboard hook's events (R7.1). The hook
//! callback runs inside a `WH_KEYBOARD_LL` timeout, so it must not allocate: an `mpsc` send takes a
//! new block from the heap every 31 events, and that block's page may have been trimmed from the
//! working set and paged out. Here every slot exists from the start and [`Producer::state_span`]
//! and [`Producer::slots_span`] give the pages to pin ([`super::pin`]). `rtrb` was the first
//! choice, but it exposes no address to pin. The two ends are separate, not `Clone` types taking
//! `&mut self`, so one producer and one consumer is a rule of the types.

use std::cell::UnsafeCell;
use std::mem::MaybeUninit;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Room for a burst of key events nobody has taken yet; a key press makes at most a few.
pub const CAPACITY: usize = 256;

struct Shared<T> {
    /// Next slot to read; only the consumer stores it.
    head: AtomicUsize,
    /// Next slot to write; only the producer stores it.
    tail: AtomicUsize,
    dropped: AtomicU64,
    slots: Box<[UnsafeCell<MaybeUninit<T>>]>,
}

// SAFETY: the producer writes a slot before it publishes `tail` with Release and the consumer reads
// it after loading `tail` with Acquire, so no slot is touched by both at once; a value moves from
// one thread to the other, hence `T: Send`.
unsafe impl<T: Send> Sync for Shared<T> {}

impl<T> Drop for Shared<T> {
    fn drop(&mut self) {
        let (mut head, tail) = (*self.head.get_mut(), *self.tail.get_mut());
        while head != tail {
            let slot = self.slots[head % self.slots.len()].get_mut();
            // SAFETY: every slot from `head` up to `tail` was written and not read.
            unsafe { slot.assume_init_drop() };
            head = head.wrapping_add(1);
        }
    }
}

/// The writing end; at most one exists.
pub struct Producer<T>(Arc<Shared<T>>);
/// The reading end; at most one exists.
pub struct Consumer<T>(Arc<Shared<T>>);

/// A ring of `capacity` slots and its two ends.
#[must_use]
pub fn ring<T>(capacity: usize) -> (Producer<T>, Consumer<T>) {
    let shared = Arc::new(Shared {
        head: AtomicUsize::new(0),
        tail: AtomicUsize::new(0),
        dropped: AtomicU64::new(0),
        slots: (0..capacity)
            .map(|_| UnsafeCell::new(MaybeUninit::uninit()))
            .collect(),
    });
    (Producer(Arc::clone(&shared)), Consumer(shared))
}

impl<T> Producer<T> {
    /// Stores `value` for the consumer. Full: the value is dropped, counted, and `false` returned.
    /// Never allocates.
    pub fn push(&mut self, value: T) -> bool {
        let s = &*self.0;
        let tail = s.tail.load(Ordering::Relaxed);
        let head = s.head.load(Ordering::Acquire);
        if tail.wrapping_sub(head) == s.slots.len() {
            s.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        // SAFETY: this slot is free (the consumer has read up to `head`) and `&mut self` makes this
        // the only writer at `tail`.
        unsafe { (*s.slots[tail % s.slots.len()].get()).write(value) };
        s.tail.store(tail.wrapping_add(1), Ordering::Release);
        true
    }

    /// Address and byte length of the counters, for page pinning.
    #[must_use]
    pub fn state_span(&self) -> (usize, usize) {
        (Arc::as_ptr(&self.0) as usize, size_of::<Shared<T>>())
    }

    /// Address and byte length of the slots, for page pinning.
    #[must_use]
    pub fn slots_span(&self) -> (usize, usize) {
        (self.0.slots.as_ptr() as usize, size_of_val(&*self.0.slots))
    }
}

impl<T> Consumer<T> {
    /// The oldest value, if any.
    pub fn pop(&mut self) -> Option<T> {
        let s = &*self.0;
        let head = s.head.load(Ordering::Relaxed);
        if head == s.tail.load(Ordering::Acquire) {
            return None;
        }
        // SAFETY: the producer published this slot with Release before `tail` moved past it, and
        // `&mut self` makes this the only reader at `head`.
        let value = unsafe { (*s.slots[head % s.slots.len()].get()).assume_init_read() };
        s.head.store(head.wrapping_add(1), Ordering::Release);
        Some(value)
    }

    /// Values the producer had to refuse because the ring was full.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.0.dropped.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;

    fn take<T>(rx: &mut Consumer<T>, n: usize) -> Vec<T> {
        (0..n).filter_map(|_| rx.pop()).collect()
    }

    #[test]
    fn values_come_out_in_the_order_they_went_in() {
        let (mut tx, mut rx) = ring(8);
        for i in 0..5 {
            assert!(tx.push(i));
        }
        assert_eq!(take(&mut rx, 5), [0, 1, 2, 3, 4]);
        assert_eq!(rx.pop(), None);
    }

    #[test]
    fn a_full_ring_refuses_and_counts_then_takes_again_after_a_pop() {
        let (mut tx, mut rx) = ring(4);
        assert!((0..4).all(|i| tx.push(i)));
        assert!(!tx.push(4));
        assert!(!tx.push(5));
        assert_eq!(rx.dropped(), 2);
        assert_eq!(rx.pop(), Some(0));
        assert!(tx.push(6));
        assert_eq!(take(&mut rx, 4), [1, 2, 3, 6]);
    }

    #[test]
    fn a_burst_from_another_thread_arrives_whole_and_in_order() {
        const N: u64 = 100_000;
        let (mut tx, mut rx) = ring(CAPACITY);
        let producer = thread::spawn(move || {
            for i in 0..N {
                while !tx.push(i) {
                    thread::yield_now();
                }
            }
        });
        let mut next = 0;
        while next < N {
            if let Some(v) = rx.pop() {
                assert_eq!(v, next);
                next += 1;
            }
        }
        producer.join().unwrap();
        assert_eq!(rx.pop(), None);
    }

    #[test]
    fn what_was_never_taken_is_dropped_with_the_ring() {
        let token = Arc::new(());
        let (mut tx, rx) = ring(4);
        assert!(tx.push(Arc::clone(&token)));
        assert!(tx.push(Arc::clone(&token)));
        assert_eq!(Arc::strong_count(&token), 3);
        drop(tx);
        drop(rx);
        assert_eq!(Arc::strong_count(&token), 1);
    }
}
