#!/usr/bin/env bash
# Headless desktop smoke test — runs the real Wren binary on Xvfb, no Docker
# and no VM. It launches the Settings window (WREN_TEST_SETTINGS=1) and the
# diagnostic native overlay (WREN_TEST_OVERLAY_MS), then asserts the GUI did
# not crash and the webview actually painted (screenshot color count).
#
# Usage: scripts/smoke.sh [path/to/wren]
# Env:   WREN_BIN (default target/debug/wren), WREN_SMOKE_HOLD_MS=3000
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${1:-${WREN_BIN:-$ROOT/target/debug/wren}}"
if [[ ! -x "$BIN" ]]; then
  echo "smoke: binary not found or not executable: $BIN" >&2
  echo "smoke: build it first (e.g. cargo build -p wren) or pass WREN_BIN" >&2
  exit 1
fi

for tool in Xvfb xwininfo xdpyinfo import identify; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "smoke: missing required tool '$tool' (apt install xvfb x11-utils imagemagick)" >&2
    exit 1
  fi
done

TMP="$(mktemp -d /tmp/wren-smoke.XXXXXX)"
DISPLAY_NUM=$(( 90 + ($$ % 80) ))
XVFB_DISPLAY=":$DISPLAY_NUM"
APP_PID=""
XVFB_PID=""

cleanup() {
  if [[ -n "$APP_PID" ]] && kill -0 "$APP_PID" 2>/dev/null; then
    kill "$APP_PID" 2>/dev/null || true
    wait "$APP_PID" 2>/dev/null || true
  fi
  if [[ -n "$XVFB_PID" ]] && kill -0 "$XVFB_PID" 2>/dev/null; then
    kill "$XVFB_PID" 2>/dev/null || true
    wait "$XVFB_PID" 2>/dev/null || true
  fi
  rm -rf "$TMP"
}
trap cleanup EXIT

Xvfb "$XVFB_DISPLAY" -screen 0 1280x800x24 -nolisten tcp >"$TMP/xvfb.log" 2>&1 &
XVFB_PID=$!
for _ in $(seq 1 50); do
  if xdpyinfo -display "$XVFB_DISPLAY" >/dev/null 2>&1; then break; fi
  sleep 0.1
done
if ! xdpyinfo -display "$XVFB_DISPLAY" >/dev/null 2>&1; then
  echo "smoke: Xvfb failed to start" >&2
  cat "$TMP/xvfb.log" >&2 || true
  exit 1
fi

export DISPLAY="$XVFB_DISPLAY"
export XDG_CONFIG_HOME="$TMP/config"
export XDG_DATA_HOME="$TMP/data"
export XDG_CACHE_HOME="$TMP/cache"
export XDG_RUNTIME_DIR="$TMP/run"
install -d -m 700 "$XDG_RUNTIME_DIR"
# No session bus on CI: force the settings store to use the 0600 file fallback
# instead of blocking on a Secret Service activation probe.
export DBUS_SESSION_BUS_ADDRESS="disabled:"
unset WAYLAND_DISPLAY WEBKIT_DISABLE_DMABUF_RENDERER || true

fail() {
  echo "smoke: FAIL: $*" >&2
  if [[ -f "$TMP/data/wren/logs/wren.log" ]]; then
    echo "--- wren.log (tail) ---" >&2
    tail -n 40 "$TMP/data/wren/logs/wren.log" >&2 || true
  fi
  if [[ -f "$TMP/app.out" ]]; then
    echo "--- app output (tail) ---" >&2
    tail -n 20 "$TMP/app.out" >&2 || true
  fi
  exit 1
}

assert_no_crash_markers() {
  local log="$TMP/data/wren/logs/wren.log"
  [[ -f "$log" ]] || fail "wren.log was never created"
  for marker in "panicked" "EGL_NOT_INITIALIZED" "Aborting..." "Could not create GBM EGL display"; do
    if grep -q "$marker" "$log"; then fail "crash marker in log: $marker"; fi
  done
  if grep -q "panicked" "$TMP/app.out"; then fail "panic in app stderr"; fi
}

wait_for_window() {
  local title="$1" timeout_s="$2"
  local iterations=$(( timeout_s * 5 ))
  local tree="$TMP/tree"
  for _ in $(seq 1 "$iterations"); do
    if ! kill -0 "$APP_PID" 2>/dev/null; then
      wait "$APP_PID" || true
      APP_PID=""
      fail "app exited while waiting for window '$title'"
    fi
    xwininfo -root -tree >"$tree" 2>/dev/null || true
    if grep -q "$title" "$tree"; then return 0; fi
    sleep 0.2
  done
  return 1
}

# ---- 1. Settings window: real Tauri webview must open and paint ------------
echo "smoke: opening Settings window under Xvfb"
rm -f "$TMP/app.out"
WREN_TEST_SETTINGS=1 "$BIN" >"$TMP/app.out" 2>&1 &
APP_PID=$!
if ! wait_for_window 'Wren — Settings' 15; then
  fail "Settings window did not appear"
fi
# Give WebKit time to paint the React UI, then capture the root window.
# Poll the screenshot instead of sleeping a fixed time: CI runners are slower
# and a blank first frame must not fail a window that paints a moment later.
COLORS=0
for _ in $(seq 1 24); do
  if ! kill -0 "$APP_PID" 2>/dev/null; then
    wait "$APP_PID" || true
    APP_PID=""
    fail "Settings window process crashed after opening"
  fi
  import -window root "$TMP/settings.png" 2>/dev/null || true
  COLORS="$(identify -format '%k' "$TMP/settings.png" 2>/dev/null | tr -dc '0-9' || true)"
  if [[ -n "$COLORS" && "$COLORS" -ge 20 ]]; then break; fi
  sleep 0.5
done
if [[ -z "$COLORS" || "$COLORS" -lt 20 ]]; then
  fail "Settings window painted a blank/flat screen (only ${COLORS:-0} colors)"
fi
assert_no_crash_markers
grep -q "global shortcut registered" "$TMP/data/wren/logs/wren.log" || fail "shortcut registration log missing"
kill "$APP_PID" 2>/dev/null || true
wait "$APP_PID" 2>/dev/null || true
APP_PID=""
echo "smoke: Settings window ok ($COLORS colors)"

# ---- 2. Native overlay: hardware GPU runs it; software adapter must be rejected
HOLD_MS="${WREN_SMOKE_HOLD_MS:-3000}"
echo "smoke: exercising native overlay for ${HOLD_MS}ms"
rm -f "$TMP/app.out"
: > "$TMP/data/wren/logs/wren.log"
WREN_TEST_OVERLAY_MS="$HOLD_MS" "$BIN" >"$TMP/app.out" 2>&1 &
APP_PID=$!
MODE=""
OVERLAY_STREAK=0
for _ in $(seq 1 50); do
  if ! kill -0 "$APP_PID" 2>/dev/null; then
    wait "$APP_PID" || true
    APP_PID=""
    fail "app exited during overlay test"
  fi
  xwininfo -root -tree >"$TMP/tree" 2>/dev/null || true
  if grep -q 'rejected software adapter' "$TMP/data/wren/logs/wren.log" 2>/dev/null; then
    MODE="software-rejected"
    break
  fi
  if grep -q 'native overlay: render failed' "$TMP/data/wren/logs/wren.log" 2>/dev/null; then
    MODE="gpu-unavailable"
    break
  fi
  # Overlay window: title "Wren" with the 320x200 bubble window geometry.
  # A software adapter can create the window briefly before rejecting it, so
  # require the window to stay visible for a few consecutive polls.
  if grep -q '320x200' "$TMP/tree"; then
    OVERLAY_STREAK=$((OVERLAY_STREAK + 1))
    if [[ "$OVERLAY_STREAK" -ge 5 ]]; then
      MODE="hardware"
      break
    fi
  else
    OVERLAY_STREAK=0
  fi
  sleep 0.2
done
if [[ -z "$MODE" ]]; then
  fail "overlay neither appeared on a GPU nor reported an explicit GPU failure"
fi
if [[ "$MODE" == "gpu-unavailable" ]]; then
  grep -qE "no GPU backend available|rejected software adapter" "$TMP/data/wren/logs/wren.log" \
    || fail "overlay failed without an explicit no-GPU/software-adapter reason"
  xwininfo -root -tree >"$TMP/tree" 2>/dev/null || true
  if grep -q '320x200' "$TMP/tree"; then
    fail "ghost overlay window remained after GPU initialization failed"
  fi
  echo "smoke: no usable hardware GPU; overlay failed cleanly without a ghost window"
elif [[ "$MODE" == "software-rejected" ]]; then
  grep -q "a hardware GPU is required for the overlay" "$TMP/data/wren/logs/wren.log" \
    || fail "software adapter rejection log lacks the hardware GPU hint"
  sleep 0.5
  xwininfo -root -tree >"$TMP/tree" 2>/dev/null || true
  if grep -q '320x200' "$TMP/tree"; then
    fail "ghost overlay window remained after software adapter rejection"
  fi
  echo "smoke: software adapter rejected cleanly (no ghost window)"
else
  echo "smoke: native overlay window opened on hardware GPU"
  sleep 0.5
  if ! kill -0 "$APP_PID" 2>/dev/null; then
    wait "$APP_PID" || true
    APP_PID=""
    fail "app crashed while overlay was open"
  fi
  if grep -q 'rejected software adapter' "$TMP/data/wren/logs/wren.log" 2>/dev/null; then
    fail "software adapter rejection appeared after hardware overlay was detected"
  fi
  xwininfo -root -tree >"$TMP/tree" 2>/dev/null || true
  grep -q '320x200' "$TMP/tree" || fail "overlay window disappeared before the hold ended"
  import -window root "$TMP/overlay.png"
  OVERLAY_COLORS="$(identify -format '%k' "$TMP/overlay.png" | tr -dc '0-9')"
  if [[ -z "$OVERLAY_COLORS" || "$OVERLAY_COLORS" -lt 4 ]]; then
    fail "hardware overlay screenshot looks blank (${OVERLAY_COLORS:-0} colors)"
  fi
fi
assert_no_crash_markers
kill "$APP_PID" 2>/dev/null || true
wait "$APP_PID" 2>/dev/null || true
APP_PID=""
echo "smoke: ok"
