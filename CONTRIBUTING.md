# Contributing

Thanks for working on remote-au. The active code is the Rust daemon in `src/`. The Go code in
`cmd/` and `internal/` is a legacy version that speaks a different protocol; it only takes
critical fixes.

## Build and check

You need stable Rust 1.85 or newer. On Windows, use the MSVC toolchain with the Visual Studio
C++ build tools. Run these before opening a pull request:

```sh
cargo fmt --check
cargo test --locked
python3 -m unittest discover -s tools -p "test_*.py"
```

On Windows, run cargo from PowerShell. In Git Bash, Git's own `link.exe` can hide the MSVC
linker.

## Layout

| Path | Contents |
|---|---|
| `src/audio` | Capture (WASAPI, cpal), playback, resampling |
| `src/mixer` | Jitter buffer and realtime mixing |
| `src/protocol`, `src/crypto` | Wire format, codecs, key derivation, replay protection |
| `src/transport`, `src/daemon` | Link adaptation, sender and receiver loops |
| `src/discovery`, `src/control` | LAN discovery and the localhost control interface |
| `scripts/` | Per-user installers and release packaging |

## Pull requests

- Keep changes focused and describe the user-visible behavior.
- Add tests for protocol, discovery, transport, mixer and CLI changes.
- Audio callbacks must not block, allocate or log.
- Keep stdout machine-readable; diagnostics go to stderr.
- CI has no audio hardware. State which real devices you tested, and what you did not test.
- Update `CHANGELOG.md` under **Unreleased**.
- Do not add dependencies without a clear need.

## License

By contributing, you agree that your contributions are licensed under AGPL-3.0-or-later, the
same license as the project.
