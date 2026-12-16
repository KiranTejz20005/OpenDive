#!/usr/bin/env bash
# End-to-end checks for the Linux (X11) build. Run inside a virtual screen:
#   xvfb-run -a -s "-screen 0 1920x1080x24" tests/e2e-linux.sh [path/to/opendive]
# Each X test runs in its own process, because they all drive the same display.
set -u
EXE="${1:-target/release/opendive}"
fails=0
pass() { echo "PASS $1"; }
fail() { echo "FAIL $1"; fails=$((fails + 1)); }
check() { local name="$1"; shift; if "$@" >/tmp/opendive-e2e.out 2>&1; then pass "$name"; else fail "$name"; tail -20 /tmp/opendive-e2e.out; fi; }

[ -n "${DISPLAY:-}" ] || { echo "No DISPLAY: run this under xvfb-run"; exit 2; }
[ -x "$EXE" ] || { echo "No binary at $EXE"; exit 2; }

HOME_DIR="$(mktemp -d)"
export OPENDIVE_HOME="$HOME_DIR" OPENDIVE_KEYRING=file OPENDIVE_TTS=off

# The binary itself.
check "help" "$EXE" --help
check "doctor" "$EXE" doctor
check "demo dry run" "$EXE" demo
check "run on a fake screen" "$EXE" run --fake --provider fake:demo "open notepad and type hello"
check "run on the real screen (dry run)" "$EXE" run --provider fake:demo "open notepad and type hello"
check "keys go to an owner-only file" bash -c "printf 'sk-test-not-a-real-key' | '$EXE' key set openai && test \"\$(stat -c %a '$HOME_DIR/keys.json')\" = 600 && '$EXE' key delete openai"
check "app starts and exits" "$EXE" app --exit-after 3

# The X tests in the library, one per process.
T="cargo test --release --lib"
check "capture, mouse and keyboard on X" $T linux::computer::tests::drives_a_real_x_server -- --ignored --exact --test-threads=1
check "launch from .desktop and activate" $T linux::shell::tests::launches_entries_and_activates_windows -- --ignored --exact --test-threads=1
check "hotkey listener: talk and Esc twice" $T linux::hotkey::tests::live_x_listener_sees_talk_and_esc_twice -- --ignored --exact --test-threads=1
check "notch and drawings" $T linux::overlay::tests::live_x_overlay_shows_notch_and_drawings -- --ignored --exact --test-threads=1

# Push to talk end to end, with a stand-in recorder that sends silence.
FAKE="$(mktemp -d)"
cat >"$FAKE/arecord" <<'REC'
#!/bin/sh
exec head -c 64000 /dev/zero
REC
chmod +x "$FAKE/arecord"
PTT_HOME="$(mktemp -d)"
check "push to talk runs a request" env OPENDIVE_HOME="$PTT_HOME" OPENDIVE_RECORDER=arecord PATH="$FAKE:$PATH" \
  $T linux::app::tests::live_x_push_to_talk_runs_a_request -- --ignored --exact --test-threads=1

rm -rf "$HOME_DIR" "$PTT_HOME" "$FAKE"
echo "$fails failed"
[ "$fails" -eq 0 ]
