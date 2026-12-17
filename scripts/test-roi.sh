#!/usr/bin/env bash
# Check whether the camera obeys the auto-exposure ROI while capturing.
# Records 12 s of video: at 4 s the ROI moves to the centre (face), at 8 s to the top right (window).
# Then prints the mean brightness of the centre and the top right at three points in time.
# The camera is put back to its defaults afterwards. Needs v4l2-ctl and ffmpeg; edit CAM for your camera.
set -eu
CAM=/dev/video0
here="$(cd "$(dirname "$0")" && pwd)"
out="${1:-$here/../state/roi-test}"; mkdir -p "$out"
v4l2-ctl -d $CAM -c 'region_of_interest_rectangle=(0,0)/2596x1948' -c region_of_interest_auto_ctrls=1
ffmpeg -hide_banner -loglevel error -f v4l2 -input_format mjpeg -video_size 1280x720 -framerate 30 -i $CAM -t 12 -c:v copy -y "$out/roi.mkv" &
ff=$!
sleep 4; v4l2-ctl -d $CAM -c 'region_of_interest_rectangle=(900,600)/800x800'; v4l2-ctl -d $CAM -C region_of_interest_rectangle
sleep 4; v4l2-ctl -d $CAM -c 'region_of_interest_rectangle=(1700,100)/800x800'; v4l2-ctl -d $CAM -C region_of_interest_rectangle
wait $ff
"$here/camera-defaults.sh" $CAM >/dev/null
for t in 3.5 7.5 11.5; do
  for reg in "center:w=iw*0.3:h=ih*0.4:x=iw*0.35:y=ih*0.35" "window:w=iw*0.3:h=ih*0.4:x=iw*0.65:y=ih*0.05"; do
    name=${reg%%:*}; crop=${reg#*:}
    y=$(ffmpeg -hide_banner -ss $t -i "$out/roi.mkv" -frames:v 1 -vf "crop=$crop,signalstats,metadata=print:key=lavfi.signalstats.YAVG" -f null - 2>&1 | grep -o 'YAVG=[0-9.]*' | tail -1)
    echo "t=$t $name $y"
  done
  ffmpeg -hide_banner -loglevel error -ss $t -i "$out/roi.mkv" -frames:v 1 -y "$out/frame-$t.jpg"
done
