# facelight: design

## Control mode (default)

No virtual camera. Apps use the real camera as usual; facelight only drives the camera's own
controls while some app is using it. Code: `control.rs` (loop), `usage.rs` (who uses the camera),
`analyze.rs` + `turbo.rs` (frames → faces), `ae_roi.rs` (ROI controller, held controls, restore).

```
 PipeWire registry: links camera node → other nodes ─┐
 inotify on /dev/videoN → scan /proc/*/fd ───────────┴─► UsageTracker (on 0.4 s / off 1.0 s)
                                                              │ session start / stop
 camera PipeWire node ─► second consumer "<name>.analyzer" ─► ~4 frames/s copied, rest returned
                                                              ▼
                     analysis thread: MJPEG at 1/4–1/8 (libjpeg-turbo) or sampled YUY2 → YuNet
                                                              ▼
                     RoiController (EMA, dead zones, ≤3 Hz) ─► facelight-roi thread ─► UVC ROI
```

**Usage detection.** "In use" = a PipeWire link from the camera node to a node that is not our
analysis stream, or another process (not pipewire/wireplumber, not us) holding the device node
open. Both are event driven: registry events, and inotify `IN_OPEN`/`IN_CLOSE_*` on the device
node waking a `/proc/*/fd` scan (re-checked every 3 s only while someone holds it). The debounce
ignores probes shorter than 0.4 s and stream restarts shorter than 1 s. Idle: no timer is armed,
nothing is open (measured: 0 CPU ticks over 10 s).

**Frames without disturbing the app.** PipeWire shares a running video source between
consumers. The analysis stream connects only after an app has started the camera, offers no
format (it takes whatever the app negotiated, any size; MJPEG and YUY2 are analysed) and needs
`media.type=Video` — without it WirePlumber answers "target not found" (this, not buffer
negotiation, was why earlier PipeWire capture attempts of this camera failed). It is not
`node.passive`: a passive link stays paused on PipeWire 1.6. Our own link is excluded from the
usage count, so the session still ends when the app leaves. Frames are dequeued and returned in
the same callback; only when an analysis is due and the worker is idle is one frame copied.
If no frames are available (an app holds `/dev/videoN` directly, unsupported format), the
camera meters a centred 50 % × 60 % window; logged once per session.

**Camera controls held for a session** (`V4l2RoiDevice`, opened for controls only):
- ROI rectangle + the AE bit of `region_of_interest_auto_ctrls` (unchanged from the MVP);
- `exposure_dynamic_framerate = 0` (`--lock-fps`, default on). Root cause of the 20 fps seen in
  calls: with 1 the camera stretches exposure past 33 ms in dim light (measured 20.8 fps → 29.3 fps
  on the same scene). This camera has no gain control, so the exposure limit is all there is;
  in very dim light the picture gets darker instead of slower.
- Every held control has a `restore` value: the value found before the session, or the value from
  the record of a crashed run (`plan_locks`). Restore paths cover all of them: session end, Drop,
  SIGINT/SIGTERM, panic hook, and `--reset-roi` reading `$XDG_RUNTIME_DIR/facelight/<name>.roi-device`
  (now also `ctrl <id> <value>` lines), which the service runs as `ExecStopPost`.

**Anti-"breathing".** Only one regulator acts on brightness: the camera's AE. facelight moves its
metering window slowly (EMA 0.3 s, ≥5 % centre / 15 % size dead zones, ≤3 writes/s, 1.5 s hold on
face loss). There is no digital gain in control mode, so there is nothing to fight it.

**Tried and rejected (A/B on this camera).** `brightness` is an offset (crushes blacks);
`contrast` 28/24 lowers the white point to 242/226 and lifts blacks — fewer "255" pixels but no
detail recovered, just haze; `backlight_compensation` is a coarse global exposure shift. None is
changed. Digital processing (local tone, temporal denoise, AWB) is not part of control mode;
it would need the virtual camera.

**Measured (backlit desk, 1280x720 MJPEG consumer through PipeWire, 300 frames).**
Without facelight: consumer 30.1 fps, face 0.22 (median luma, inner face). With facelight: consumer
30.1 fps, face 0.33–0.34 (+0.6 EV, from the sensor), clipped share unchanged (1.7–1.9 % right third),
facelight 4.4–6.2 % of one core during the session (analysis ≈10 ms × 3.8/s), 0 when idle.
The camera's AE target on the face region is ≈0.35–0.5 depending on the scene; facelight does not
push beyond what the camera's AE does.

---


# Virtual mode (`--mode virtual`, optional)

### Pipeline
```
/dev/video0 (V4L2 mmap) -> MJPG->RGBA (zune-jpeg) -> [crop+scale, auto-framing only] -> RGBA->I420 -> relight (LUT on Y)
      ^                         |                                                               +-> PipeWire video node (default)
      | opened only while       +-> 224 px thumbnail -> YuNet (thread) -> framer / relight / ROI +-> or I420->YUYV -> write() to v4l2loopback
      | someone is watching                                                  |
      +------------ camera: VIDIOC_S_EXT_CTRLS region_of_interest_* <--- facelight-roi thread (<= 3 Hz)
```
Without auto-framing the frame is not resampled: the camera delivers 1280x720 and that is the output.

Capture is direct V4L2 mmap by default (`capture_v4l2.rs`, the fd lives in the main loop). On the tested machine (PipeWire 1.6.12) the camera could not be captured through PipeWire by any client ("mix use buffers failed: -22"), so PipeWire capture (`--capture-backend pipewire`) is an option, not the default.

Order on start and stop: STREAMON -> open the ROI (the default rectangle now matches the active mode, so the mapping is exact) ... STREAMOFF -> restore the ROI.

### Output sinks

**PipeWire (`--sink pipewire`, default).** facelight publishes a video node, "Facelight Camera", that WirePlumber exposes as a camera. Opening the camera on demand is native here: the real camera is opened when the output node enters the Streaming state and released `idle` seconds after it leaves it. Apps that read cameras through PipeWire (browsers with the PipeWire camera option, Electron apps, OBS, GNOME Camera) see it directly.

**v4l2loopback (`--sink v4l2`, optional).** For apps that only read `/dev/video*`. Needs root to install the module, so it is not part of the default install (`packaging/optional-v4l2loopback/`). One caveat: WirePlumber creates PipeWire nodes for V4L2 devices when they appear, and a device with `exclusive_caps=1` is still output-only at that moment, so PipeWire-only apps may not list it. Restarting WirePlumber after facelight has started, or using the PipeWire sink, avoids this.

#### On-demand camera with v4l2loopback (0.15.x)
The mechanism is the `V4L2_EVENT_PRI_CLIENT_USAGE` event (`0x08000000 + 0x08E00000 + 1`), taken from the v4l2loopback 0.15.4 source (`client_usage_queue_event`, `vidioc_streamon/streamoff`, `v4l2_loopback_close`).
- The module sends the event to the producer when a reader starts or stops capture streaming, closes its descriptor or starts `read()`. `count` is 0 or 1 (0.15 has a single capture stream: "is the capture token taken").
- facelight opens the device (`O_RDWR|O_NONBLOCK`), checks that `driver == "v4l2 loopback"` (it never writes into a real camera), sets the OUTPUT format to YUYV 1280x720, 30 fps, BT.601 limited range, and writes **one** placeholder frame (dark grey). The first `write()` takes the output token; with `exclusive_caps=1` the device starts advertising CAPTURE from then on and shows up as the camera "Facelight Camera". The descriptor stays open for the lifetime of the service.
- It subscribes with `VIDIOC_SUBSCRIBE_EVENT` and `SEND_INITIAL`. The `facelight-usage` thread sleeps in `poll(POLLPRI)` (0% CPU) and reports the reader count to the main loop through a `pw::channel`.
- count > 0: cancel the idle timer, connect the capture stream to the camera and start the placeholder pump. The pump writes a placeholder every 1/fps only if no real frame arrived for more than 250 ms (the camera takes ~0.5-1 s to start, or it may disappear), so apps do not hit a timeout. count = 0: stop the pump and disconnect the camera after `idle` (3 s), because apps often reopen the camera right away.
- Idle: no frames are written, the camera is closed (its LED is off), the process sleeps. About 0 CPU, 20-40 MB of memory.
- The event alone is not trusted. In 0.15.4 the initial value of a subscription is computed before it is queued and can race with a concurrent STREAMOFF. The thread therefore re-checks the real state (UNSUBSCRIBE + SUBSCRIBE with SEND_INITIAL) 0.5 s after each event and every 3 s. The main loop reacts only to a change of "watched / not watched". If there are no readers, the camera is open and no idle timer is armed, it arms one, so the camera closes in every case.
- **v4l2loopback 0.15 or newer is required** (`/sys/module/v4l2loopback/version`, checked by facelight). In 0.13.x `read()` clients do not produce the event and the camera would never start. Without the event the sink refuses to start with a clear error. There is deliberately no "always on" fallback, because leaving the camera on all the time is a privacy problem.

### Face-metered exposure (`ae_roi.rs`)
- Control node, in order of priority: `--v4l2-control-device`, `camera_usb_id` (VID:PID looked up in sysfs, node with `index 0`, driver uvcvideo), the `/dev/videoN` of the selected PipeWire node (`object.path = v4l2:/dev/video0`), the first UVC camera. Discovery uses sysfs only.
- On release the camera gets back the value found before facelight touched it, if that value covers DEF (factory (0,0)/2596x1948 on the tested camera); otherwise DEF (the UVC default depends on the mode). After a crash the value comes from a record in `$XDG_RUNTIME_DIR`.
- The descriptor is opened **for controls only** and only while capturing (an idle camera may sleep). On open it checks: CAPTURE capability, not a loopback device, the `region_of_interest_rectangle` control exists, DEF/MIN/MAX (`V4L2_CTRL_WHICH_*_VAL`; MIN/MAX are optional), and the AE bit in the `region_of_interest_auto_ctrls` mask. If the controls are missing or an ioctl fails, one line goes to the journal and facelight carries on without ROI.
- Frame-to-sensor mapping (`SensorMap`): the sensor is the default rectangle ((0,0)/2596x1948 on the tested Luxvisions camera). Model `center-crop` scales by `min(SW/fw, SH/fh)` and crops the excess symmetrically (16:9 from a 4:3 sensor leaves bands at the top and bottom); model `stretch` scales each axis independently. Corrections `roi_offset_x/y` (sensor pixels) and `roi_scale` (around the sensor centre) apply on top. The result is clipped: not smaller than MIN, not larger than the sensor, shifted inward without shrinking. Covered by tests.
- Controller (`RoiController`): union of the main faces, EMA (tau 0.3 s), window = bounding box x 1.35. It writes at most 3 times a second, and only when the centre moved by more than 5% of the sensor width or the size changed by more than 15%. With no face for more than 1.5 s it meters the centre (50% x 60% of the frame). With no face at start it meters the centre immediately. `auto_ctrls` = current | 0x1 (other bits are left alone).
- Writes happen in the `facelight-roi` thread (a USB control transfer takes milliseconds and video must not wait for it). Commands are coalesced, only the latest rectangle matters. If a write fails, ROI is disabled until the end of the session and one line goes to the journal.
- The ROI is **always** reset: on capture stop, on Drop, on SIGINT/SIGTERM (both are masked at the start of `run()` before any thread starts, and only the main loop's signalfd takes them, leading to `stop_capture`), on panic (the release profile uses `panic=abort`; the hook first closes the write gate, a flag plus the mutex held around every ioctl of the worker, waits for a write in flight, and only then resets the ROI), and after a crash or SIGKILL (`ExecStopPost=facelight --reset-roi`).
- Which camera to reset: before the first write, the node path is stored in `$XDG_RUNTIME_DIR/facelight/<name>.roi-device` and removed after a successful restore. `--reset-roi` uses that file; without it, the node from the config (`v4l2_control_device` / `camera_usb_id`); if a `source` is selected without an explicit node it touches nothing; otherwise the first UVC camera. `ExecStopPost` runs with the same arguments as `ExecStart` (none), so it reads the same config and instance name.

### Resources and stability
- Threads: the PipeWire main loop, YuNet, `facelight-roi` (while capturing), and `facelight-usage` (v4l2loopback sink only, sleeps in poll).
- Restarts: losing PipeWire or the device exits with code 1 and systemd `Restart=on-failure` brings it back (5 attempts in 120 s). If the camera disappears mid-call, facelight retries every 2 s (from autoframe) and the viewer gets a placeholder meanwhile.
- Service: Nice 5, idle IO class, CPUQuota 80%, MemoryMax 400M, AF_UNIX only, NoNewPrivileges, MemoryDenyWriteExecute.
- Relight (from autoframe) is kept at strength 0.35: the camera already meters the face, and the digital lift only adds the remainder and backs off once the face is bright (open loop: the measurement is taken before the curve).

### Not done yet
Noise reduction, local tone mapping, white balance with skin protection, avoiding "breathing" between the two regulators, 1080p output, publishing to both sinks at once, a toggle in a desktop panel, a stricter service sandbox (ProtectSystem/ProtectHome).
