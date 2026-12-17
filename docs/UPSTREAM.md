# Upstream code

## autoframe -> engine/
- Source: https://github.com/ah-/autoframe
- Pinned commit: `0f6b6c90825643172d367330733f0c36cea1f3a8` (release 1.0.1).
- License: MIT OR Apache-2.0, (c) 2026 Andreas Heider. `engine/LICENSE-MIT` and `engine/LICENSE-APACHE` are kept; our changes are under the same dual license.
- The nested `.git` is removed and `engine/` is part of this repository. To compare with upstream:
  `git clone https://github.com/ah-/autoframe /tmp/af && git -C /tmp/af checkout 0f6b6c9 && diff -ru /tmp/af/src engine/src`.
- `engine/README.md` and `engine/docs/design.md` are the upstream autoframe documents, unchanged.

## libfacedetection (YuNet) -> engine/third_party/libfacedetection/
- Source: https://github.com/ShiqiYu/libfacedetection (a submodule in autoframe).
- Pinned commit: `acf7b254121927e7dced30e233a2e03119f28ea2` (v3.0-37).
- License: 3-clause BSD, (c) 2015-2019 Shiqi Yu. `LICENSE` is kept.
- Only `src/` (what `build.rs` compiles), `LICENSE`, `README.md` and `ChangeLog` are kept. Examples, highway, mobile ports, the thesis PDF and images are removed (35 MB -> 0.5 MB). The model code is unchanged.

## Changes to autoframe
- Package and binary renamed to `facelight` (0.1.0); PipeWire node `facelight`, description "Facelight Camera"; `publish = false`.
- Removed `.github/`, `.copr/`, RPM `packaging/`, `autoframe.service` and `.gitmodules`. Our packaging lives in `packaging/`.
- `src/main.rs` rewritten on top of upstream: settings come from `config.rs`; output is `--sink pipewire` (default) or `v4l2`; on-demand camera opening for the v4l2loopback sink; face-metered hardware ROI exposure; no resampling when the frame is not cropped; `--verbose` telemetry; `--reset-roi`; camera discovery skips our own v4l2loopback device.
- New modules: `ae_roi.rs` (face-metered exposure ROI), `sink_v4l2.rs` (v4l2loopback output, YUYV packing), `v4l2sys.rs` (minimal V4L2 FFI with struct size checks), `config.rs` (flags and `config.toml`), `telemetry.rs`.
- Unchanged: `camera.rs`, `convert.rs`, `detector.rs`, `framer.rs`, `pod.rs`, `relight.rs`, `sim.rs`, `yunet.rs`, `csrc/`, `build.rs`, `tests/framing.rs` and the examples (only `use autoframe::` became `use facelight::`).
- Different defaults from upstream: auto-framing ("Center Stage") is off (`max_zoom = 1`, capture 1280x720 instead of 1920x1080); relight strength 0.35 instead of 1.0.
- Added dependencies: `serde`, `toml` (config parsing).
