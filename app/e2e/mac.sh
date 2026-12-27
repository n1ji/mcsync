#!/bin/bash
# mcsync by n1ji, https://github.com/n1ji/mcsync
# GPL-3.0-or-later. These two lines have to stay, see NOTICE.md.
#
# Uses the installed Mac app like a person would, with a real server and a
# pretend Minecraft: start it, play, and quit with Cmd+Q.
#
#   app/e2e/mac.sh <folder with the command-line programs>
#
# Made for GitHub's machines: it presses keys, takes pictures of the whole
# screen (app/e2e/shots) and leaves an entry in the keychain.
set -euo pipefail

programs=$(cd "$1" && pwd)
app=/Applications/mcsync.app/Contents/MacOS/mcsync-app
shots=$(cd "$(dirname "$0")" && pwd)/shots
work=$(cd "$(mktemp -d)" && pwd -P)
mkdir -p "$shots"
trap 'kill $(jobs -p) 2>/dev/null || true' EXIT

step() { echo "- $1"; }
picture() { screencapture -x "$shots/$1.png"; }
fail() {
  echo "FAILED: $1"
  picture failed
  exit 1
}
is_open() { pgrep -f "$app" >/dev/null; }
press_cmd_q() {
  osascript -e "tell application \"System Events\"
    set frontmost of (first process whose unix id is $(pgrep -f "$app")) to true
    delay 1
    keystroke \"q\" using command down
  end tell"
  sleep 3
}

step "start it, and quit with Cmd+Q"
open /Applications/mcsync.app
sleep 15
is_open || fail "The app did not start."
picture mac
press_cmd_q
is_open && fail "Cmd+Q did not quit the app."

step "pair, which uses the keychain"
export MCSYNC_CONFIG_DIR="$work/config" MCSYNC_DATA_DIR="$work/data" MCSYNC_LAUNCHERS_DIR="$work"
address=127.0.0.1:18080
"$programs/mcsync-server" --data "$work/server" serve --bind "$address" &
sleep 2
new_code() { "$programs/mcsync-server" --data "$work/server" pair --url "http://$address" | grep -o 'http.*'; }
"$programs/mcsync" pair "$(new_code)"
"$programs/mcsync" packs

# The app gets a login of its own: before one program may read the keychain
# entry of another, the Mac asks a person.
code=$(new_code)
MCSYNC_DEVICE_TOKEN=$(curl -fsS "http://$address/v1/pair" --json "{\"code\":\"${code#*#}\",\"device\":\"app\"}" | jq -r .token)
export MCSYNC_DEVICE_TOKEN

step "play, with the setting for people who forget the Play button"
prism=$work/PrismLauncher
instance=$prism/instances/Test
world=$instance/minecraft/saves/Base
mkdir -p "$world"
echo "[General]" >"$prism/prismlauncher.cfg"
printf '[General]\nname=Test\n' >"$instance/instance.cfg"
echo '{"formatVersion":1,"components":[{"uid":"net.minecraft","version":"1.21.1"}]}' >"$instance/mmc-pack.json"
echo "day 1" >"$world/level.dat"
"$programs/mcsync" config set prism-dir "$prism"
"$programs/mcsync" config set auto-mode true
"$programs/mcsync" sync --launcher prism --instance Test
cp "$(command -v node)" "$work/java"
(cd "$instance/minecraft" && exec "$work/java" -e "setTimeout(() => {}, 120000)") &
minecraft=$!
"$app" &
sleep 25 # it looks for running games every 10 seconds
echo "day 2" >"$world/level.dat"

step "Cmd+Q asks first while the game is running"
press_cmd_q
is_open || fail "Cmd+Q closed the app in the middle of a game."
picture mac-playing

step "it uploads after the game, and then Cmd+Q works"
kill "$minecraft"
uploaded() { "$programs/mcsync" worlds | grep -q '"version": 2'; }
for _ in $(seq 20); do
  uploaded && break
  sleep 2
done
uploaded || fail "The world was not uploaded after the game."
sleep 5
press_cmd_q
is_open && fail "Cmd+Q did not quit the app after the upload."
echo "All good."
