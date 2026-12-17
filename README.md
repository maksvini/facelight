# facelight

Face-metered exposure for built-in webcams on Linux. Keep picking your usual camera in any app;
while an app uses it, facelight tells the camera to expose for your face instead of the bright
window behind you, keeps the full frame rate in dim light, and puts everything back when the app
lets go of the camera. No virtual camera, nothing to select, CPU only.

## How it works (default `control` mode)
- **Idle:** nothing is open, no timers run; the process sleeps (≈0 % CPU).
- **An app starts the camera** (through PipeWire, or by opening `/dev/videoN` directly): after
  0.4 s facelight opens the camera's control interface only (never its video stream).
- **Face tracking:** it joins the camera's PipeWire stream as a second consumer — the app's
  stream is not touched — and looks at about 4 frames per second (MJPEG frames are decoded at
  1/4–1/8 size with libjpeg-turbo, then YuNet face detection). All other frames are handed back
  at once.
- **Exposure on the face:** the UVC *Region of Interest* control moves the camera's own auto
  exposure window onto the face (smoothed, with dead zones and a rate limit so the picture does not
  "breathe"). The exposure happens in the sensor, before compression: no digital brightening.
- **Full frame rate:** `exposure_dynamic_framerate` is held at 0 for the session, so the camera
  does not drop to ~20 fps in dim rooms.
- **No frames available** (an app opened the device directly and exclusively): the camera meters
  a centred window instead; logged once.
- **The app stops the camera:** within ~1 s every touched control is restored to the value found
  before, and facelight is idle again.

Restoring is guaranteed on normal exit, SIGINT/SIGTERM, panic, and — through the state file in
`$XDG_RUNTIME_DIR/facelight/` and `facelight --reset-roi` (the service's `ExecStopPost`) — after a
crash or SIGKILL.

`--mode virtual` keeps the earlier design: a processed virtual camera (v4l2loopback or a PipeWire
node) with digital relighting and optional auto-framing. It is off by default.

## Requirements
- A UVC camera with the `region_of_interest_rectangle` / `region_of_interest_auto_ctrls` controls
  (Linux 6.x `uvcvideo`). Without them facelight only watches and logs.
- PipeWire with WirePlumber (for face tracking), libjpeg-turbo (`libturbojpeg`).

## Build and run
    cd engine && cargo build --release
    target/release/facelight --verbose           # control mode, statistics every 5 s
    target/release/facelight --reset-roi         # put the camera's controls back and exit

Useful options (all also in `~/.config/facelight/config.toml`, see `packaging/config.example.toml`):
`--mode control|virtual`, `--lock-fps=false`, `--analysis-fps 4`, `--hw-ae=false`,
`--roi-expand`, `--roi-max-hz`, `--roi-hold`, `--camera-usb-id VID:PID`.

## Rollback
System changes are listed in `docs/SYSTEM-CHANGES.md`; `scripts/rollback.sh` removes the service
and restores the camera's factory controls (`scripts/camera-defaults.sh`).

Design notes: `docs/DESIGN.md`.
