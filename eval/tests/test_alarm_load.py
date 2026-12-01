from eval.alarm_load import load


def _ev(t, kind, **kw):
    return {"t": t, "type": kind, **kw}


def test_counts_asks_proposals_and_waiting():
    agent = {"id": 1, "source": {"kind": "agent", "id": "a"}}
    events = [
        _ev(0, "run.started"),
        _ev(1000, "intent.created", intent=agent),
        _ev(2000, "intent.state", intent=1, to="pending_approval"),
        _ev(5000, "intent.state", intent=1, to="approved"),
        _ev(700_000, "run.started"),
    ]
    r = load(events)
    assert r["windows"][0] == {"asks": 1, "proposals": 1}
    assert r["peak_waiting"] == 1 and r["flood_share"] == 0.0
    assert len(r["windows"]) == 2


def test_empty_log():
    assert load([])["windows"] == []
