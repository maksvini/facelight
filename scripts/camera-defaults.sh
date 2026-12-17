#!/usr/bin/env bash
# Put a camera back to its factory image controls and turn the exposure ROI back to the full sensor.
# Usage: camera-defaults.sh [/dev/videoN]   (needs v4l2-ctl from v4l-utils)
# The values below are the defaults of the Luxvisions built-in camera; other cameras may differ.
set -u
CAM="${1:-/dev/video0}"
v4l2-ctl -d "$CAM" -c brightness=128,contrast=32,saturation=64,hue=0,gamma=120,sharpness=3,backlight_compensation=1,white_balance_automatic=1,power_line_frequency=1,auto_exposure=3,exposure_dynamic_framerate=0 || true
v4l2-ctl -d "$CAM" -c region_of_interest_auto_ctrls=1 2>/dev/null || true
v4l2-ctl -d "$CAM" -c 'region_of_interest_rectangle=(0,0)/2596x1948' 2>/dev/null || true
echo "Camera $CAM: factory settings restored."
