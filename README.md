# facelight

Keeps your face well exposed on a Linux webcam, without a virtual camera. You pick your normal camera in any app. While the app is using it, facelight points the camera's own auto-exposure at your face, and when the app lets go, everything goes back the way it was.

## Why

Built-in laptop webcams meter exposure over the whole frame. Sit with a bright window behind you and the camera exposes for the window, so your face ends up dark. Many UVC cameras can limit auto-exposure to a region of interest (ROI), but Linux apps rarely use that control. facelight does: it finds your face and moves the metering window onto it.

## Features

- Face-metered exposure in the sensor, before compression. No digital brightening, so no extra noise or banding.
- Full frame rate. Cameras often drop to about 20 fps in dim rooms; facelight keeps them at 30 for the length of the session.
- Nothing to select. Your camera stays your camera, in video calls, browsers, OBS and anything else that opens it.
- Restores every control it touched when the app stops using the camera, and after a crash or a kill.
- CPU only. About 4-6% of one core while the camera is in use, about 0 when idle, no root.
- Runs locally. No network access.

Measured on a backlit test scene (a window behind the subject), 720p MJPEG at 30 fps: median face brightness went from 0.22 to 0.33, and the frame rate stayed at 30 fps.

## Requirements

- Linux with PipeWire and WirePlumber.
- A UVC camera that exposes the `region_of_interest_rectangle` and `region_of_interest_auto_ctrls` controls (mainline `uvcvideo`, Linux 6.x). Check with `v4l2-ctl -d /dev/video0 --list-ctrls`. Without these controls facelight cannot improve the picture: it only watches and logs.
- To build: Rust, a C++ compiler, `pkg-config`, PipeWire development headers, libclang and libjpeg-turbo.
- An x86-64 CPU with AVX2, or ARM64.

## Install

```sh
git clone https://github.com/maksvini/facelight
cd facelight
scripts/install.sh
```

The script builds the release binary, installs it to `~/.local/bin/facelight`, installs a systemd user service and starts it. It does not need root.

## Usage

There is nothing to do after installing. Open your camera in any app, such as Discord, Zoom, Google Meet, a browser or OBS, and facelight starts working within half a second. About a second after the app stops using the camera, the camera is back to its original settings.

```sh
journalctl --user -u facelight -f   # service log
facelight --list-cameras            # cameras and what facelight would do with each
facelight --print-config            # effective settings
facelight -v                        # run in the foreground, statistics every 5 s
facelight --reset-roi               # put the camera's controls back and exit
```

If an app opens `/dev/videoN` directly and exclusively, facelight cannot see its frames. It then meters a centred window instead of following your face.

## Configuration

Copy `packaging/config.example.toml` to `~/.config/facelight/config.toml`. Every key is optional and command-line flags override the file. Restart the service after editing: `systemctl --user restart facelight`.

```toml
lock_fps = true            # keep full frame rate in dim light
analysis_fps = 4.0         # face detections per second
roi_expand = 1.35          # metering window = face box x this
roi_max_hz = 3.0           # at most this many window updates per second
roi_hold = 1.5             # seconds without a face before metering the centre again
camera_usb_id = "30c9:00f8"  # camera to control; default: the one in use
```

Other flags: `--hw-ae=false` to turn off face metering, `--lock-fps=false` to leave the frame rate alone, `--roi-map`, `--roi-offset-x/y` and `--roi-scale` if the window lands in the wrong place on your camera. `facelight --help` lists everything.

## How it works

1. **Idle.** Nothing is open and no timers run.
2. **An app starts the camera.** facelight notices through PipeWire links and through processes holding the device node open, then opens the camera's control interface only, never its video stream.
3. **Finding the face.** It joins the camera's PipeWire stream as a second consumer, so the app's own stream is untouched. About 4 frames per second go to the detector (MJPEG decoded at reduced size with libjpeg-turbo, then YuNet); every other frame is returned at once.
4. **Exposure.** The face box, smoothed, with dead zones and a rate limit so the picture does not pump, is written to the UVC ROI control. The camera's own auto-exposure now meters the face.
5. **Frame rate.** `exposure_dynamic_framerate` is set to 0 for the session.
6. **The app stops.** Every changed control returns to the value found before.

Restoring also runs on SIGINT, SIGTERM and panic, and through `facelight --reset-roi` (the service runs it after every stop) when the process was killed. Details: [docs/DESIGN.md](docs/DESIGN.md).

## Virtual camera mode

`facelight --mode virtual` is an optional alternative for when you want more than exposure. It publishes a processed PipeWire camera named "Facelight Camera" with a soft digital lift of the face (`--relight`, 0 to 1) and optional auto-framing that crops and follows you (`--center-stage`). You select that camera in your app, the real camera is open only while someone watches it, and CPU use is higher (about 10-17% of one core). A v4l2loopback output for apps that only read `/dev/video*` is in `packaging/optional-v4l2loopback/`.

## Uninstall

```sh
scripts/rollback.sh
```

This stops and removes the service and the binary, deletes `~/.config/facelight`, and puts the camera's exposure window and image controls back to their defaults. The cloned folder stays. Resetting image controls needs `v4l2-ctl` (`v4l-utils`) and assumes `/dev/video0`.

## Status

Early version. Tested on one machine: Arch Linux with Hyprland, PipeWire 1.6 and a built-in Luxvisions camera (USB 30c9:00f8). Reports from other cameras are welcome; the ROI mapping is the part most likely to need tuning.

## Credits and license

facelight is a fork of [autoframe](https://github.com/ah-/autoframe) by Andreas Heider (MIT OR Apache-2.0). Face detection uses YuNet from [libfacedetection](https://github.com/ShiqiYu/libfacedetection) by Shiqi Yu (3-clause BSD, bundled in `engine/third_party/libfacedetection`). What changed from upstream: [docs/UPSTREAM.md](docs/UPSTREAM.md).

MIT OR Apache-2.0, at your option. See `LICENSE-MIT` and `LICENSE-APACHE`.
