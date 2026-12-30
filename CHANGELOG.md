# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this
project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Fixed

- Windows loopback now follows the output's mute, including hardware mute on HDMI outputs.
  Run `follow-mute off` to keep streaming while muted.
- Mixer realtime path: lock-free steady-state pull, preallocated jitter slots, and
  callback heartbeat even when a lock miss would previously drop a full CoreAudio
  period (~10.7 ms silence).
- Long-run clock drift: smooth playout compensation with hysteresis, no forced
  re-prime when raising buffer target, and less aggressive receive-buffer shrink.
- Playback supervisor: reopen only while truly playing, with backoff and
  non-blocking stop; cpal output prefers a supported 48 kHz config and resamples
  when the device rate differs.
- Windows loopback: faster default-device recovery, frame-aligned capture ring,
  fewer hot-path allocations, and non-blocking handling of sender UDP recv errors.
- Steady-state probe traffic no longer forces an 8 Mbps burst every 30 seconds
  when already on PCM with a healthy link.

### Added

- `tests/longrun_perf.rs` for clock-drift simulation and mixer contention stress.
- Minimal `AGENTS.md` / Cursor baseline ignores for local development.

## [0.4.0] - 2026-10-24

### Added

- Rust rewrite of the LAN audio daemon (macOS receiver / Windows sender).
- Resident discovery and pairing workflow for multi-sender aggregation.
- Adaptive bitrate and receive-buffer tuning from link quality signals.
- Autostart helpers and reconnect behavior when senders go offline.
- `remote-au --version`, `remote-au devices --json`, leveled stderr diagnostics,
  and device selection by index.

### Changed

- Diagnostics use stderr; interactive status and JSON remain on stdout.
- Release builds embed the Cargo package version in the CLI.
- Native Rust release archives replace the Go/npm tag publishing workflow.
  The project remains licensed under AGPL-3.0-or-later.

### Verified (manual)

- Windows system audio capture through to Mac hardware playback on a user-tested
  setup (2026-10-24).

### Not verified in this release

- Windows login-triggered scheduled-task autostart and reboot recovery paths were
  not re-tested for v0.4.0.

[0.4.0]: https://github.com/leaperone/remote-au/releases/tag/v0.4.0
