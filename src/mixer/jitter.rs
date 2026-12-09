use std::time::Instant;

pub const MAX_SLOTS: usize = 32;
const DRIFT_HYSTERESIS: u16 = 16;

#[derive(Debug)]
pub struct JitterBuffer {
    bytes_per_frame: usize,
    packet_frames: usize,
    packet_bytes: usize,
    target_packets: usize,
    /// Fixed-size ring storage (allocated once in `new`, zero alloc/free on hot path).
    seqs: [Option<u64>; MAX_SLOTS],
    arrived_at: [Instant; MAX_SLOTS],
    pcm: Vec<u8>,
    slot_count: usize,
    primed: bool,
    starved: bool,
    started: bool,
    play_seq: Option<u64>,
    play_off: usize,
    queued_ema: f64,
    primed_pulls: u16,
    frames_since_drift: usize,
    last_frame: [u8; 4],
    pub underruns: u64,
    pub starvations: u64,
    pub losses: u64,
    pub discarded: u64,
    pub arrived: u64,
    pub residence_us: u64,
    pub drift_adjustments: u64,
}

impl JitterBuffer {
    pub fn new(bytes_per_frame: usize, packet_frames: usize) -> Self {
        let bpf = bytes_per_frame.max(1);
        let frames = packet_frames.max(1);
        let packet_bytes = bpf * frames;
        let now = Instant::now();
        Self {
            bytes_per_frame: bpf,
            packet_frames: frames,
            packet_bytes,
            target_packets: 4,
            seqs: [None; MAX_SLOTS],
            arrived_at: [now; MAX_SLOTS],
            pcm: vec![0u8; MAX_SLOTS * packet_bytes],
            slot_count: 0,
            primed: false,
            starved: false,
            started: false,
            play_seq: None,
            play_off: 0,
            queued_ema: 0.0,
            primed_pulls: 0,
            frames_since_drift: 0,
            last_frame: [0u8; 4],
            underruns: 0,
            starvations: 0,
            losses: 0,
            discarded: 0,
            arrived: 0,
            residence_us: 0,
            drift_adjustments: 0,
        }
    }

    pub fn set_target_packets(&mut self, packets: usize) {
        let target = packets.clamp(1, MAX_SLOTS);
        if target == self.target_packets {
            return;
        }
        // Do NOT force `primed = false` when increasing target depth during active
        // playback: smooth 1-frame drift expansion grows the buffer without an audible
        // silence gap.
        self.target_packets = target;
        self.trim_latency();
    }

    pub fn set_target_ms(&mut self, ms: u32) {
        self.set_target_packets(((ms.clamp(20, 150) as usize + 4) / 5).clamp(4, 30));
    }

    pub fn target_ms(&self) -> u32 {
        (self.target_packets as u32) * 5
    }

    pub fn buffered_packets(&self) -> usize {
        self.slot_count
    }

    pub fn queued_frames(&self) -> usize {
        let Some(last) = self.max_seq() else {
            return 0;
        };
        let first = self.play_seq.or_else(|| self.min_seq()).unwrap_or(last);
        if last < first {
            return 0;
        }
        (last.saturating_sub(first).saturating_add(1) as usize * self.packet_frames)
            .saturating_sub(self.play_off)
    }

    fn slot_idx(seq: u64) -> usize {
        (seq as usize) % MAX_SLOTS
    }

    fn slot_pcm_mut(&mut self, idx: usize) -> &mut [u8] {
        let start = idx * self.packet_bytes;
        &mut self.pcm[start..start + self.packet_bytes]
    }

    fn clear_slots(&mut self) {
        self.seqs.fill(None);
        self.slot_count = 0;
    }

    fn min_seq(&self) -> Option<u64> {
        self.seqs.iter().flatten().copied().min()
    }

    fn max_seq(&self) -> Option<u64> {
        self.seqs.iter().flatten().copied().max()
    }

    fn has_seq_at_or_after(&self, seq: u64) -> bool {
        self.seqs.iter().flatten().any(|&s| s >= seq)
    }

    fn remove_seq(&mut self, seq: u64) -> bool {
        let idx = Self::slot_idx(seq);
        if self.seqs[idx] == Some(seq) {
            self.seqs[idx] = None;
            self.slot_count = self.slot_count.saturating_sub(1);
            true
        } else {
            false
        }
    }

    fn trim_latency(&mut self) {
        let Some(last) = self.max_seq() else {
            return;
        };
        let Some(play) = self.play_seq else { return };
        // Leave headroom (+6 packets = +30 ms) for normal burst phase & gentle drift
        // compensation before falling back to a hard skip.
        let ceiling = (self.target_packets + 6).min(MAX_SLOTS.saturating_sub(1));
        if last.saturating_sub(play) as usize > ceiling {
            let new_play = last.saturating_sub((self.target_packets as u64).saturating_sub(1));
            for slot in &mut self.seqs {
                if let Some(s) = *slot {
                    if s < new_play {
                        *slot = None;
                        self.slot_count = self.slot_count.saturating_sub(1);
                        self.discarded += 1;
                    }
                }
            }
            self.play_seq = Some(new_play);
            self.play_off = 0;
            self.primed_pulls = 0;
        }
    }

    pub fn push(&mut self, seq: u64, pcm: &[u8]) -> bool {
        if seq == 0 || pcm.len() != self.packet_bytes {
            return false;
        }
        if self.starved {
            self.clear_slots();
            self.play_seq = None;
            self.play_off = 0;
            self.primed = false;
            self.starved = false;
            self.started = false;
            self.primed_pulls = 0;
        }
        if let Some(play) = self.play_seq {
            if seq < play && self.started {
                self.discarded += 1;
                return false;
            }
            if seq > play.saturating_add((MAX_SLOTS * 2) as u64) {
                self.clear_slots();
                self.play_seq = None;
                self.play_off = 0;
                self.primed = false;
                self.primed_pulls = 0;
            }
        }

        let idx = Self::slot_idx(seq);
        let mut evicted_play = false;
        if let Some(existing) = self.seqs[idx] {
            if existing == seq {
                return false;
            }
            if existing > seq {
                self.discarded += 1;
                return false;
            }
            self.seqs[idx] = None;
            self.slot_count = self.slot_count.saturating_sub(1);
            self.discarded += 1;
            if self.play_seq.is_some_and(|play| play <= existing) {
                evicted_play = true;
            }
        }

        // Evict any slot older than MAX_SLOTS behind `seq` so wrap-around never leaves stale entries.
        let min_keep = seq.saturating_sub((MAX_SLOTS - 1) as u64);
        for slot in &mut self.seqs {
            if let Some(s) = *slot {
                if s < min_keep {
                    *slot = None;
                    self.slot_count = self.slot_count.saturating_sub(1);
                    self.discarded += 1;
                    if self.play_seq.is_some_and(|play| play <= s) {
                        evicted_play = true;
                    }
                }
            }
        }

        self.seqs[idx] = Some(seq);
        self.arrived_at[idx] = Instant::now();
        self.slot_pcm_mut(idx).copy_from_slice(pcm);
        self.slot_count += 1;
        self.arrived += 1;

        if evicted_play {
            self.play_seq = self.min_seq();
            self.play_off = 0;
        }
        if self.play_seq.is_none() || !self.started {
            self.play_seq = self.min_seq();
        }
        if !self.primed && self.queued_frames() >= self.target_packets * self.packet_frames {
            self.primed = true;
        }
        self.trim_latency();
        true
    }

    /// Missing packets are concealed; an empty source re-primes instead of advancing forever.
    pub fn pull(&mut self, dst: &mut [u8], frames: usize) -> usize {
        let bpf = self.bytes_per_frame;
        let frames = frames.min(dst.len() / bpf);
        dst[..frames * bpf].fill(0);
        if !self.primed || frames == 0 {
            return frames;
        }
        self.started = true;

        let can_drift = self.packet_frames >= 64 && bpf == 4 && frames >= 4;
        let mut drift_mode = 0i8; // -1 = compress (skip 1 frame), +1 = expand (insert 1 frame)
        if can_drift {
            let queued = self.queued_frames();
            if self.primed_pulls == 0 {
                self.queued_ema = queued as f64;
            } else {
                self.queued_ema += (queued as f64 - self.queued_ema) / 16.0;
            }
            self.primed_pulls = self.primed_pulls.saturating_add(1);
            self.frames_since_drift = self.frames_since_drift.saturating_add(frames);
            if self.primed_pulls >= DRIFT_HYSTERESIS
                && self.frames_since_drift >= self.packet_frames
            {
                let target_frames = self.target_packets * self.packet_frames;
                let low = target_frames as f64;
                let high = target_frames.saturating_add(self.packet_frames * 2) as f64;
                if self.queued_ema < low && queued > frames {
                    drift_mode = 1;
                    self.frames_since_drift = 0;
                } else if self.queued_ema > high && queued > frames + 1 {
                    drift_mode = -1;
                    self.frames_since_drift = 0;
                }
            }
        }

        match drift_mode {
            1 => {
                // Smoothly insert 1 interpolated frame (slow down ~0.2-0.4%) to grow buffer / match slower sender.
                let got = self.pull_raw(&mut dst[bpf..frames * bpf], frames - 1);
                if got > 0 {
                    let first = [dst[bpf], dst[bpf + 1], dst[bpf + 2], dst[bpf + 3]];
                    let mid = blend_stereo_i16(self.last_frame, first);
                    dst[..4].copy_from_slice(&mid);
                    let tail = (got) * bpf;
                    self.last_frame.copy_from_slice(&dst[tail..tail + 4]);
                    self.drift_adjustments += 1;
                }
            }
            -1 => {
                // Smoothly drop 1 frame with seam blending (speed up ~0.2-0.4%) to trim excess / match faster sender.
                let mut skipped = [0u8; 4];
                let s = self.pull_raw(&mut skipped, 1);
                let got = self.pull_raw(&mut dst[..frames * bpf], frames);
                if s == 1 && got > 0 {
                    let first = [dst[0], dst[1], dst[2], dst[3]];
                    let mid = blend_stereo_i16(skipped, first);
                    dst[..4].copy_from_slice(&mid);
                    let tail = (got - 1) * bpf;
                    self.last_frame.copy_from_slice(&dst[tail..tail + 4]);
                    self.drift_adjustments += 1;
                }
            }
            _ => {
                let got = self.pull_raw(&mut dst[..frames * bpf], frames);
                if can_drift && got > 0 {
                    let tail = (got - 1) * bpf;
                    self.last_frame.copy_from_slice(&dst[tail..tail + 4]);
                }
            }
        }
        frames
    }

    fn pull_raw(&mut self, dst: &mut [u8], frames: usize) -> usize {
        let bpf = self.bytes_per_frame;
        let mut done = 0;
        while done < frames {
            let Some(seq) = self.play_seq else { break };
            let off = self.play_off.min(self.packet_frames);
            let n = (self.packet_frames - off).min(frames - done);
            if n == 0 {
                self.play_seq = Some(seq.saturating_add(1));
                self.play_off = 0;
                continue;
            }
            let idx = Self::slot_idx(seq);
            if self.seqs[idx] == Some(seq) {
                let start = idx * self.packet_bytes + off * bpf;
                dst[done * bpf..(done + n) * bpf]
                    .copy_from_slice(&self.pcm[start..start + n * bpf]);
                self.residence_us = self.arrived_at[idx]
                    .elapsed()
                    .as_micros()
                    .min(u128::from(u64::MAX)) as u64;
            } else if !self.has_seq_at_or_after(seq) {
                self.underruns += (frames - done) as u64;
                self.starvations += 1;
                self.primed = false;
                self.starved = true;
                self.play_seq = None;
                self.play_off = 0;
                self.primed_pulls = 0;
                break;
            } else {
                self.underruns += n as u64;
            }
            done += n;
            self.play_off += n;
            if self.play_off >= self.packet_frames {
                if !self.remove_seq(seq) {
                    self.losses += 1;
                }
                self.play_seq = Some(seq.saturating_add(1));
                self.play_off = 0;
            }
        }
        done
    }
}

fn blend_stereo_i16(a: [u8; 4], b: [u8; 4]) -> [u8; 4] {
    let al = i32::from(i16::from_le_bytes([a[0], a[1]]));
    let ar = i32::from(i16::from_le_bytes([a[2], a[3]]));
    let bl = i32::from(i16::from_le_bytes([b[0], b[1]]));
    let br = i32::from(i16::from_le_bytes([b[2], b[3]]));
    let l = ((al + bl) / 2).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
    let r = ((ar + br) / 2).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
    let lb = l.to_le_bytes();
    let rb = r.to_le_bytes();
    [lb[0], lb[1], rb[0], rb[1]]
}
