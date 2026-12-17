# facelight

A virtual webcam for Linux that keeps your face well exposed. It finds your face, steers the camera's hardware auto-exposure toward it, lifts the face a little in software and publishes the result as a PipeWire camera named "Facelight Camera".

## Why

Built-in laptop webcams meter exposure over the whole frame. Sit with a bright window behind you and the camera exposes for the window, so your face ends up in shadow. Many UVC cameras can restrict auto-exposure to a region of interest (ROI), but Linux video apps rarely use that control. facelight does: it tracks your face and moves the ROI with it.

## Features

- Face-metered hardware exposure through the UVC ROI control, with the camera reset to its defaults whenever facelight stops, crashes or is removed.
- Gentle digital relighting of the face on top (off with `--relight 0`).
- Optional auto-framing (crop and follow the face), off by default.
- The real camera is open only while some app is watching the virtual one. When nobody is, the camera light is off and facelight uses almost no CPU.
- CPU only, no GPU. About 10-17% of one core during a call, about 0 when idle, about 30 MB of memory.
- Works with any app that can use a PipeWire camera: video calls (Discord, Zoom, Google Meet, Teams in the browser), browsers, OBS and so on.
- Everything runs locally. No network access.

## Requirements

- Linux with PipeWire and WirePlumber.
- A UVC webcam. If it exposes the ROI controls you get face-metered exposure. Cameras without them still work, with only the soft digital lift.
- To build: Rust (`pacman -S rust`), a C++ compiler, `pkg-config`, PipeWire development headers and libclang.
- An x86-64 CPU with AVX2, or ARM64.

## Install

```sh
git clone https://github.com/maksvini/facelight
cd facelight
scripts/install.sh
```

The script builds the release binary, installs it to `~/.local/bin/facelight`, installs a systemd user service and starts it. It does not need root.

## Usage

Pick "Facelight Camera" as the camera in your app. Chromium-based browsers (and Electron apps that use the browser's camera stack) may need `chrome://flags/#enable-webrtc-pipewire-camera` before PipeWire cameras show up. Firefox works out of the box on recent versions; if not, set `media.webrtc.camera.allow-pipewire` to `true`. In OBS, add a "Video Capture Device (PipeWire)" source.

Logs: `journalctl --user -u facelight -f`. Useful commands:

```sh
facelight --list-cameras   # cameras and the mode facelight would use
facelight --print-config   # effective settings
facelight -v               # run in the foreground and print stats every 5 s
```

## Configuration

Copy `packaging/config.example.toml` to `~/.config/facelight/config.toml`. Every key is optional, and command-line flags override the file. Restart the service after editing: `systemctl --user restart facelight`.

```toml
relight = 0.35            # digital face lift, 0 = off, 1 = full
face_brightness = 0.48    # target face brightness, 0-1
hw_ae = true              # face-metered hardware exposure (UVC ROI)
camera_usb_id = "30c9:00f8"  # camera that gets the ROI controls, default: the one in use
center_stage = false      # auto-framing
idle = 3.0                # seconds to keep the camera open after the last viewer leaves
```

Main flags: `--source`, `--capture`, `--output`, `--relight`, `--face-brightness`, `--hw-ae`, `--center-stage`, `--max-zoom`, `--idle`, `--roi-expand`, `--roi-max-hz`. See `facelight --help` for all of them, including the ROI mapping corrections (`--roi-map`, `--roi-offset-x/y`, `--roi-scale`) if the metering window lands in the wrong place on your camera.

## Uninstall

```sh
scripts/rollback.sh
```

This stops and removes the service and the binary, deletes `~/.config/facelight` and puts the camera's exposure window and image controls back to their defaults. The cloned folder is left alone. `camera-defaults.sh` needs `v4l2-ctl` (`v4l-utils`) and assumes `/dev/video0`.

## How it works

The camera is read directly over V4L2 (MJPEG). A small face detector (YuNet) runs on a 224 px thumbnail about ten times a second. The face box, smoothed and with a deadzone, is written to the camera's `region_of_interest` control at most three times a second, so the camera's own auto-exposure meters the face. The frame is then lifted in software and published as a PipeWire video node. A v4l2loopback output exists too (`--sink v4l2`, see `packaging/optional-v4l2loopback/`) but is not needed for normal use. Details: [docs/DESIGN.md](docs/DESIGN.md).

## Status

Early version. Tested on one machine: Arch Linux with Omarchy, Hyprland, PipeWire 1.6 and the built-in Luxvisions camera (USB 30c9:00f8). Reports from other cameras are welcome. The ROI mapping is the part most likely to need tuning.

## Credits and license

facelight is a fork of [autoframe](https://github.com/ah-/autoframe) by Andreas Heider (MIT OR Apache-2.0). Face detection uses [YuNet](https://github.com/ShiqiYu/libfacedetection) from libfacedetection by Shiqi Yu (3-clause BSD, bundled in `engine/third_party/libfacedetection`). What changed from upstream: [docs/UPSTREAM.md](docs/UPSTREAM.md).

## License

MIT OR Apache-2.0, at your option. See `LICENSE-MIT` and `LICENSE-APACHE`.
