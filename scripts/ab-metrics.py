#!/usr/bin/env python3
"""A/B metrics for facelight frames (JPEG/PNG, any size scaled to 1280x720 coordinates).

Usage: ab-metrics.py --face X0,Y0,X1,Y1 [--wall X0,Y0,X1,Y1] frame.jpg [...]
Prints, per frame: face median luma (0..1, BT.601 full range, inner face box), share of clipped
pixels (Y >= 250) in the right third, the top third and the wall box.
"""
import argparse
import numpy as np
from PIL import Image


def box(s):
    v = [int(x) for x in s.split(",")]
    assert len(v) == 4
    return v


def luma(path):
    im = Image.open(path).convert("RGB")
    if im.size != (1280, 720):
        im = im.resize((1280, 720), Image.BILINEAR)
    a = np.asarray(im, dtype=np.float32)
    return 0.299 * a[..., 0] + 0.587 * a[..., 1] + 0.114 * a[..., 2]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--face", type=box, required=True, help="inner face box in 1280x720 pixels")
    ap.add_argument("--wall", type=box, default=[960, 100, 1270, 600])
    ap.add_argument("frames", nargs="+")
    a = ap.parse_args()
    print(f"{'frame':40s} face_Y  clip_right clip_top clip_wall")
    for f in a.frames:
        y = luma(f)
        x0, y0, x1, y1 = a.face
        face = float(np.median(y[y0:y1, x0:x1])) / 255.0
        clip = lambda r: float((r >= 250).mean()) * 100.0
        w = a.wall
        print(f"{f[-40:]:40s} {face:.3f}  {clip(y[:, 853:]):6.1f}%   {clip(y[:240, :]):6.1f}%  {clip(y[w[1]:w[3], w[0]:w[2]]):6.1f}%")


if __name__ == "__main__":
    main()
