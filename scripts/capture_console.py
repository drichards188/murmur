#!/usr/bin/env python3
"""Capture a page of Chrome (on Windows or anywhere with a remote-debugging port) to JPEG
frames with CDP's Page.startScreencast. Frames and their browser timestamps go to a directory
(frames.json lists them); `scripts/make_clip.py` turns that into an mp4. Nothing is shown or
inspected here: it prints counts and exit status only.

    .venv/bin/python scripts/capture_console.py --url http://localhost:5673 --seconds 740 \
        --frames logs/recordings/hiv3-frames

Chrome is started by the caller (scripts/record_hiv3.sh does) with --remote-debugging-port.
Needs `websockets` (the project .venv has it).
"""
import argparse
import asyncio
import base64
import json
import sys
import time
import urllib.request
from pathlib import Path

import websockets


async def main(a) -> int:
    base = f"http://{a.host}:{a.cdp}"
    tabs = json.load(urllib.request.urlopen(f"{base}/json/list", timeout=5))
    pages = [t for t in tabs if t["type"] == "page" and not t["url"].startswith("devtools://")]
    if not pages:
        req = urllib.request.Request(f"{base}/json/new?about:blank", method="PUT")
        pages = [json.load(urllib.request.urlopen(req, timeout=5))]
    out = Path(a.frames)
    out.mkdir(parents=True, exist_ok=True)
    for old in out.glob("*.jpg"):
        old.unlink()
    n = 0

    async with websockets.connect(pages[0]["webSocketDebuggerUrl"], max_size=None, ping_interval=None) as ws:
        pending: dict[int, asyncio.Future] = {}
        events: asyncio.Queue = asyncio.Queue()

        async def reader():
            async for raw in ws:
                m = json.loads(raw)
                if "id" in m and m["id"] in pending:
                    pending.pop(m["id"]).set_result(m)
                elif "method" in m:
                    events.put_nowait(m)

        rd = asyncio.create_task(reader())

        async def send(method, **params):
            nonlocal n
            n += 1
            f = asyncio.get_running_loop().create_future()
            pending[n] = f
            await ws.send(json.dumps({"id": n, "method": method, "params": params}))
            m = await asyncio.wait_for(f, 60)
            if "error" in m:
                raise RuntimeError(f"{method}: {m['error']}")
            return m.get("result", {})

        await send("Page.enable")
        await send("Page.bringToFront")
        try:  # a minimized or occluded window is "hidden" and sends no frames
            wid = (await send("Browser.getWindowForTarget"))["windowId"]
            await send("Browser.setWindowBounds", windowId=wid, bounds={"windowState": "normal"})
        except RuntimeError:
            pass
        await send("Emulation.setFocusEmulationEnabled", enabled=True)
        await send("Emulation.setDeviceMetricsOverride", width=a.width, height=a.height, deviceScaleFactor=1, mobile=False)
        await send("Page.navigate", url=a.url)
        await asyncio.sleep(a.settle)
        vis = (await send("Runtime.evaluate", expression="document.visibilityState", returnByValue=True))["result"]["value"]
        print(f"page visibility: {vis}", flush=True)
        if vis != "visible":
            print("page is not visible; no frames will come", file=sys.stderr)
            return 2
        await send("Page.startScreencast", format="jpeg", quality=a.quality,
                   maxWidth=a.width, maxHeight=a.height, everyNthFrame=a.every)
        frames: list[list] = []
        t_end = time.monotonic() + a.seconds
        while time.monotonic() < t_end:
            try:
                ev = await asyncio.wait_for(events.get(), 2)
            except asyncio.TimeoutError:
                continue
            if ev["method"] != "Page.screencastFrame":
                continue
            p = ev["params"]
            await send("Page.screencastFrameAck", sessionId=p["sessionId"])
            name = f"{len(frames):06d}.jpg"
            (out / name).write_bytes(base64.b64decode(p["data"]))
            frames.append([p["metadata"]["timestamp"], name])
        await send("Page.stopScreencast")
        rd.cancel()

    (out / "frames.json").write_text(json.dumps({"frames": frames, "width": a.width, "height": a.height, "url": a.url}))
    span = frames[-1][0] - frames[0][0] if len(frames) > 1 else 0
    print(f"captured {len(frames)} frames over {span:.1f} s")
    return 0 if len(frames) > 1 else 1


if __name__ == "__main__":
    p = argparse.ArgumentParser()
    p.add_argument("--url", required=True)
    p.add_argument("--host", default="127.0.0.1")
    p.add_argument("--cdp", type=int, default=9334)
    p.add_argument("--seconds", type=float, default=740)
    p.add_argument("--frames", required=True)
    p.add_argument("--width", type=int, default=1920)
    p.add_argument("--height", type=int, default=1080)
    p.add_argument("--quality", type=int, default=85)
    p.add_argument("--every", type=int, default=2, help="keep every Nth browser frame")
    p.add_argument("--settle", type=float, default=4)
    sys.exit(asyncio.run(main(p.parse_args())))
