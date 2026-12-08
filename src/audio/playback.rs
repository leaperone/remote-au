use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use serde::Serialize;

use super::pcm::{
    fill_device_f32_from_session_i16, fill_device_i16_from_session_i16, PlaybackResampler,
};
use super::AudioFormat;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceDirection {
    Output,
    Input,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeviceInfo {
    pub index: usize,
    pub name: String,
    pub is_default: bool,
    pub direction: DeviceDirection,
}

pub fn list_devices() -> Vec<DeviceInfo> {
    list_output_devices()
}

pub fn list_output_devices() -> Vec<DeviceInfo> {
    let host = cpal::default_host();
    let default_name = host.default_output_device().and_then(|d| d.name().ok());
    let mut out = Vec::new();
    if let Ok(devices) = host.output_devices() {
        for (index, device) in devices.enumerate() {
            let name = device
                .name()
                .unwrap_or_else(|_| format!("device-{}", index));
            let is_default = default_name.as_deref() == Some(name.as_str());
            out.push(DeviceInfo {
                index,
                name,
                is_default,
                direction: DeviceDirection::Output,
            });
        }
    }
    out
}

#[derive(Clone, Copy)]
pub enum PlaybackBackend {
    Cpal,
    Null,
}

static CALLBACKS: AtomicU64 = AtomicU64::new(0);
static FRAMES: AtomicU64 = AtomicU64::new(0);
static NONZERO: AtomicU64 = AtomicU64::new(0);
static SILENT_RUN: AtomicU64 = AtomicU64::new(0);
static MAX_SILENT_RUN: AtomicU64 = AtomicU64::new(0);
static REOPENS: AtomicU64 = AtomicU64::new(0);
static STALLS: AtomicU64 = AtomicU64::new(0);
static STATE: Mutex<&'static str> = Mutex::new("closed");
static DEVICE: Mutex<String> = Mutex::new(String::new());

pub fn playback_state() -> &'static str {
    *STATE.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn note_playback_stall() {
    STALLS.fetch_add(1, Ordering::Relaxed);
}

pub fn note_playback_reopen() {
    REOPENS.fetch_add(1, Ordering::Relaxed);
}

pub fn playback_status() -> serde_json::Value {
    serde_json::json!({
        "state": playback_state(),
        "device": DEVICE.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        "callbacks": CALLBACKS.load(Ordering::Relaxed),
        "frames": FRAMES.load(Ordering::Relaxed),
        "nonzero_samples": NONZERO.load(Ordering::Relaxed),
        "silent_run_frames": SILENT_RUN.load(Ordering::Relaxed),
        "max_silent_run_frames": MAX_SILENT_RUN.load(Ordering::Relaxed),
        "reopens": REOPENS.load(Ordering::Relaxed),
        "stalls": STALLS.load(Ordering::Relaxed),
    })
}

fn counted_pull(pull: &Arc<dyn Fn(&mut [u8], usize) + Send + Sync>, raw: &mut [u8], frames: usize) {
    pull(raw, frames);
    CALLBACKS.fetch_add(1, Ordering::Relaxed);
    FRAMES.fetch_add(frames as u64, Ordering::Relaxed);
    let count = raw
        .chunks_exact(2)
        .filter(|s| s[0] != 0 || s[1] != 0)
        .count() as u64;
    if count > 0 {
        NONZERO.fetch_add(count, Ordering::Relaxed);
        SILENT_RUN.store(0, Ordering::Relaxed);
    } else if NONZERO.load(Ordering::Relaxed) > 0 {
        let run = SILENT_RUN.fetch_add(frames as u64, Ordering::Relaxed) + frames as u64;
        MAX_SILENT_RUN.fetch_max(run, Ordering::Relaxed);
    }
}

pub struct PlaybackHandle {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}
impl PlaybackHandle {
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.join.take() {
            let _ = h.join();
        }
    }
}
impl Drop for PlaybackHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn open_playback(
    format: AudioFormat,
    backend: PlaybackBackend,
    device_index: Option<usize>,
    pull: Arc<dyn Fn(&mut [u8], usize) + Send + Sync>,
) -> Result<PlaybackHandle, String> {
    if format.sample_rate != 48_000 || format.channels != 2 {
        return Err("audio backend requires 48000 Hz stereo".into());
    }

    let stop = Arc::new(AtomicBool::new(false));
    let stopping = stop.clone();
    let join = thread::Builder::new()
        .name("audio-playback".into())
        .spawn(move || {
            if matches!(backend, PlaybackBackend::Null) {
                *STATE.lock().unwrap_or_else(|e| e.into_inner()) = "null";
                let mut buffer = vec![0; format.expected_payload_bytes()];
                let period = Duration::from_secs_f64(
                    format.frame_samples as f64 / format.sample_rate as f64,
                );
                let mut deadline = std::time::Instant::now();
                while !stopping.load(Ordering::Relaxed) {
                    counted_pull(&pull, &mut buffer, format.frame_samples as usize);
                    deadline += period;
                    if let Some(wait) = deadline.checked_duration_since(std::time::Instant::now()) {
                        thread::sleep(wait);
                    } else {
                        deadline = std::time::Instant::now();
                    }
                }
            } else {
                let mut last_warning = std::time::Instant::now() - Duration::from_secs(31);
                let mut opened_once = false;
                while !stopping.load(Ordering::Relaxed) {
                    *STATE.lock().unwrap_or_else(|e| e.into_inner()) = "waiting_for_output";
                    let failed = Arc::new(AtomicBool::new(false));
                    match open_cpal_playback(format, device_index, pull.clone(), failed.clone()) {
                        Ok(stream) => {
                            if opened_once {
                                REOPENS.fetch_add(1, Ordering::Relaxed);
                            }
                            opened_once = true;
                            *STATE.lock().unwrap_or_else(|e| e.into_inner()) = "playing";
                            let opened_name =
                                DEVICE.lock().unwrap_or_else(|e| e.into_inner()).clone();
                            let mut last_check = std::time::Instant::now();
                            let mut missing_default_checks = 0u8;
                            while !stopping.load(Ordering::Relaxed)
                                && !failed.load(Ordering::Relaxed)
                            {
                                thread::sleep(Duration::from_millis(100));
                                if device_index.is_none()
                                    && last_check.elapsed() > Duration::from_secs(2)
                                {
                                    last_check = std::time::Instant::now();
                                    match cpal::default_host()
                                        .default_output_device()
                                        .and_then(|d| d.name().ok())
                                    {
                                        Some(name) if name != opened_name => {
                                            tracing::info!(
                                                from = %opened_name,
                                                to = %name,
                                                "default output device changed; reopening playback"
                                            );
                                            break;
                                        }
                                        Some(_) => {
                                            missing_default_checks = 0;
                                        }
                                        None => {
                                            missing_default_checks =
                                                missing_default_checks.saturating_add(1);
                                            if missing_default_checks >= 2 {
                                                tracing::warn!(
                                                    "default output device disappeared; reopening playback"
                                                );
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                            drop(stream);
                        }
                        Err(e) => {
                            if last_warning.elapsed() >= Duration::from_secs(30) {
                                tracing::warn!(
                                    "playback unavailable: {}; waiting for output device",
                                    e
                                );
                                last_warning = std::time::Instant::now();
                            }
                            for _ in 0..20 {
                                if stopping.load(Ordering::Relaxed) {
                                    break;
                                }
                                thread::sleep(Duration::from_millis(100));
                            }
                        }
                    }
                }
            }
            *STATE.lock().unwrap_or_else(|e| e.into_inner()) = "stopped";
        })
        .map_err(|e| e.to_string())?;
    Ok(PlaybackHandle {
        stop,
        join: Some(join),
    })
}

fn negotiate_output_config(
    device: &cpal::Device,
    format: AudioFormat,
) -> Result<(cpal::SampleFormat, cpal::StreamConfig), String> {
    let default_cfg = device.default_output_config().map_err(|e| e.to_string())?;
    let preferred_fmt = default_cfg.sample_format();
    let desired_rate = cpal::SampleRate(format.sample_rate);
    let desired_ch = format.channels as u16;

    if let Ok(ranges) = device.supported_output_configs() {
        let mut best_exact: Option<(cpal::SampleFormat, cpal::StreamConfig)> = None;
        let mut best_rate_any_ch: Option<(cpal::SampleFormat, cpal::StreamConfig)> = None;
        for range in ranges {
            let fmt = range.sample_format();
            if !matches!(fmt, cpal::SampleFormat::F32 | cpal::SampleFormat::I16) {
                continue;
            }
            if range.min_sample_rate() <= desired_rate && range.max_sample_rate() >= desired_rate {
                let cfg: cpal::StreamConfig = range.with_sample_rate(desired_rate).into();
                if cfg.channels == desired_ch {
                    if fmt == preferred_fmt || best_exact.is_none() {
                        best_exact = Some((fmt, cfg));
                    }
                } else if fmt == preferred_fmt || best_rate_any_ch.is_none() {
                    best_rate_any_ch = Some((fmt, cfg));
                }
            }
        }
        if let Some(exact) = best_exact {
            return Ok(exact);
        }
        if let Some(any_ch) = best_rate_any_ch {
            return Ok(any_ch);
        }
    }

    // Fallback: use the device's native default rate & channel layout (callback will resample).
    let fmt = default_cfg.sample_format();
    if !matches!(fmt, cpal::SampleFormat::F32 | cpal::SampleFormat::I16) {
        return Err(format!(
            "unsupported playback sample format {:?}; need I16 or F32",
            fmt
        ));
    }
    Ok((fmt, default_cfg.into()))
}

fn open_cpal_playback(
    format: AudioFormat,
    device_index: Option<usize>,
    pull: Arc<dyn Fn(&mut [u8], usize) + Send + Sync>,
    failed: Arc<AtomicBool>,
) -> Result<cpal::Stream, String> {
    let host = cpal::default_host();
    let device = match device_index {
        Some(i) => host
            .output_devices()
            .map_err(|e| e.to_string())?
            .nth(i)
            .ok_or_else(|| format!("output device index {} not found", i))?,
        None => host
            .default_output_device()
            .ok_or_else(|| "no default output device".to_string())?,
    };

    let dev_name = device.name().unwrap_or_default();
    *DEVICE.lock().unwrap_or_else(|e| e.into_inner()) = dev_name.clone();
    let (sample_format, stream_config) = negotiate_output_config(&device, format)?;
    let device_channels = stream_config.channels as usize;
    let device_rate = stream_config.sample_rate.0;
    let session_channels = format.channels as usize;
    let session_bpf = format.bytes_per_frame();
    let pull_cb = pull;

    tracing::info!(
        device = %dev_name,
        rate = device_rate,
        channels = device_channels,
        sample_format = ?sample_format,
        "opened playback stream"
    );

    let err_fn = move |e| {
        tracing::warn!("playback stream lost: {}", e);
        failed.store(true, Ordering::Relaxed);
    };

    let needs_resample = device_rate != format.sample_rate;
    let stream = match sample_format {
        cpal::SampleFormat::I16 => {
            if needs_resample {
                let mut resampler = PlaybackResampler::new(format.sample_rate, device_rate);
                device
                    .build_output_stream(
                        &stream_config,
                        move |data: &mut [i16], _| {
                            resampler.fill_i16(data, device_channels, &mut |raw, frames| {
                                counted_pull(&pull_cb, raw, frames);
                            });
                        },
                        err_fn,
                        None,
                    )
                    .map_err(|e| e.to_string())?
            } else {
                device
                    .build_output_stream(
                        &stream_config,
                        move |data: &mut [i16], _| {
                            for chunk in data.chunks_mut(device_channels * 2048) {
                                let frames = chunk.len() / device_channels;
                                let mut raw = [0u8; 8192];
                                let raw = &mut raw[..frames * session_bpf];
                                counted_pull(&pull_cb, raw, frames);
                                fill_device_i16_from_session_i16(
                                    chunk,
                                    raw,
                                    device_channels,
                                    session_channels,
                                );
                            }
                        },
                        err_fn,
                        None,
                    )
                    .map_err(|e| e.to_string())?
            }
        }
        cpal::SampleFormat::F32 => {
            if needs_resample {
                let mut resampler = PlaybackResampler::new(format.sample_rate, device_rate);
                device
                    .build_output_stream(
                        &stream_config,
                        move |data: &mut [f32], _| {
                            resampler.fill_f32(data, device_channels, &mut |raw, frames| {
                                counted_pull(&pull_cb, raw, frames);
                            });
                        },
                        err_fn,
                        None,
                    )
                    .map_err(|e| e.to_string())?
            } else {
                device
                    .build_output_stream(
                        &stream_config,
                        move |data: &mut [f32], _| {
                            for chunk in data.chunks_mut(device_channels * 2048) {
                                let frames = chunk.len() / device_channels;
                                let mut raw = [0u8; 8192];
                                let raw = &mut raw[..frames * session_bpf];
                                counted_pull(&pull_cb, raw, frames);
                                fill_device_f32_from_session_i16(
                                    chunk,
                                    raw,
                                    device_channels,
                                    session_channels,
                                );
                            }
                        },
                        err_fn,
                        None,
                    )
                    .map_err(|e| e.to_string())?
            }
        }
        other => {
            return Err(format!(
                "unsupported playback sample format {:?}; need I16 or F32",
                other
            ));
        }
    };

    stream.play().map_err(|e| e.to_string())?;
    Ok(stream)
}
