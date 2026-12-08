mod jitter;

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub use jitter::{JitterBuffer, MAX_SLOTS};

use crate::protocol::{AudioFormat, MAX_STREAMS};

/// Power-of-two capacity for lock-free SPSC packet handoff per stream (64 * 5 ms = 320 ms).
const INGRESS_CAP: usize = 64;
const INGRESS_MASK: usize = INGRESS_CAP - 1;

struct IngressSlot {
    seq: u64,
    pcm: Vec<u8>,
}

/// Bounded lock-free single-producer / single-consumer ring buffer.
///
/// Safety invariant:
/// - `push` is called exclusively while holding `Mixer::control`.
/// - `drain_into` is called exclusively while holding `Mixer::audio`.
/// - `head` and `tail` Acquire/Release pairs guarantee disjoint slot ownership.
struct PacketIngress {
    slots: Box<[UnsafeCell<IngressSlot>]>,
    packet_bytes: usize,
    head: AtomicUsize,
    tail: AtomicUsize,
}

// SAFETY: Concurrent access is restricted to one producer (`push`, serialized by `control`)
// and one consumer (`drain_into`, serialized by `audio`) operating on disjoint ring indices.
unsafe impl Send for PacketIngress {}
unsafe impl Sync for PacketIngress {}

impl PacketIngress {
    fn new(packet_bytes: usize) -> Self {
        let mut slots = Vec::with_capacity(INGRESS_CAP);
        for _ in 0..INGRESS_CAP {
            slots.push(UnsafeCell::new(IngressSlot {
                seq: 0,
                pcm: vec![0u8; packet_bytes],
            }));
        }
        Self {
            slots: slots.into_boxed_slice(),
            packet_bytes,
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
        }
    }

    fn push(&self, seq: u64, pcm: &[u8]) -> bool {
        if seq == 0 || pcm.len() != self.packet_bytes {
            return false;
        }
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        if tail.wrapping_sub(head) >= INGRESS_CAP {
            return false;
        }
        let idx = tail & INGRESS_MASK;
        // SAFETY: `tail - head < INGRESS_CAP`, so consumer cannot read `idx` until `tail` advances.
        unsafe {
            let slot = &mut *self.slots[idx].get();
            slot.seq = seq;
            slot.pcm.copy_from_slice(pcm);
        }
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        true
    }

    fn drain_into(&self, buffer: &mut JitterBuffer) {
        let mut head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        while head != tail {
            let idx = head & INGRESS_MASK;
            // SAFETY: `head != tail` with Acquire ensures producer finished writing `idx`.
            unsafe {
                let slot = &*self.slots[idx].get();
                buffer.push(slot.seq, &slot.pcm);
            }
            head = head.wrapping_add(1);
            self.head.store(head, Ordering::Release);
        }
    }

    fn len(&self) -> usize {
        let tail = self.tail.load(Ordering::Acquire);
        let head = self.head.load(Ordering::Acquire);
        tail.wrapping_sub(head).min(INGRESS_CAP)
    }
}

struct StreamShared {
    active: AtomicBool,
    gain_bits: AtomicU32,
    target_packets: AtomicUsize,
    last_seen_us: AtomicU64,
    ingress: PacketIngress,
    // Stats published atomically by the audio consumer (`pull`).
    arrived: AtomicU64,
    losses: AtomicU64,
    underruns: AtomicU64,
    starvations: AtomicU64,
    buffered_packets: AtomicUsize,
    queued_frames: AtomicUsize,
    residence_us: AtomicU64,
    drift_adjustments: AtomicU64,
}

struct ControlStream {
    id: String,
    name: String,
    shared: Arc<StreamShared>,
}

struct ControlState {
    streams: Vec<ControlStream>,
    default_target_packets: usize,
}

struct AudioStream {
    shared: Arc<StreamShared>,
    buffer: JitterBuffer,
}

struct AudioState {
    streams: Vec<AudioStream>,
    scratch: Vec<f32>,
    frame_buf: Vec<u8>,
}

#[derive(Clone)]
pub struct StreamStat {
    pub id: String,
    pub name: String,
    pub packets: u64,
    pub lost: u64,
    pub underruns: u64,
    pub starvations: u64,
    pub buffer_ms: u32,
    pub buffered_packets: usize,
    pub queued_ms: f64,
    pub residence_us: u64,
    pub drift_adjustments: u64,
}

pub struct Mixer {
    format: AudioFormat,
    packet_bytes: usize,
    origin: Instant,
    master_gain_bits: AtomicU32,
    control: Mutex<ControlState>,
    pending_add: Mutex<Vec<Arc<StreamShared>>>,
    has_pending_add: AtomicBool,
    /// Exclusively locked by `pull()`. No network, timer, or control path ever locks `audio`.
    audio: Mutex<AudioState>,
    callbacks: AtomicU64,
    last_callback_ms: AtomicU64,
    lock_misses: AtomicU64,
}

impl Mixer {
    pub fn new(format: AudioFormat) -> Self {
        let packet_frames = usize::from(format.frame_samples.max(1));
        let bpf = format.bytes_per_frame().max(1);
        let default_target_packets = if packet_frames >= 240 { 4 } else { 1 };
        Self {
            format,
            packet_bytes: bpf * packet_frames,
            origin: Instant::now(),
            master_gain_bits: AtomicU32::new(1.0f32.to_bits()),
            control: Mutex::new(ControlState {
                streams: Vec::new(),
                default_target_packets,
            }),
            pending_add: Mutex::new(Vec::new()),
            has_pending_add: AtomicBool::new(false),
            audio: Mutex::new(AudioState {
                streams: Vec::new(),
                scratch: vec![0.0; 4096 * usize::from(format.channels)],
                frame_buf: vec![0; 4096 * bpf],
            }),
            callbacks: AtomicU64::new(0),
            last_callback_ms: AtomicU64::new(0),
            lock_misses: AtomicU64::new(0),
        }
    }

    fn now_us(&self) -> u64 {
        self.origin.elapsed().as_micros() as u64
    }

    pub fn set_master_gain(&self, gain: f32) {
        if !gain.is_finite() {
            return;
        }
        let gain = gain.clamp(0.0, 2.0);
        self.master_gain_bits
            .store(gain.to_bits(), Ordering::Relaxed);
    }

    pub fn master_gain(&self) -> f32 {
        f32::from_bits(self.master_gain_bits.load(Ordering::Relaxed))
    }

    pub fn ensure_stream(
        &self,
        id: impl Into<String>,
        name: impl Into<String>,
    ) -> Result<(), String> {
        let id = id.into();
        let name = name.into();
        let mut control = self
            .control
            .lock()
            .map_err(|_| "mixer lock poisoned".to_string())?;
        let now_us = self.now_us();
        if let Some(stream) = control.streams.iter_mut().find(|s| s.id == id) {
            stream.name = name;
            stream.shared.last_seen_us.store(now_us, Ordering::Relaxed);
            return Ok(());
        }
        if control.streams.len() >= MAX_STREAMS {
            return Err("max streams reached".into());
        }
        let shared = Arc::new(StreamShared {
            active: AtomicBool::new(true),
            gain_bits: AtomicU32::new(1.0f32.to_bits()),
            target_packets: AtomicUsize::new(control.default_target_packets),
            last_seen_us: AtomicU64::new(now_us),
            ingress: PacketIngress::new(self.packet_bytes),
            arrived: AtomicU64::new(0),
            losses: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            starvations: AtomicU64::new(0),
            buffered_packets: AtomicUsize::new(0),
            queued_frames: AtomicUsize::new(0),
            residence_us: AtomicU64::new(0),
            drift_adjustments: AtomicU64::new(0),
        });
        control.streams.push(ControlStream {
            id,
            name,
            shared: Arc::clone(&shared),
        });
        if let Ok(mut pending) = self.pending_add.lock() {
            pending.push(shared);
            self.has_pending_add.store(true, Ordering::Release);
        }
        Ok(())
    }

    pub fn remove_stream(&self, id: &str) {
        let Ok(mut control) = self.control.lock() else {
            return;
        };
        let mut removed = false;
        control.streams.retain(|s| {
            if s.id == id {
                s.shared.active.store(false, Ordering::Release);
                removed = true;
                false
            } else {
                true
            }
        });
        if removed && self.has_pending_add.load(Ordering::Acquire) {
            if let Ok(mut pending) = self.pending_add.lock() {
                pending.retain(|s| s.active.load(Ordering::Relaxed));
                if pending.is_empty() {
                    self.has_pending_add.store(false, Ordering::Release);
                }
            }
        }
    }

    pub fn touch(&self, id: &str) {
        if let Ok(control) = self.control.lock() {
            if let Some(stream) = control.streams.iter().find(|s| s.id == id) {
                stream
                    .shared
                    .last_seen_us
                    .store(self.now_us(), Ordering::Relaxed);
            }
        }
    }

    pub fn stream_ids(&self) -> Vec<String> {
        self.control
            .lock()
            .map(|control| control.streams.iter().map(|s| s.id.clone()).collect())
            .unwrap_or_default()
    }

    pub fn set_stream_gain(&self, id: &str, gain: f32) -> bool {
        if !gain.is_finite() {
            return false;
        }
        let gain = gain.clamp(0.0, 2.0);
        let Ok(control) = self.control.lock() else {
            return false;
        };
        if let Some(stream) = control.streams.iter().find(|s| s.id == id) {
            stream
                .shared
                .gain_bits
                .store(gain.to_bits(), Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    pub fn set_stream_target_ms(&self, id: &str, ms: u32) -> bool {
        let target = ((ms.clamp(20, 150) as usize + 4) / 5).clamp(4, 30);
        let Ok(control) = self.control.lock() else {
            return false;
        };
        if let Some(stream) = control.streams.iter().find(|s| s.id == id) {
            stream
                .shared
                .target_packets
                .store(target, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    pub fn set_target_packets(&self, packets: usize) {
        let clamped = packets.clamp(1, MAX_SLOTS);
        if let Ok(mut control) = self.control.lock() {
            control.default_target_packets = clamped;
            for stream in &control.streams {
                stream
                    .shared
                    .target_packets
                    .store(clamped, Ordering::Relaxed);
            }
        }
    }

    pub fn push_packet(&self, id: &str, seq: u64, pcm: &[u8]) -> bool {
        if seq == 0 || pcm.len() != self.packet_bytes {
            return false;
        }
        let Ok(control) = self.control.lock() else {
            return false;
        };
        let Some(stream) = control.streams.iter().find(|s| s.id == id) else {
            return false;
        };
        stream
            .shared
            .last_seen_us
            .store(self.now_us(), Ordering::Relaxed);
        stream.shared.ingress.push(seq, pcm)
    }

    pub fn expire_idle(&self, max_idle: Duration, now: Instant) -> Vec<String> {
        let Ok(mut control) = self.control.lock() else {
            return Vec::new();
        };
        let now_us = now.saturating_duration_since(self.origin).as_micros() as u64;
        let max_idle_us = max_idle.as_micros() as u64;
        let mut removed = Vec::new();
        control.streams.retain(|s| {
            let last_us = s.shared.last_seen_us.load(Ordering::Relaxed);
            let keep = now_us.saturating_sub(last_us) < max_idle_us;
            if !keep {
                s.shared.active.store(false, Ordering::Release);
                removed.push(s.id.clone());
            }
            keep
        });
        if !removed.is_empty() && self.has_pending_add.load(Ordering::Acquire) {
            if let Ok(mut pending) = self.pending_add.lock() {
                pending.retain(|s| s.active.load(Ordering::Relaxed));
                if pending.is_empty() {
                    self.has_pending_add.store(false, Ordering::Release);
                }
            }
        }
        removed
    }

    pub fn stream_starvations(&self, id: &str) -> u64 {
        let Ok(control) = self.control.lock() else {
            return 0;
        };
        control
            .streams
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.shared.starvations.load(Ordering::Relaxed))
            .unwrap_or(0)
    }

    pub fn stats(&self) -> Vec<StreamStat> {
        let Ok(control) = self.control.lock() else {
            return Vec::new();
        };
        let packet_frames = usize::from(self.format.frame_samples.max(1));
        control
            .streams
            .iter()
            .map(|s| {
                let sh = &s.shared;
                let ingress_len = sh.ingress.len();
                let buffered_packets = sh.buffered_packets.load(Ordering::Relaxed) + ingress_len;
                let queued_frames =
                    sh.queued_frames.load(Ordering::Relaxed) + ingress_len * packet_frames;
                StreamStat {
                    id: s.id.clone(),
                    name: s.name.clone(),
                    packets: sh.arrived.load(Ordering::Relaxed),
                    lost: sh.losses.load(Ordering::Relaxed),
                    underruns: sh.underruns.load(Ordering::Relaxed),
                    starvations: sh.starvations.load(Ordering::Relaxed),
                    buffer_ms: (sh.target_packets.load(Ordering::Relaxed) as u32) * 5,
                    buffered_packets,
                    queued_ms: queued_frames as f64 * 1000.0 / self.format.sample_rate as f64,
                    residence_us: sh.residence_us.load(Ordering::Relaxed),
                    drift_adjustments: sh.drift_adjustments.load(Ordering::Relaxed),
                }
            })
            .collect()
    }

    pub fn callbacks(&self) -> u64 {
        self.callbacks.load(Ordering::Relaxed)
    }

    pub fn last_callback_ms(&self) -> u64 {
        self.last_callback_ms.load(Ordering::Relaxed)
    }

    pub fn lock_misses(&self) -> u64 {
        self.lock_misses.load(Ordering::Relaxed)
    }

    pub fn pull(&self, out: &mut [u8], frame_count: usize) {
        let bpf = self.format.bytes_per_frame();
        let channels = usize::from(self.format.channels);
        if bpf == 0 || channels == 0 || frame_count == 0 || out.len() < bpf {
            return;
        }
        let asked = frame_count.min(out.len() / bpf);
        out[..asked * bpf].fill(0);
        let frames = asked.min(4096);

        // Always record callback activity before touching any lock so playback stall
        // supervision accurately distinguishes a live audio callback from a stalled device.
        self.callbacks.fetch_add(1, Ordering::Relaxed);
        self.last_callback_ms.store(mono_ms(), Ordering::Relaxed);

        let Ok(mut audio) = self.audio.try_lock() else {
            self.lock_misses.fetch_add(1, Ordering::Relaxed);
            return;
        };

        if self.has_pending_add.load(Ordering::Acquire) {
            if let Ok(mut pending) = self.pending_add.try_lock() {
                let packet_frames = usize::from(self.format.frame_samples.max(1));
                for shared in pending.drain(..) {
                    if !shared.active.load(Ordering::Acquire) {
                        continue;
                    }
                    let mut buffer = JitterBuffer::new(bpf, packet_frames);
                    buffer.set_target_packets(shared.target_packets.load(Ordering::Relaxed));
                    audio.streams.push(AudioStream { shared, buffer });
                }
                self.has_pending_add.store(false, Ordering::Release);
            }
        }

        audio
            .streams
            .retain(|s| s.shared.active.load(Ordering::Acquire));

        let samples = frames * channels;
        let nbytes = frames * bpf;
        let AudioState {
            streams,
            scratch,
            frame_buf,
        } = &mut *audio;
        if scratch.len() < samples {
            scratch.resize(samples, 0.0);
        }
        scratch[..samples].fill(0.0);
        if frame_buf.len() < nbytes {
            frame_buf.resize(nbytes, 0);
        }

        let master = self.master_gain();
        for stream in streams.iter_mut() {
            let sh = &stream.shared;
            stream
                .buffer
                .set_target_packets(sh.target_packets.load(Ordering::Relaxed));
            sh.ingress.drain_into(&mut stream.buffer);

            let got = stream.buffer.pull(&mut frame_buf[..nbytes], frames);
            sh.arrived.store(stream.buffer.arrived, Ordering::Relaxed);
            sh.losses.store(stream.buffer.losses, Ordering::Relaxed);
            sh.underruns
                .store(stream.buffer.underruns, Ordering::Relaxed);
            sh.starvations
                .store(stream.buffer.starvations, Ordering::Relaxed);
            sh.buffered_packets
                .store(stream.buffer.buffered_packets(), Ordering::Relaxed);
            sh.queued_frames
                .store(stream.buffer.queued_frames(), Ordering::Relaxed);
            sh.residence_us
                .store(stream.buffer.residence_us, Ordering::Relaxed);
            sh.drift_adjustments
                .store(stream.buffer.drift_adjustments, Ordering::Relaxed);

            if got == 0 {
                continue;
            }
            let gain = f32::from_bits(sh.gain_bits.load(Ordering::Relaxed));
            for frame in 0..got.min(frames) {
                for ch in 0..channels {
                    let byte = (frame * channels + ch) * 2;
                    if byte + 1 >= frame_buf.len() {
                        break;
                    }
                    let sample = i16::from_le_bytes([frame_buf[byte], frame_buf[byte + 1]]);
                    scratch[frame * channels + ch] += (sample as f32 / 32768.0) * gain;
                }
            }
        }

        let out_samples = frames * channels;
        for i in 0..out_samples {
            if i * 2 + 1 >= out.len() {
                break;
            }
            let mixed = (scratch[i] * master).clamp(-1.0, 1.0);
            let sample = (mixed * 32767.0) as i16;
            out[i * 2..i * 2 + 2].copy_from_slice(&sample.to_le_bytes());
        }
    }
}

pub fn mono_ms() -> u64 {
    static ORIGIN: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    ORIGIN.get_or_init(Instant::now).elapsed().as_millis() as u64
}
