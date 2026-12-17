#!/usr/bin/env bash
# Install facelight. No root needed. Safe to run again. Installs exactly this (scripts/rollback.sh removes exactly this):
#   ~/.local/bin/facelight                      the program
#   ~/.config/systemd/user/facelight.service    systemd user service (enabled and started)
# By default facelight tunes the real camera while apps use it (control mode); no virtual camera, no kernel module.
# The optional v4l2loopback variant for --mode virtual (needs root) is in packaging/optional-v4l2loopback/ and is not installed.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"; root="$(cd "$here/.." && pwd)"
bin_dst="$HOME/.local/bin/facelight"
unit_dst="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/facelight.service"
step() { printf '\n== %s\n' "$*"; }; info() { printf '   %s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }
same() { [[ -f "$2" ]] && cmp -s "$1" "$2"; }

step "Checks"
command -v cargo >/dev/null || die "cargo (Rust) not found: install it, e.g. pacman -S rust"
command -v pw-cli >/dev/null || die "PipeWire (pw-cli) not found"
info "ok"

step "Build"
(cd "$root/engine" && cargo build --release --locked)
built="$root/engine/target/release/facelight"

changed=0
step "Program -> $bin_dst"
if same "$built" "$bin_dst"; then info "unchanged"; else install -Dm755 "$built" "$bin_dst"; changed=1; info "installed"; fi
step "Service -> $unit_dst"
if same "$root/packaging/facelight.service" "$unit_dst"; then info "unchanged"
else install -Dm644 "$root/packaging/facelight.service" "$unit_dst"; systemctl --user daemon-reload; changed=1; info "installed"; fi

step "Start"
systemctl --user enable --quiet facelight.service
if systemctl --user is-active --quiet facelight.service; then
  (( changed )) && systemctl --user restart facelight.service && info "restarted" || info "already running"
else
  systemctl --user reset-failed facelight.service 2>/dev/null || true
  systemctl --user start facelight.service && info "started"
fi
sleep 2
systemctl --user is-active --quiet facelight.service || die "the service did not start: journalctl --user -u facelight -n 30"
journalctl --user -u facelight.service -n 5 --no-pager -o cat | sed 's/^/   /' || true
step "Done"
info "Use your camera as usual in any app. facelight steps in while the camera is in use and restores it afterwards."
info "To remove: $here/rollback.sh"
