use std::collections::VecDeque;

/// Bounded, frame-aligned byte queue; drops oldest whole frames when over capacity.
pub struct ByteRing {
    deque: VecDeque<u8>,
    capacity: usize,
    frame_align: usize,
}

impl ByteRing {
    pub fn with_capacity(capacity: usize) -> Self {
        let frame_align = 4; // stereo i16 (2 ch * 2 bytes)
        let aligned_cap = (capacity / frame_align) * frame_align;
        Self {
            deque: VecDeque::with_capacity(aligned_cap),
            capacity: aligned_cap,
            frame_align,
        }
    }

    pub fn len(&self) -> usize {
        self.deque.len()
    }

    #[allow(dead_code)] // Used on Windows loopback device-switch recovery and unit tests.
    pub fn clear(&mut self) {
        self.deque.clear();
    }

    pub fn push(&mut self, data: &[u8]) {
        if self.capacity == 0 || data.is_empty() {
            return;
        }
        let usable = (data.len() / self.frame_align) * self.frame_align;
        if usable == 0 {
            return;
        }
        let data = &data[..usable];
        if data.len() >= self.capacity {
            self.deque.clear();
            let start = data.len() - self.capacity;
            self.deque.extend(&data[start..]);
            return;
        }
        let overflow = (self.deque.len() + data.len()).saturating_sub(self.capacity);
        if overflow > 0 {
            let drop_bytes = overflow.div_ceil(self.frame_align) * self.frame_align;
            let drop_bytes = drop_bytes.min(self.deque.len());
            self.deque.drain(..drop_bytes);
        }
        self.deque.extend(data);
    }

    /// Drop oldest whole frames so the buffered backlog does not exceed `target_bytes`.
    pub fn trim_to(&mut self, target_bytes: usize) {
        let target = (target_bytes / self.frame_align) * self.frame_align;
        if self.deque.len() > target {
            let excess = self.deque.len() - target;
            let drop_bytes = (excess / self.frame_align) * self.frame_align;
            self.deque.drain(..drop_bytes);
        }
    }

    pub fn pop_into(&mut self, out: &mut [u8]) -> usize {
        let n = out.len().min(self.deque.len());
        if n == 0 {
            return 0;
        }
        let (a, b) = self.deque.as_slices();
        let first = n.min(a.len());
        out[..first].copy_from_slice(&a[..first]);
        if first < n {
            out[first..n].copy_from_slice(&b[..n - first]);
        }
        self.deque.drain(..n);
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_ring_preserves_frame_alignment_and_trims_oldest() {
        let mut ring = ByteRing::with_capacity(16);
        let frames: Vec<u8> = (1u8..=24).collect();
        ring.push(&frames[..12]);
        assert_eq!(ring.len(), 12);
        ring.push(&frames[12..24]);
        // Capacity 16 keeps the newest 16 bytes (bytes 9..=24).
        assert_eq!(ring.len(), 16);
        ring.trim_to(8);
        // Keeps newest 8 bytes (bytes 17..=24).
        assert_eq!(ring.len(), 8);
        let mut out = [0u8; 8];
        assert_eq!(ring.pop_into(&mut out), 8);
        assert_eq!(&out, &frames[16..24]);
        ring.push(&frames[..8]);
        ring.clear();
        assert_eq!(ring.len(), 0);
    }
}
