//! Lock-free single-producer single-consumer (SPSC) `i16` audio ring buffer.
//!
//! Used by the Android receiver to pass decoded PCM frames from the UDP thread
//! to the real-time Oboe/AAudio callback without locks or heap allocations.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicUsize, Ordering};

pub struct SpscRingBuffer {
    buf: Box<[UnsafeCell<i16>]>,
    mask: usize,
    head: AtomicUsize, // Consumer read cursor
    tail: AtomicUsize, // Producer write cursor
}

// SAFETY: Single producer updates `tail`, single consumer updates `head`,
// and atomic Acquire/Release orderings synchronize slot visibility.
unsafe impl Sync for SpscRingBuffer {}
unsafe impl Send for SpscRingBuffer {}

impl SpscRingBuffer {
    /// Allocate a ring buffer with at least `min_capacity` `i16` slots (rounded up to power of two).
    pub fn with_capacity(min_capacity: usize) -> Self {
        let cap = min_capacity.max(256).next_power_of_two();
        let mut vec = Vec::with_capacity(cap);
        for _ in 0..cap {
            vec.push(UnsafeCell::new(0));
        }
        Self {
            buf: vec.into_boxed_slice(),
            mask: cap - 1,
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
        }
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.buf.len()
    }

    /// Number of readable `i16` samples currently buffered.
    #[inline]
    pub fn len(&self) -> usize {
        let tail = self.tail.load(Ordering::Acquire);
        let head = self.head.load(Ordering::Acquire);
        tail.wrapping_sub(head)
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Discard all buffered samples (call from producer or when stream is paused).
    #[inline]
    pub fn clear(&self) {
        let tail = self.tail.load(Ordering::Acquire);
        self.head.store(tail, Ordering::Release);
    }

    /// Drop up to `count` oldest samples to prevent clock-drift latency buildup.
    #[inline]
    pub fn discard_oldest(&self, count: usize) {
        let head = self.head.load(Ordering::Acquire);
        let tail = self.tail.load(Ordering::Acquire);
        let avail = tail.wrapping_sub(head);
        let drop_n = count.min(avail);
        if drop_n > 0 {
            self.head.store(head.wrapping_add(drop_n), Ordering::Release);
        }
    }

    /// Push samples from the producer thread.
    /// If buffer is full, returns how many samples were written (excess dropped to prevent latency buildup).
    pub fn push_slice(&self, src: &[i16]) -> usize {
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        let free = self.capacity() - tail.wrapping_sub(head);
        let to_write = src.len().min(free);
        if to_write == 0 {
            return 0;
        }

        for (i, &sample) in src[..to_write].iter().enumerate() {
            let idx = (tail.wrapping_add(i)) & self.mask;
            // SAFETY: slot is owned exclusively by producer until `tail` advances.
            unsafe {
                *self.buf[idx].get() = sample;
            }
        }
        self.tail.store(tail.wrapping_add(to_write), Ordering::Release);
        to_write
    }

    /// Pop samples from the consumer (audio callback) thread.
    /// Returns number of samples actually read.
    pub fn pop_slice(&self, dst: &mut [i16]) -> usize {
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        let avail = tail.wrapping_sub(head);
        let to_read = dst.len().min(avail);
        if to_read == 0 {
            return 0;
        }

        for (i, out) in dst[..to_read].iter_mut().enumerate() {
            let idx = (head.wrapping_add(i)) & self.mask;
            // SAFETY: slot is readable exclusively by consumer until `head` advances.
            unsafe {
                *out = *self.buf[idx].get();
            }
        }
        self.head.store(head.wrapping_add(to_read), Ordering::Release);
        to_read
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_push_pop_wraparound() {
        let rb = SpscRingBuffer::with_capacity(256);
        assert_eq!(rb.capacity(), 256);

        let chunk: Vec<i16> = (0..180).collect();
        assert_eq!(rb.push_slice(&chunk), 180);
        assert_eq!(rb.len(), 180);

        let mut out = [0i16; 120];
        assert_eq!(rb.pop_slice(&mut out), 120);
        assert_eq!(&out[..], &chunk[..120]);
        assert_eq!(rb.len(), 60);

        // Wrap around capacity boundary
        assert_eq!(rb.push_slice(&chunk), 180);
        assert_eq!(rb.len(), 240);

        let mut rest = [0i16; 240];
        assert_eq!(rb.pop_slice(&mut rest), 240);
        assert_eq!(&rest[..60], &chunk[120..]);
        assert_eq!(&rest[60..], &chunk[..]);
        assert!(rb.is_empty());
    }
}
