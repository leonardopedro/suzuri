#!/usr/bin/env bash
# Waydroid loop helpers for the live tier.
#
#   script/agent/live.sh boot              start the Waydroid session and wait for adb
#   script/agent/live.sh install <apk>     install an APK
#   script/agent/live.sh shot <out.png>    capture the screen
#   script/agent/live.sh log [n]           last n lines of suzuri.log (default 50)
#   script/agent/live.sh size              print the device terminal size
#   script/agent/live.sh down              stop the app and the session
set -euo pipefail

ADB="${ADB:-adb}"

usage() {
  echo "usage: live.sh boot|install <apk>|shot <out.png>|log [n]|size|down" >&2
}

CMD="${1:-}"
[ $# -gt 0 ] && shift

case "$CMD" in
  boot)
    if command -v waydroid >/dev/null 2>&1; then
      if ! waydroid status 2>/dev/null | grep -q "Session:.*RUNNING"; then
        # waydroid session start stays in the foreground, so detach it
        # before waiting for adb.
        waydroid session start >/dev/null 2>&1 &
      fi
    fi
    "$ADB" wait-for-device
    until [ "$("$ADB" shell getprop sys.boot_completed 2>/dev/null | tr -d '\r')" = "1" ]; do
      sleep 1
    done
    echo "device ready" >&2
    ;;

  install)
    APK="${1:?usage: live.sh install <apk>}"
    "$ADB" install -r "$APK"
    ;;

  shot)
    OUT="${1:?usage: live.sh shot <out.png>}"
    mkdir -p "$(dirname "$OUT")"
    "$ADB" exec-out screencap -p > "$OUT"
    echo "screenshot -> $OUT" >&2
    ;;

  log)
    LINES="${1:-50}"
    LOG_PATH="/data/data/app.suzuri/files/suzuri.log"
    if "$ADB" shell "test -f $LOG_PATH" >/dev/null 2>&1; then
      "$ADB" exec-out cat "$LOG_PATH" | tail -n "$LINES"
    else
      "$ADB" logcat -d | grep -i suzuri | tail -n "$LINES" || true
    fi
    ;;

  size)
    if SIZE=$("$ADB" shell stty size 2>/dev/null) && [ -n "$SIZE" ]; then
      printf '%s\n' "$SIZE"
    else
      # An adb shell has no TTY, so fall back to the display size and density.
      "$ADB" shell wm size
      "$ADB" shell wm density
    fi
    ;;

  down)
    "$ADB" shell am force-stop app.suzuri >/dev/null 2>&1 || true
    if command -v waydroid >/dev/null 2>&1; then
      waydroid session stop >&2 || true
    fi
    ;;

  *)
    usage
    exit 2
    ;;
esac
