//! Endpoint mute tracking for loopback capture.
//!
//! WASAPI loopback already reflects the endpoint volume slider when Windows applies it in
//! software, but a mute implemented by the device (common for HDMI and USB outputs) happens
//! after the loopback tap. Without this gate a muted PC keeps playing on the receiver.

/// 5 ms at 48 kHz: short enough to feel immediate, long enough to avoid a click.
const RAMP_FRAMES: f32 = 240.0;

/// Fades captured audio out and in as the endpoint mute state changes.
#[derive(Debug)]
pub struct MuteGate {
    gain: f32,
}

impl MuteGate {
    /// Starts at the current state, so opening a muted endpoint never leaks a burst of audio.
    pub fn new(muted: bool) -> Self {
        Self {
            gain: if muted { 0.0 } else { 1.0 },
        }
    }

    pub fn apply(&mut self, samples: &mut [f32], channels: usize, muted: bool) {
        let target = if muted { 0.0 } else { 1.0 };
        if self.gain == target {
            if muted {
                samples.fill(0.0);
            }
            return;
        }
        let step = if muted { -1.0 } else { 1.0 } / RAMP_FRAMES;
        for frame in samples.chunks_mut(channels.max(1)) {
            self.gain = (self.gain + step).clamp(0.0, 1.0);
            for sample in frame {
                *sample *= self.gain;
            }
        }
    }
}

#[cfg(windows)]
pub use endpoint::EndpointMute;

#[cfg(windows)]
mod endpoint {
    use windows::core::HSTRING;
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    use windows::Win32::Media::Audio::{IMMDeviceEnumerator, MMDeviceEnumerator};
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};

    /// Reads the mute switch of one render endpoint. The calling thread must have initialized COM.
    pub struct EndpointMute(IAudioEndpointVolume);

    impl EndpointMute {
        pub fn open(endpoint_id: &str) -> Result<Self, String> {
            // COM owns every returned interface; the wrappers release them on drop.
            unsafe {
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                        .map_err(|e| e.to_string())?;
                let device = enumerator
                    .GetDevice(&HSTRING::from(endpoint_id))
                    .map_err(|e| e.to_string())?;
                device
                    .Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)
                    .map(Self)
                    .map_err(|e| e.to_string())
            }
        }

        pub fn is_muted(&self) -> Result<bool, String> {
            unsafe { self.0.GetMute() }
                .map(|muted| muted.as_bool())
                .map_err(|e| e.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unmuted_audio_is_untouched() {
        let mut gate = MuteGate::new(false);
        let mut samples = vec![0.5f32; 960];
        gate.apply(&mut samples, 2, false);
        assert!(samples.iter().all(|s| *s == 0.5));
    }

    #[test]
    fn opening_a_muted_endpoint_is_silent_from_the_first_frame() {
        let mut gate = MuteGate::new(true);
        let mut samples = vec![0.5f32; 960];
        gate.apply(&mut samples, 2, true);
        assert!(samples.iter().all(|s| *s == 0.0));
    }

    #[test]
    fn mute_and_unmute_ramp_without_a_step_and_settle() {
        let mut gate = MuteGate::new(false);
        for muted in [true, false] {
            // Two short blocks: the ramp must continue across capture callbacks.
            let mut samples = vec![1.0f32; 200 * 2];
            samples.extend(vec![1.0f32; 200 * 2]);
            let (a, b) = samples.split_at_mut(400);
            gate.apply(a, 2, muted);
            gate.apply(b, 2, muted);
            for pair in samples.chunks_exact(2).collect::<Vec<_>>().windows(2) {
                assert!((pair[0][0] - pair[1][0]).abs() < 0.01);
            }
            assert!(samples.chunks_exact(2).all(|f| f[0] == f[1]));
            let settled = if muted { 0.0 } else { 1.0 };
            assert_eq!(samples[798], settled);
        }
    }
}
