//! Convert native PCM to interleaved i16 LE at a target rate/channel layout.

pub const TARGET_RATE: u32 = 48_000;

/// Linear resample mono `samples` from `in_rate` to `out_rate`, append to `out`.
fn resample_mono(samples: &[f32], in_rate: u32, out_rate: u32, out: &mut Vec<i16>) {
    if samples.is_empty() {
        return;
    }
    if in_rate == out_rate {
        for &s in samples {
            out.push(float_to_i16(s));
        }
        return;
    }
    let ratio = in_rate as f64 / out_rate as f64;
    let out_frames = ((samples.len() as f64) / ratio).floor() as usize;
    for i in 0..out_frames {
        let src = i as f64 * ratio;
        let idx = src.floor() as usize;
        let frac = (src - idx as f64) as f32;
        let a = samples.get(idx).copied().unwrap_or(0.0);
        let b = samples.get(idx + 1).copied().unwrap_or(a);
        out.push(float_to_i16(a + (b - a) * frac));
    }
}

fn float_to_i16(v: f32) -> i16 {
    let clamped = v.clamp(-1.0, 1.0);
    (clamped * 32767.0).round() as i16
}

fn downmix_to_stereo(frame: &[f32], channels: usize) -> [f32; 2] {
    match channels {
        0 => [0.0, 0.0],
        1 => [frame[0], frame[0]],
        _ => {
            let l = frame[0];
            let r = frame.get(1).copied().unwrap_or(frame[0]);
            [l, r]
        }
    }
}

/// Interleaved F32 frames → i16 LE stereo @ 48 kHz bytes appended to `out`.
pub fn append_f32_interleaved(out: &mut Vec<u8>, data: &[f32], in_channels: usize, in_rate: u32) {
    if in_channels == 0 || data.is_empty() {
        return;
    }
    let in_frames = data.len() / in_channels;
    if in_rate == TARGET_RATE {
        out.reserve(in_frames * 4);
        for f in 0..in_frames {
            let base = f * in_channels;
            let [l, r] = downmix_to_stereo(&data[base..base + in_channels], in_channels);
            out.extend_from_slice(&float_to_i16(l).to_le_bytes());
            out.extend_from_slice(&float_to_i16(r).to_le_bytes());
        }
        return;
    }
    let mut mono_l = Vec::with_capacity(in_frames);
    let mut mono_r = Vec::with_capacity(in_frames);
    for f in 0..in_frames {
        let base = f * in_channels;
        let frame = &data[base..base + in_channels];
        let [l, r] = downmix_to_stereo(frame, in_channels);
        mono_l.push(l);
        mono_r.push(r);
    }
    let mut li = Vec::new();
    let mut ri = Vec::new();
    resample_mono(&mono_l, in_rate, TARGET_RATE, &mut li);
    resample_mono(&mono_r, in_rate, TARGET_RATE, &mut ri);
    let frames = li.len().min(ri.len());
    out.reserve(frames * 4);
    for i in 0..frames {
        out.extend_from_slice(&li[i].to_le_bytes());
        out.extend_from_slice(&ri[i].to_le_bytes());
    }
}

/// Interleaved i16 frames → i16 LE stereo @ 48 kHz bytes appended to `out`.
pub fn append_i16_interleaved(out: &mut Vec<u8>, data: &[i16], in_channels: usize, in_rate: u32) {
    if in_channels == 0 || data.is_empty() {
        return;
    }
    if in_rate == TARGET_RATE {
        let in_frames = data.len() / in_channels;
        out.reserve(in_frames * 4);
        for f in 0..in_frames {
            let base = f * in_channels;
            let l = data[base];
            let r = if in_channels >= 2 { data[base + 1] } else { l };
            out.extend_from_slice(&l.to_le_bytes());
            out.extend_from_slice(&r.to_le_bytes());
        }
        return;
    }
    let mut floats = Vec::with_capacity(data.len());
    for &s in data {
        floats.push(s as f32 / 32768.0);
    }
    append_f32_interleaved(out, &floats, in_channels, in_rate);
}

/// Session i16 LE interleaved (`session_channels`) → device interleaved F32 output buffer.
pub fn fill_device_f32_from_session_i16(
    device_out: &mut [f32],
    session: &[u8],
    device_channels: usize,
    session_channels: usize,
) {
    let device_channels = device_channels.max(1);
    let device_frames = device_out.len() / device_channels;
    let session_bpf = session_channels.max(1) * 2;
    for f in 0..device_frames {
        let s_off = f * session_bpf;
        let (l, r) = if s_off + 1 < session.len() {
            let l = i16::from_le_bytes([session[s_off], session[s_off + 1]]);
            let r_off = s_off + 2;
            let r = if session_channels >= 2 && r_off + 1 < session.len() {
                i16::from_le_bytes([session[r_off], session[r_off + 1]])
            } else {
                l
            };
            (l as f32 / 32768.0, r as f32 / 32768.0)
        } else {
            (0.0, 0.0)
        };
        let base = f * device_channels;
        if device_channels == 1 {
            device_out[base] = (l + r) * 0.5;
        } else {
            for ch in 0..device_channels {
                let v = match ch {
                    0 => l,
                    1 => r,
                    _ => 0.0,
                };
                if base + ch < device_out.len() {
                    device_out[base + ch] = v;
                }
            }
        }
    }
}

/// Session i16 LE → device interleaved i16 output.
pub fn fill_device_i16_from_session_i16(
    device_out: &mut [i16],
    session: &[u8],
    device_channels: usize,
    session_channels: usize,
) {
    let device_channels = device_channels.max(1);
    let device_frames = device_out.len() / device_channels;
    let session_bpf = session_channels.max(1) * 2;
    for f in 0..device_frames {
        let s_off = f * session_bpf;
        let (l, r) = if s_off + 1 < session.len() {
            let l = i16::from_le_bytes([session[s_off], session[s_off + 1]]);
            let r_off = s_off + 2;
            let r = if session_channels >= 2 && r_off + 1 < session.len() {
                i16::from_le_bytes([session[r_off], session[r_off + 1]])
            } else {
                l
            };
            (l, r)
        } else {
            (0, 0)
        };
        let base = f * device_channels;
        if device_channels == 1 {
            device_out[base] = ((i32::from(l) + i32::from(r)) / 2) as i16;
        } else {
            for ch in 0..device_channels {
                let v = match ch {
                    0 => l,
                    1 => r,
                    _ => 0,
                };
                if base + ch < device_out.len() {
                    device_out[base + ch] = v;
                }
            }
        }
    }
}

/// Zero-allocation streaming linear resampler from 48 kHz stereo i16 session PCM
/// to an arbitrary device sample rate (e.g., 44.1 kHz USB DAC or 16/24 kHz Bluetooth HFP).
pub struct PlaybackResampler {
    step: f64,
    phase: f64,
    prev: [f32; 2],
    curr: [f32; 2],
    primed: bool,
    buf: [u8; 8192],
    pos: usize,
    len: usize,
}

impl PlaybackResampler {
    pub fn new(session_rate: u32, device_rate: u32) -> Self {
        Self {
            step: session_rate as f64 / device_rate.max(1) as f64,
            phase: 0.0,
            prev: [0.0, 0.0],
            curr: [0.0, 0.0],
            primed: false,
            buf: [0u8; 8192],
            pos: 0,
            len: 0,
        }
    }

    fn next_input_frame(&mut self, pull: &mut dyn FnMut(&mut [u8], usize)) -> [f32; 2] {
        if self.pos >= self.len {
            let pull_frames = 512;
            let bytes = pull_frames * 4;
            pull(&mut self.buf[..bytes], pull_frames);
            self.pos = 0;
            self.len = pull_frames;
        }
        let off = self.pos * 4;
        self.pos += 1;
        let l = i16::from_le_bytes([self.buf[off], self.buf[off + 1]]) as f32 / 32768.0;
        let r = i16::from_le_bytes([self.buf[off + 2], self.buf[off + 3]]) as f32 / 32768.0;
        [l, r]
    }

    pub fn fill_f32(
        &mut self,
        device_out: &mut [f32],
        device_channels: usize,
        pull: &mut dyn FnMut(&mut [u8], usize),
    ) {
        let ch = device_channels.max(1);
        let frames = device_out.len() / ch;
        if !self.primed {
            self.prev = self.next_input_frame(pull);
            self.curr = self.next_input_frame(pull);
            self.primed = true;
        }
        for f in 0..frames {
            while self.phase >= 1.0 {
                self.phase -= 1.0;
                self.prev = self.curr;
                self.curr = self.next_input_frame(pull);
            }
            let frac = self.phase as f32;
            let l = self.prev[0] + (self.curr[0] - self.prev[0]) * frac;
            let r = self.prev[1] + (self.curr[1] - self.prev[1]) * frac;
            let base = f * ch;
            if ch == 1 {
                device_out[base] = (l + r) * 0.5;
            } else {
                device_out[base] = l;
                device_out[base + 1] = r;
                for c in 2..ch {
                    device_out[base + c] = 0.0;
                }
            }
            self.phase += self.step;
        }
    }

    pub fn fill_i16(
        &mut self,
        device_out: &mut [i16],
        device_channels: usize,
        pull: &mut dyn FnMut(&mut [u8], usize),
    ) {
        let ch = device_channels.max(1);
        let frames = device_out.len() / ch;
        if !self.primed {
            self.prev = self.next_input_frame(pull);
            self.curr = self.next_input_frame(pull);
            self.primed = true;
        }
        for f in 0..frames {
            while self.phase >= 1.0 {
                self.phase -= 1.0;
                self.prev = self.curr;
                self.curr = self.next_input_frame(pull);
            }
            let frac = self.phase as f32;
            let l = self.prev[0] + (self.curr[0] - self.prev[0]) * frac;
            let r = self.prev[1] + (self.curr[1] - self.prev[1]) * frac;
            let base = f * ch;
            if ch == 1 {
                device_out[base] = float_to_i16((l + r) * 0.5);
            } else {
                device_out[base] = float_to_i16(l);
                device_out[base + 1] = float_to_i16(r);
                for c in 2..ch {
                    device_out[base + c] = 0;
                }
            }
            self.phase += self.step;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resample_identity() {
        let mut out = Vec::new();
        append_f32_interleaved(&mut out, &[0.5, -0.5], 2, TARGET_RATE);
        assert_eq!(out, vec![0, 64, 0, 192]);
    }

    #[test]
    fn playback_resampler_preserves_dc_and_mono_downmix() {
        let mut rs = PlaybackResampler::new(48_000, 44_100);
        let mut out = vec![0.0f32; 441 * 2];
        rs.fill_f32(&mut out, 2, &mut |raw, frames| {
            for f in 0..frames {
                raw[f * 4..f * 4 + 2].copy_from_slice(&16384i16.to_le_bytes());
                raw[f * 4 + 2..f * 4 + 4].copy_from_slice(&(-16384i16).to_le_bytes());
            }
        });
        for frame in out.chunks_exact(2) {
            assert!((frame[0] - 0.5).abs() < 1e-3, "L={}", frame[0]);
            assert!((frame[1] + 0.5).abs() < 1e-3, "R={}", frame[1]);
        }

        let mut mono_out = vec![0.0f32; 240];
        let mut rs_mono = PlaybackResampler::new(48_000, 24_000);
        rs_mono.fill_f32(&mut mono_out, 1, &mut |raw, frames| {
            for f in 0..frames {
                raw[f * 4..f * 4 + 2].copy_from_slice(&16384i16.to_le_bytes());
                raw[f * 4 + 2..f * 4 + 4].copy_from_slice(&16384i16.to_le_bytes());
            }
        });
        assert!(mono_out.iter().all(|&s| (s - 0.5).abs() < 1e-3));
    }
}
