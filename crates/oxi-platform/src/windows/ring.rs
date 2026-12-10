//! A fixed single-producer single-consumer queue for the keyboard hook's events (R7.1). The hook
//! callback runs inside a `WH_KEYBOARD_LL` timeout, so it must not allocate: an `mpsc` send takes a
//! new block from the heap every 31 events, and that block's page may have been trimmed from the
//! working set and paged out. Here every slot exists from the start and [`Ring::slots_span`] and
//! [`Ring::state_span`] give the pages to pin ([`super::pin`]). `rtrb` was the first choice, but it
//! exposes no address to pin.

use std::cell::UnsafeCell;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Room for a burst of key events nobody has taken yet; a key press makes at most a few.
pub const CAPACITY: usize = 256;

pub struct Ring<T> {
    /// Next slot to read; only the consumer stores it.
    head: AtomicUsize,
    /// Next slot to write; only the producer stores it.
    tail: AtomicUsize,
    dropped: AtomicU64,
    slots: Box<[UnsafeCell<MaybeUninit<T>>]>,
}

// SAFETY: one producer writes a slot before it publishes `tail` with Release and one consumer reads
// it after loading `tail` with Acquire, so no slot is touched by both at once; a value moves from the
// producer's thread to the consumer's, hence `T: Send`.
unsafe impl<T: Send> Sync for Ring<T> {}

impl<T> Ring<T> {
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            dropped: AtomicU64::new(0),
            slots: (0..capacity)
                .map(|_| UnsafeCell::new(MaybeUninit::uninit()))
                .collect(),
        }
    }

    /// Stores `value` for the consumer. Full: the value is dropped, counted, and `false` returned.
    /// Producer side only; never allocates.
    pub fn push(&self, value: T) -> bool {
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        if tail.wrapping_sub(head) == self.slots.len() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        // SAFETY: this slot is free (the consumer has read up to `head`) and only the producer
        // writes at `tail`.
        unsafe { (*self.slots[tail % self.slots.len()].get()).write(value) };
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        true
    }

    /// The oldest value, if any. Consumer side only.
    pub fn pop(&self) -> Option<T> {
        let head = self.head.load(Ordering::Relaxed);
        if head == self.tail.load(Ordering::Acquire) {
            return None;
        }
        // SAFETY: the producer published this slot with Release before `tail` moved past it, and
        // only the consumer reads at `head`.
        let value = unsafe { (*self.slots[head % self.slots.len()].get()).assume_init_read() };
        self.head.store(head.wrapping_add(1), Ordering::Release);
        Some(value)
    }

    /// Values refused because the ring was full.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Address and byte length of the two counters, for page pinning.
    pub fn state_span(&self) -> (usize, usize) {
        (std::ptr::from_ref(self) as usize, size_of::<Self>())
    }

    /// Address and byte length of the slots, for page pinning.
    pub fn slots_span(&self) -> (usize, usize) {
        (self.slots.as_ptr() as usize, size_of_val(&*self.slots))
    }
}

impl<T> Drop for Ring<T> {
    fn drop(&mut self) {
        while self.pop().is_some() {}
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::thread;

    use super::*;

    #[test]
    fn values_come_out_in_the_order_they_went_in() {
        let ring = Ring::new(8);
        for i in 0..5 {
            assert!(ring.push(i));
        }
        assert_eq!(
            (0..5).filter_map(|_| ring.pop()).collect::<Vec<_>>(),
            [0, 1, 2, 3, 4]
        );
        assert_eq!(ring.pop(), None);
    }

    #[test]
    fn a_full_ring_refuses_and_counts_then_takes_again_after_a_pop() {
        let ring = Ring::new(4);
        assert!((0..4).all(|i| ring.push(i)));
        assert!(!ring.push(4));
        assert!(!ring.push(5));
        assert_eq!(ring.dropped(), 2);
        assert_eq!(ring.pop(), Some(0));
        assert!(ring.push(6));
        assert_eq!(
            (0..4).filter_map(|_| ring.pop()).collect::<Vec<_>>(),
            [1, 2, 3, 6]
        );
    }

    #[test]
    fn a_burst_from_another_thread_arrives_whole_and_in_order() {
        const N: u64 = 100_000;
        let ring = Arc::new(Ring::new(CAPACITY));
        let producer = {
            let ring = Arc::clone(&ring);
            thread::spawn(move || {
                for i in 0..N {
                    while !ring.push(i) {
                        thread::yield_now();
                    }
                }
            })
        };
        let mut next = 0;
        while next < N {
            if let Some(v) = ring.pop() {
                assert_eq!(v, next);
                next += 1;
            }
        }
        producer.join().unwrap();
        assert_eq!(ring.pop(), None);
    }

    #[test]
    fn what_was_never_taken_is_dropped_with_the_ring() {
        let token = Arc::new(());
        let ring = Ring::new(4);
        assert!(ring.push(Arc::clone(&token)));
        assert!(ring.push(Arc::clone(&token)));
        assert_eq!(Arc::strong_count(&token), 3);
        drop(ring);
        assert_eq!(Arc::strong_count(&token), 1);
    }
}
