#!/usr/bin/env bash
# Record the HIV3 salvo situation (autoplay, no AI) as a ~45 s mp4 in logs/recordings/.
#   scripts/record_hiv3.sh [record_seconds]   (beats, speeds and captions: scripts/hiv3_beats.json)
# Starts the situation detached, waits for it, drives Windows Chrome over CDP (port 9334,
# started here if nothing answers), captures, stops the stack with `make down`, assembles.
# One-time tools for assembly: uv venv logs/.rec-venv && uv pip install --python logs/.rec-venv/bin/python imageio-ffmpeg av
set -u
cd "$(dirname "$0")/.."
REC_S=${1:-240}
CDP=${CDP_PORT:-9334}; STAMP=$(date +%Y%m%d-%H%M%S)
FRAMES=logs/recordings/hiv3-frames-$STAMP; OUT=logs/recordings/hiv3-salvo-$STAMP.mp4
CHROME="/mnt/c/Program Files/Google/Chrome/Application/chrome.exe"
mkdir -p logs/recordings
stop() { make down >/dev/null 2>&1; }
trap stop EXIT

setsid nohup make situation NAME=hiv3-salvo OPERATOR=autoplay AI=none > logs/situation-hiv3.out 2>&1 < /dev/null &
.venv/bin/python scripts/wait_ready.py --port 9265 || { echo "scenario not ready"; tail -n 20 logs/situation-hiv3.out; exit 1; }

if ! curl -s -m 2 "http://127.0.0.1:$CDP/json/version" >/dev/null; then
  "$CHROME" --user-data-dir='C:\Temp\hiv3-rec-profile' --remote-debugging-port=$CDP \
    --window-size=1920,1080 --window-position=0,0 \
    --disable-backgrounding-occluded-windows --disable-renderer-backgrounding \
    --disable-background-timer-throttling --disable-features=CalculateNativeWinOcclusion \
    --app=about:blank > logs/chrome-rec.out 2>&1 &
  until curl -s -m 2 "http://127.0.0.1:$CDP/json/version" >/dev/null; do sleep 1; done
fi

.venv/bin/python scripts/capture_console.py --url http://localhost:5673 --cdp $CDP \
  --seconds "$REC_S" --frames "$FRAMES"; rc=$?
echo "capture exit $rc"
stop; trap - EXIT
[ $rc -eq 0 ] || exit $rc
SIT=$(ls -dt logs/situations/*hiv3-salvo*/ | head -1)
logs/.rec-venv/bin/python scripts/make_clip.py --frames "$FRAMES" --situation "$SIT" -o "$OUT"
