#!/usr/bin/env bash
# Run under Xvfb with a 640x480 screen and software rendering.
set -euo pipefail
unset WAYLAND_DISPLAY WAYLAND_SOCKET
project=$(mktemp -d)
echo '{"title":"X11 test","type":"video","file":"white.mp4"}' > "$project/project.json"
ffmpeg -loglevel error -f lavfi -i color=white:s=64x64:d=2 -c:v mpeg4 "$project/white.mp4"

target/debug/rxwpe "$project" --no-audio --display screen &
player=$!
trap 'kill "$player" 2>/dev/null || true; rm -rf "$project"' EXIT

# Check the root image, so a hidden, undersized or blank window fails.
for attempt in {1..50}; do
  kill -0 "$player"
  pixel=$(xwd -root -silent | ffmpeg -loglevel error -f xwd_pipe -i - \
    -vf scale=1:1:flags=area -pix_fmt gray -f rawvideo - | od -An -tu1)
  if (( pixel > 245 )); then
    xprop -name 'rxwpe: X11 test' _NET_WM_WINDOW_TYPE | grep -q _NET_WM_WINDOW_TYPE_DESKTOP
    exit 0
  fi
  sleep 0.2
done
echo "X11 wallpaper did not fill the virtual display" >&2
exit 1
