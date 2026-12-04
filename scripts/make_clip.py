#!/usr/bin/env python3
"""Assemble a screencast directory (frames.json from capture_console.py) into a 1080p mp4
with a speed and a caption per story beat (scripts/hiv3_beats.json), cut off after the last
beat. Beat times are situation seconds; the situation's own log (zero_unix) ties them to the
frames' wall-clock times. Probes the result.

    logs/.rec-venv/bin/python scripts/make_clip.py --frames logs/recordings/hiv3-frames-X \
        --situation logs/situations/situation-hiv3-salvo-X --beats scripts/hiv3_beats.json -o out.mp4

Needs imageio-ffmpeg and av in the interpreter that runs it.
"""
import argparse
import json
import subprocess
import sys
import textwrap
from pathlib import Path

FONT = "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf"


def zero_unix(sit: Path) -> float:
    for line in (sit / "situation.jsonl").read_text().splitlines():
        j = json.loads(line)
        if j.get("event") == "zero":
            return float(j["zero_unix"])
    raise SystemExit("no zero event in situation.jsonl")


def main(a) -> int:
    import av
    import imageio_ffmpeg

    ff = imageio_ffmpeg.get_ffmpeg_exe()
    d = Path(a.frames)
    fr = json.loads((d / "frames.json").read_text())["frames"]
    zero = zero_unix(Path(a.situation))
    spec = json.loads(Path(a.beats).read_text())
    work = d / "beats"
    work.mkdir(exist_ok=True)
    parts = []
    for n, b in enumerate(spec["beats"]):
        lo, hi = zero + b["from"], zero + b["to"]
        idx = [i for i, (t, _) in enumerate(fr) if lo <= t < hi]
        if len(idx) < 2:
            print(f"beat {n}: no frames in {b['from']}..{b['to']} s", file=sys.stderr)
            return 1
        lst = work / f"{n:02d}.txt"
        with lst.open("w") as f:
            for k, i in enumerate(idx):
                nxt = fr[idx[k + 1]][0] if k + 1 < len(idx) else min(hi, fr[i][0] + 0.2)
                f.write(f"file '../{fr[i][1]}'\nduration {min(max(nxt - fr[i][0], 0.001), 5):.4f}\n")
            f.write(f"file '../{fr[idx[-1]][1]}'\n")
        cap = work / f"{n:02d}.cap"
        cap.write_text("\n".join(textwrap.wrap(b["caption"], 62)))
        vf = (f"setpts=PTS/{b['speed']},fps={a.fps},scale=1920:1080:force_original_aspect_ratio=decrease,"
              "pad=1920:1080:(ow-iw)/2:(oh-ih)/2,"
              f"drawtext=fontfile={FONT}:textfile={cap}:fontsize=40:fontcolor=white:line_spacing=10:"
              "box=1:boxcolor=black@0.72:boxborderw=22:x=(w-text_w)/2:y=h-text_h-70,format=yuv420p")
        out = work / f"{n:02d}.mp4"
        rc = subprocess.run([ff, "-y", "-loglevel", "error", "-f", "concat", "-safe", "0", "-i", str(lst), "-vf", vf,
                             "-c:v", "libx264", "-preset", "medium", "-crf", "20", str(out)]).returncode
        if rc:
            print(f"beat {n}: ffmpeg exit {rc}", file=sys.stderr)
            return rc
        parts.append(out)
    cat = work / "all.txt"
    cat.write_text("".join(f"file '{p.name}'\n" for p in parts))
    out = Path(a.output)
    out.parent.mkdir(parents=True, exist_ok=True)
    rc = subprocess.run([ff, "-y", "-loglevel", "error", "-f", "concat", "-safe", "0", "-i", str(cat),
                         "-c", "copy", "-movflags", "+faststart", str(out)]).returncode
    if rc:
        return rc
    with av.open(str(out)) as c:
        s = c.streams.video[0]
        print(f"{out}  {float(c.duration) / 1e6:.1f} s  {s.codec_context.width}x{s.codec_context.height}  "
              f"{out.stat().st_size / 1e6:.1f} MB  ({len(parts)} beats)")
    return 0


if __name__ == "__main__":
    p = argparse.ArgumentParser()
    p.add_argument("--frames", required=True)
    p.add_argument("--situation", required=True)
    p.add_argument("--beats", default="scripts/hiv3_beats.json")
    p.add_argument("-o", "--output", required=True)
    p.add_argument("--fps", type=int, default=30)
    sys.exit(main(p.parse_args()))
