"""What a run asked of the person, per 10 minutes (docs/research/console-gaps-plan.md, G2).

Read from the audit log alone, so it is the same for a live run and a replay:

- asks: intents that entered `pending_approval` (each one waits for a person);
- proposals: intents created by an agent (the AI's proposals, whether or not they needed a person);
- waiting: how many asks are open at once, sampled every second; its peak, and the share of the
  run with more than `FLOOD` open.

Alerts are not in the audit log (the bridge derives them from facts), so they are not counted
here. The thresholds are the alarm-management practice's (about 1 to 2 alarms an operator per 10
minutes on average, a flood being more than 10 in 10 minutes), from vendor decks: check against
ISA-18.2 / IEC 62682 before quoting. A model of workload, never evidence about people.

    python -m eval.alarm_load logs/audit/<run>.jsonl [more logs]
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path
from typing import Any

WINDOW_MS = 600_000
FLOOD = 10


def read(path: Path) -> list[dict[str, Any]]:
    events = []
    for line in path.read_text().splitlines():
        try:
            events.append(json.loads(line))
        except ValueError:
            continue
    return events


def load(events: list[dict[str, Any]]) -> dict[str, Any]:
    """Counts per 10-minute window and the waiting curve of one log."""
    ts = [e["t"] for e in events if isinstance(e.get("t"), int)]
    if not ts:
        return {"minutes": 0, "windows": [], "peak_waiting": 0, "flood_share": 0.0}
    t0, t1 = min(ts), max(ts)
    n = max(1, -(-(t1 - t0) // WINDOW_MS))
    asks = [0] * n
    proposals = [0] * n
    opened: dict[int, int] = {}
    spans: list[tuple[int, int]] = []

    def win(t: int) -> int:
        return min(n - 1, (t - t0) // WINDOW_MS)

    for e in events:
        kind, t = e.get("type"), e.get("t")
        if not isinstance(t, int):
            continue
        if kind == "intent.created" and e["intent"]["source"]["kind"] == "agent":
            proposals[win(t)] += 1
        elif kind == "intent.state":
            i = e["intent"]
            if e["to"] == "pending_approval":
                opened[i] = t
                asks[win(t)] += 1
            elif i in opened:
                spans.append((opened.pop(i), t))
    spans += [(s, t1) for s in opened.values()]
    # the waiting curve, one sample a second
    counts = [0] * (((t1 - t0) // 1000) + 1)
    for s, e_ in spans:
        for k in range((s - t0) // 1000, (e_ - t0) // 1000 + 1):
            counts[k] += 1
    over = sum(1 for c in counts if c > FLOOD)
    return {
        "minutes": round((t1 - t0) / 60000, 1),
        "windows": [{"asks": a, "proposals": p} for a, p in zip(asks, proposals)],
        "peak_asks_10min": max(asks),
        "peak_proposals_10min": max(proposals),
        "peak_waiting": max(counts),
        "flood_share": round(over / len(counts), 4),
        "flood_windows": sum(1 for a in asks if a > FLOOD),
    }


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("logs", nargs="+", type=Path)
    a = ap.parse_args()
    print(f"{'log':58} {'min':>6} {'asks/10m avg':>12} {'peak':>5} {'AI prop peak':>12} {'waiting peak':>12} {'time >%d waiting' % FLOOD:>16}")
    for p in a.logs:
        r = load(read(p))
        w = r["windows"]
        avg = sum(x["asks"] for x in w) / len(w) if w else 0
        print(f"{p.name[:58]:58} {r['minutes']:>6} {avg:>12.1f} {r.get('peak_asks_10min', 0):>5} {r.get('peak_proposals_10min', 0):>12} {r['peak_waiting']:>12} {r['flood_share']:>15.1%}")


if __name__ == "__main__":
    main()
