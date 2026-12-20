#!/bin/bash
# Installs the AI Hub as a macOS menu-bar app: ~/Applications/AI Hub.app.
#
#   bash tools/aihub/install-mac.sh          (from anywhere; it finds the repository by its own path)
#
#   bash tools/aihub/install-mac.sh --bundle-only  (assemble without installing)
#
# The desktop packager includes the app's fonts, resources and crate path map.
# The terminal usage reader also needs the agents helper beside the executable.
#
# The AI Hub reads the Claude login from the keychain like the headless hub always did; macOS
# may ask once to allow it (click "Always Allow"); with the local signing identity that answer
# holds across reinstalls.
set -eu
REPO=$(cd "$(dirname "$0")/../.." && pwd)
APPS="$HOME/Applications"
DEST="$APPS/AI Hub.app"
EXE=makepad-app-aihub
ID=nl.makepad.aihub
TARGET_DIR=${CARGO_TARGET_DIR:-$REPO/target}
APP="$TARGET_DIR/makepad-bundle/bundles/release/AI Hub.app"

case ${1:-} in
    ""|--bundle-only) ;;
    *) echo "usage: $0 [--bundle-only]" >&2; exit 2 ;;
esac
cd "$REPO"
CARGO_INCREMENTAL=0 cargo build --release -p cargo-makepad -p makepad-agents
"$TARGET_DIR/release/cargo-makepad" desktop bundle --agent --adhoc \
    --name="AI Hub" --identifier="$ID" --icon=apps/aihub/resources/icon_1024.png -p "$EXE"
cp "$TARGET_DIR/release/agents" "$APP/Contents/MacOS/agents"

# the stable local identity when present (tools/macos/make-signing-identity.sh), else ad-hoc;
# the nested helper first, then the bundle around it
bash "$REPO/tools/macos/sign-app.sh" "$APP/Contents/MacOS/agents" "$ID.agents"
bash "$REPO/tools/macos/sign-app.sh" "$APP" "$ID"

if [ "${1:-}" = "--bundle-only" ]; then
    echo "built $APP"
    exit 0
fi

# stop the installed copy: its recorded pid, and only if that pid runs the installed executable
PIDFILE="${MAKEPAD_HOME:-$HOME/.makepad}/ai-hub/app.pid"
if [ -f "$PIDFILE" ]; then
    PID=$(tr -dc '0-9' < "$PIDFILE")
    if [ -n "$PID" ] && [ "$(ps -p "$PID" -o comm= 2>/dev/null || true)" = "$DEST/Contents/MacOS/$EXE" ]; then
        echo "stopping the running AI Hub (pid $PID)"
        kill "$PID"
        for _ in $(seq 1 40); do
            kill -0 "$PID" 2>/dev/null || break
            sleep 0.5
        done
        if kill -0 "$PID" 2>/dev/null; then
            echo "the running AI Hub (pid $PID) did not stop; quit it from its menu-bar icon and run this again" >&2
            exit 1
        fi
    fi
fi

mkdir -p "$APPS"
if [ -e "$DEST" ]; then
    rm -rf "$HOME/Applications/AI Hub.app"
fi
ditto "$APP" "$DEST"
codesign --verify --strict "$DEST"

echo
echo "installed $DEST"
echo "start it:  open ~/Applications/\"AI Hub.app\""
echo "its icon appears in the menu bar; click it for the panel, right-click for the menu."
echo "Open at login is a switch in the panel."
