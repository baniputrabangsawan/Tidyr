#!/usr/bin/env bash
# Verify the desktop shell, which cannot be built on a host without
# libwebkit2gtk/libgtk/libdbus development packages.
#
# Runs inside a Debian container with the official Tauri Linux prerequisites:
# a type check, clippy, a link, and optionally the real binary under Xvfb.
#
# Usage:
#   scripts/check_desktop.sh            # check + clippy + build
#   scripts/check_desktop.sh --live     # ... then run the app and assert the
#                                       # watcher proposes without moving files
#
# Requires Docker. Exits non-zero on any failure.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# A script-owned tag: a hand-built image with different packages must never be
# reused, because the live run needs Xvfb and sqlite3.
IMAGE="tidyr-desktop-check:v2"
CONTEXT="${TIDYR_CTX:-/tmp/tidyr-desktop-ctx}"
LIVE=0
[ "${1:-}" = "--live" ] && LIVE=1

if ! docker image inspect "$IMAGE" >/dev/null 2>&1; then
  echo "==> building $IMAGE (one time, a few minutes)"
  docker build -t "$IMAGE" - <<'DOCKER'
FROM rust:1-bookworm
RUN apt-get update -qq && apt-get install -y -qq \
      pkg-config curl git ca-certificates build-essential \
      libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev \
      librsvg2-dev libsoup-3.0-dev libjavascriptcoregtk-4.1-dev \
      libssl-dev sqlite3 xvfb x11-utils python3 procps \
    && rm -rf /var/lib/apt/lists/*
RUN rustup component add clippy
WORKDIR /work
DOCKER
fi

# Copy the tree without build output. The container keeps its own target/
# between runs, so only changed crates recompile.
mkdir -p "$CONTEXT"
rsync -a \
  --exclude 'target/' --exclude 'node_modules/' --exclude '.git/' \
  --exclude 'gen/android/app/build/' --exclude 'gen/android/.gradle/' \
  "$REPO_ROOT/" "$CONTEXT/tidyr/"

# -p tidyr pulls tidyr-core in as a dependency, so the shell and the library it
# links are both compiled.
echo "==> cargo check"
docker run --rm -v "$CONTEXT/tidyr:/work" -w /work "$IMAGE" \
  cargo check -p tidyr --all-targets

echo "==> cargo clippy -D warnings"
# Clippy is installed in the same container: a separate run would discard it.
# The three allowances are pre-existing code that only a newer clippy flags:
# a redundant guard in scan.rs, `Ok(outcome??)` in desktop.rs, and
# `needless_bool` in scan.rs. None is from the watching work.
docker run --rm -v "$CONTEXT/tidyr:/work" -w /work "$IMAGE" bash -c '
  rustup component add clippy >/dev/null 2>&1 || true
  cargo clippy -p tidyr --all-targets -- -D warnings \
    -A clippy::needless-bool -A clippy::redundant-guards \
    -A clippy::needless-question-mark
'

echo "==> cargo build"
docker run --rm -v "$CONTEXT/tidyr:/work" -w /work "$IMAGE" cargo build -p tidyr

if [ "$LIVE" = "1" ]; then
  echo "==> live watcher run under Xvfb"
  docker run --rm -v "$CONTEXT/tidyr:/work" -w /work "$IMAGE" bash -euo pipefail -c '
    command -v Xvfb >/dev/null || { echo "FAIL: Xvfb missing from the image"; exit 1; }
    command -v sqlite3 >/dev/null || { echo "FAIL: sqlite3 missing from the image"; exit 1; }

    APPDIR="$HOME/.local/share/id.tidyr.app"
    WATCH="$HOME/watched"
    rm -rf "$APPDIR" "$WATCH"
    mkdir -p "$APPDIR" "$WATCH"

    # Watching on, one root, a one-second settle window.
    cat > "$APPDIR/settings.json" <<JSON
{"retention_days":30,"excluded_folders":[],"excluded_globs":[],
 "auto_update_check":false,"language":"id","theme":"system",
 "last_update_check_secs":0,"skipped_version":null,"last_folder":"$WATCH",
 "watch":{"enabled":true,"roots":[{"path":"$WATCH","auto_move":false}],
          "settle_secs":1,"max_pending_plans":5,"max_files_per_pass":50,
          "paused":false},
 "schedule":{"enabled":false,"cadence":"weekly","root":null,
             "last_run_secs":null,"day":0,"hour":9}}
JSON

    Xvfb :99 -screen 0 1024x768x24 >/tmp/xvfb.log 2>&1 &
    for _ in $(seq 1 20); do
      xdpyinfo -display :99 >/dev/null 2>&1 && break
      sleep 0.5
    done
    xdpyinfo -display :99 >/dev/null 2>&1 || { echo "FAIL: Xvfb did not start"; cat /tmp/xvfb.log; exit 1; }
    export DISPLAY=:99

    ./target/debug/tidyr >/tmp/app.log 2>&1 &
    APP=$!
    sleep 12
    kill -0 "$APP" 2>/dev/null || { echo "FAIL: app exited"; tail -20 /tmp/app.log; exit 1; }

    # Idle cost: nothing is happening, so the loop must be parked.
    A=$(awk "{print \$14+\$15}" "/proc/$APP/stat"); sleep 5
    B=$(awk "{print \$14+\$15}" "/proc/$APP/stat")
    echo "idle CPU ticks in 5s: $((B-A)) (100 ticks = 1s)"
    [ $((B-A)) -le 20 ] || { echo "FAIL: idle is busy"; exit 1; }

    # One settled file must produce exactly one proposal, and no move.
    printf "fully downloaded content" > "$WATCH/arrived.pdf"
    sleep 9
    COUNT=$(sqlite3 "$APPDIR/inbox.db" "SELECT COUNT(*) FROM inbox_plans;")
    echo "proposals: $COUNT"
    [ "$COUNT" = "1" ] || { echo "FAIL: expected exactly 1 proposal"; exit 1; }
    [ -f "$WATCH/arrived.pdf" ] || { echo "FAIL: source file was moved"; exit 1; }
    [ ! -e "$WATCH/Dokumen/arrived.pdf" ] || { echo "FAIL: applied without approval"; exit 1; }
    kill "$APP" 2>/dev/null || true
    echo "LIVE OK"
  '
fi

echo "OK: desktop shell checks passed"
