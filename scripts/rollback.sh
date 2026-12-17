#!/usr/bin/env bash
# Full rollback of facelight. Safe to run more than once.
# Removes exactly what scripts/install.sh installs:
#   the service ~/.config/systemd/user/facelight.service (and its .d directory, if any) and the program ~/.local/bin/facelight;
#   plus traces of the optional v4l2loopback variant (/etc/modprobe.d, /etc/modules-load.d, the loaded module), only if present;
# plus the user config ~/.config/facelight, and the camera's exposure window (ROI) and image controls go back to factory defaults;
# plus, optionally, the v4l2loopback packages (Arch names: linux-omarchy-v4l2loopback, v4l2loopback-utils).
#   --keep-packages  keep those packages (e.g. to reinstall facelight later).
# The project folder is not deleted.
set -u
here="$(cd "$(dirname "$0")" && pwd)"
keep_packages=0
[[ "${1:-}" == "--keep-packages" ]] && keep_packages=1
unit_dir="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
bin="$HOME/.local/bin/facelight"

echo "== service"
systemctl --user disable --now facelight.service 2>/dev/null || true
rm -f "$unit_dir/facelight.service"
rm -rf "$unit_dir/facelight.service.d"
systemctl --user daemon-reload
systemctl --user reset-failed facelight.service 2>/dev/null || true

echo "== camera: exposure window back to the full sensor"
if [[ -x "$bin" ]]; then
  "$bin" --reset-roi || true
fi
# Factory image controls (and ROI) of the built-in camera; needs v4l2-ctl (v4l-utils).
if command -v v4l2-ctl >/dev/null; then
  "$here/camera-defaults.sh" /dev/video0
fi

echo "== program and config"
rm -f "$bin"
rm -rf "${XDG_CONFIG_HOME:-$HOME/.config}/facelight"

echo "== virtual camera module (optional v4l2loopback variant)"
need_root=0
[[ -e /etc/modprobe.d/facelight.conf || -e /etc/modules-load.d/facelight.conf ]] && need_root=1
grep -q "^v4l2loopback " /proc/modules && need_root=1
if (( keep_packages == 0 )); then
  for p in linux-omarchy-v4l2loopback v4l2loopback-utils; do pacman -Q "$p" >/dev/null 2>&1 && need_root=1; done
fi
if (( need_root == 0 )); then
  echo "   nothing system-wide is installed, root is not needed"
  echo "Rollback complete."
  exit 0
fi
echo "   a password is needed (pkexec)"
pkexec /usr/bin/env bash -euc '
  rm -f /etc/modprobe.d/facelight.conf /etc/modules-load.d/facelight.conf
  if grep -q "^v4l2loopback " /proc/modules; then
    modprobe -r v4l2loopback || echo "   v4l2loopback is in use (close apps that use the camera); it will unload after a reboot"
  fi
  if [[ "$1" == 0 ]]; then
    for p in linux-omarchy-v4l2loopback v4l2loopback-utils; do
      if pacman -Q "$p" >/dev/null 2>&1; then pacman -Rns --noconfirm "$p"; fi
    done
  fi
' rollback-facelight "$keep_packages"
rc=$?
if (( rc != 0 )); then
  echo "WARNING: pkexec was cancelled or the root command failed (code $rc)." >&2
  echo "The user part is rolled back, the system part is NOT: /etc/modprobe.d/facelight.conf, /etc/modules-load.d/facelight.conf," >&2
  echo "the module and the packages may remain (the virtual camera would come back after a reboot). Run this script again." >&2
  exit 1
fi

echo "Rollback complete."
