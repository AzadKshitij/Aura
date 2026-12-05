//! A fixed-capacity mono sample ring between the capture callback and polling.

/// Mono sample ring with one writer (the audio callback) and one reader
/// (the UI polling thread), both serialized by the [`Mutex`](std::sync::Mutex)
/// that owns it.
///
/// The buffer is allocated once at construction. Pushing a sample never grows
/// it and draining never allocates: the reader copies into its own buffer in at
/// most two contiguous slices, because a ring's contents wrap at most once.
pub(crate) struct FrameRing {
    /// Sample storage, allocated once.
    buf: Vec<f32>,
    /// Index of the oldest stored sample.
    head: usize,
    /// Stored samples, always `<= buf.len()`.
    len: usize,
}

impl FrameRing {
    /// Allocate a ring holding `capacity` mono samples; at least one.
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            buf: vec![0.0; capacity.max(1)],
            head: 0,
            len: 0,
        }
    }

    /// Append one mono sample.
    ///
    /// Returns `false` when the ring is full and leaves it unchanged, so the
    /// caller can count the lost frame instead of overwriting audio that has
    /// not been polled yet. The capture side keeps the newest audio only while
    /// the reader keeps up, and a stalled reader cannot hide the loss.
    pub(crate) fn push(&mut self, sample: f32) -> bool {
        if self.len == self.buf.len() {
            return false;
        }
        let index = (self.head + self.len) % self.buf.len();
        self.buf[index] = sample;
        self.len += 1;
        true
    }

    /// Number of mono samples the ring can hold.
    #[cfg(test)]
    pub(crate) fn capacity(&self) -> usize {
        self.buf.len()
    }

    /// Copy up to `out.len()` stored samples into `out` and remove the copied
    /// ones from the ring, oldest first.
    ///
    /// With `out` at least as large as the ring this drains everything in one
    /// call and allocates nothing. A shorter `out` leaves the remainder in the
    /// ring for the next call rather than overwriting it. Returns the number of
    /// samples copied.
    pub(crate) fn drain_into(&mut self, out: &mut [f32]) -> usize {
        let total = self.len.min(out.len());
        if total == 0 {
            return 0;
        }

        let capacity = self.buf.len();
        let first = (capacity - self.head).min(total);
        out[..first].copy_from_slice(&self.buf[self.head..self.head + first]);

        let second = total - first;
        if second > 0 {
            out[first..total].copy_from_slice(&self.buf[..second]);
        }

        self.head = (self.head + total) % capacity;
        self.len -= total;
        total
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.len
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Collect a drain into a `Vec` so the wrap-around order is easy to assert.
    fn drain(ring: &mut FrameRing) -> Vec<f32> {
        let mut out = vec![0.0; ring.capacity()];
        let copied = ring.drain_into(&mut out);
        out.truncate(copied);
        out
    }

    #[test]
    fn drains_in_order_across_the_wrap() {
        let mut ring = FrameRing::new(4);
        for sample in [0.0, 1.0, 2.0] {
            assert!(ring.push(sample));
        }
        assert_eq!(drain(&mut ring), vec![0.0, 1.0, 2.0]);

        // The head now sits at index 3, so this run wraps: 3.0 is last in the
        // buffer and 4.0..=6.0 continue at the front.
        for sample in [3.0, 4.0, 5.0, 6.0] {
            assert!(ring.push(sample));
        }
        assert_eq!(drain(&mut ring), vec![3.0, 4.0, 5.0, 6.0]);
    }

    #[test]
    fn a_full_ring_keeps_its_audio_and_rejects_new_samples() {
        let mut ring = FrameRing::new(2);
        assert!(ring.push(0.5));
        assert!(ring.push(-0.5));
        assert!(!ring.push(9.0), "the third sample does not fit");
        assert_eq!(ring.len(), 2);
        assert_eq!(drain(&mut ring), vec![0.5, -0.5]);
    }

    #[test]
    fn an_empty_drain_returns_zero() {
        let mut ring = FrameRing::new(4);
        let mut out = [9.0; 4];
        assert_eq!(ring.drain_into(&mut out), 0);
        assert_eq!(ring.len(), 0);
        assert_eq!(out, [9.0; 4], "an empty ring writes nothing");
    }

    #[test]
    fn a_short_buffer_keeps_the_rest_for_the_next_drain() {
        let mut ring = FrameRing::new(4);
        for sample in [0.0, 1.0, 2.0, 3.0] {
            assert!(ring.push(sample));
        }

        let mut out = [0.0; 2];
        assert_eq!(ring.drain_into(&mut out), 2);
        assert_eq!(out, [0.0, 1.0]);
        assert_eq!(ring.len(), 2, "the rest waits for the next call");
        assert_eq!(drain(&mut ring), vec![2.0, 3.0]);
    }

    #[test]
    fn zero_capacity_still_holds_one_sample() {
        let mut ring = FrameRing::new(0);
        assert!(ring.push(0.25));
        assert!(!ring.push(0.5));
        assert_eq!(drain(&mut ring), vec![0.25]);
    }
}
