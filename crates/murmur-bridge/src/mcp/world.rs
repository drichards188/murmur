//! The world as agents read it: the facts the rules read (the decision layer's
//! `WorldSnapshot`, each fact with its observation time) plus what the console shows, every
//! value with `as_of`, `age_s` and, for vehicle facts, `stale` against the freshness limit
//! the rules apply to that vehicle's link.

use std::collections::{BTreeMap, HashMap};

use axum::http::Method;
use murmur_decide::{AgentId, Fact, Time, VehicleFacts};
use serde::Serialize;
use serde_json::{Value, json};

use super::Mcp;
use super::tools::STALE_NOTE;
use crate::clock::{self, round};
use crate::decision::snapshot::duid;
use crate::decision::DecisionError;
use crate::tasks::OpSnapshot;
use crate::vehicle::{Uid, VehicleSnapshot};

fn age(now_s: f64, t_s: f64) -> f64 {
    round((now_s - t_s).max(0.0), 1)
}

/// `{value, as_of, age_s, stale}` for one decision fact; unknown facts say so and count as
/// stale (the rules treat "not known" as a reason to fail).
fn fact<T: Serialize>(f: Option<&Fact<T>>, t: Time, limit_ms: i64) -> Value {
    match f {
        None => json!({
            "value": null, "as_of": null, "age_s": null, "stale": true,
            "note": "not known: the rules fail closed on it",
        }),
        Some(f) => {
            let age_ms = (t.0 - f.t.0).max(0);
            json!({
                "value": f.value,
                "as_of": f.t.0 as f64 / 1000.0,
                "age_s": round(age_ms as f64 / 1000.0, 1),
                "stale": age_ms > limit_ms,
            })
        }
    }
}

/// Merge `extra` fields into a fact object.
fn with(mut v: Value, extra: Value) -> Value {
    if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
        for (k, val) in e {
            o.insert(k.clone(), val.clone());
        }
    }
    v
}

#[allow(clippy::too_many_arguments)]
fn vehicle_json(
    mcp: &Mcp,
    v: &VehicleSnapshot,
    facts: Option<&VehicleFacts>,
    t: Time,
    now_wall: f64,
    op: Option<&OpSnapshot>,
    standing: Option<Value>,
) -> Value {
    let rules = mcp.decision.rules();
    let (limit_ms, _) = rules.fact_age_limit_ms(Some(v.link.expected_interval_ms));
    let identity = v.identity.as_deref();
    let id = |k: &str| identity.and_then(|i| i.0.get(k)).cloned().unwrap_or(Value::Null);
    let platform = facts.and_then(|f| f.platform.as_ref());
    // rules 34: transit beside patrol where the run's rules take one
    let tasks = crate::tasks::task_names(v.kind, rules.group_orders());
    let position = facts.and_then(|f| f.position.as_ref());
    // the link's last packet; a link that counts no packets (test doubles) falls back to
    // the heartbeat the autopilot fact rests on
    let last_rx_t = v.link.last_rx_t.or_else(|| {
        facts
            .and_then(|f| f.autopilot.as_ref())
            .map(|f| f.t.0 as f64 / 1000.0)
    });
    let link_age = last_rx_t.map(|last| age(now_wall, last));
    let lost_after = v.link.stale_after_s();
    // rules 24: an armed platform's loadout and its rounds left (only where there is one, so a
    // fleet without one reads as before)
    let loadout = mcp.decision.loadout(v.uid);
    let mut out = json!({
        "uid": v.uid,
        "sysid": v.sysid,
        "callsign": id("callsign"),
        "platform": {
            "id": id("platform"),
            "name": id("name"),
            "short": id("short"),
            "role": id("role"),
            "domain": id("domain"),
            "link": id("link"),
            "armed": platform.map(|p| p.armed),
            "cruise_mps": platform.and_then(|p| p.cruise_mps),
            "endurance_h": platform.and_then(|p| p.endurance_h),
            "min_turn_radius_m": platform.and_then(|p| p.min_turn_radius_m),
            "cruise_alt_m": id("cruise_alt_m"),
            "standin": matches!(id("sim").as_str(), Some("standin")),
            "tasks": tasks,
        },
        "autopilot": with(
            fact(facts.and_then(|f| f.autopilot.as_ref()), t, limit_ms),
            json!({ "mode": v.mode, "mav_armed": v.armed }),
        ),
        "position": with(
            fact(position, t, limit_ms),
            json!({
                "value": null,
                "lon": position.map(|p| p.value.lon),
                "lat": position.map(|p| p.value.lat),
                "alt_msl_m": v.alt_msl,
                "alt_rel_m": v.alt_rel,
                "heading_deg": v.heading,
                "groundspeed_mps": v.groundspeed,
                "airspeed_mps": v.airspeed,
            }),
        ),
        "nav": with(
            fact(facts.and_then(|f| f.nav_ready.as_ref()), t, limit_ms),
            json!({
                "value": null,
                "ready": facts.and_then(|f| f.nav_ready.as_ref()).map(|f| f.value),
                "source": facts.and_then(|f| f.nav_source.as_ref()).map(|f| f.value.as_str()),
                "gps_fix": v.gps_fix,
                "satellites": v.satellites,
                // the navigation filter flags its GPS as glitching (a jammed or spoofed fix
                // looks like this): the same fact an engagement's release reads, with its age
                "gps_glitch": fact(facts.and_then(|f| f.gps_glitch.as_ref()), t, limit_ms),
            }),
        ),
        "battery": with(
            fact(facts.and_then(|f| f.battery_pct.as_ref()), t, limit_ms),
            json!({ "value": null, "pct": facts.and_then(|f| f.battery_pct.as_ref()).map(|f| f.value) }),
        ),
        "home": with(
            fact(facts.and_then(|f| f.home.as_ref()), t, limit_ms),
            json!({
                "value": null,
                "lon": facts.and_then(|f| f.home.as_ref()).map(|f| f.value.lon),
                "lat": facts.and_then(|f| f.home.as_ref()).map(|f| f.value.lat),
            }),
        ),
        "link": {
            "last_rx_t": last_rx_t,
            "age_s": link_age,
            "lost": link_age.is_none_or(|a| a > lost_after),
            "lost_after_s": lost_after,
            "expected_interval_ms": v.link.expected_interval_ms,
            "loss_pct": v.link.loss_pct,
            "rtt_ms": v.link.rtt_ms,
        },
        "freshness_limit_s": limit_ms as f64 / 1000.0,
        "statustext": v.statustext.iter().map(|s| json!({
            "t": s.t, "age_s": age(now_wall, s.t), "severity": s.severity, "text": s.text,
        })).collect::<Vec<_>>(),
        "tracking": v.tracking,
        // while the link is silent: where the console shows the vehicle probably is. A
        // display model, not a fact; the decision core does not read it (`crate::estimate`)
        "estimate": v.estimate.as_ref().map(|e| crate::estimate::agent_view(e, now_wall)),
        "current_op": op.map(|o| json!({
            "intent_id": o.intent_id,
            "task": o.task.name(),
            "state": o.state,
            "detail": o.detail,
            "progress": o.progress,
            "since_t": o.history.last().map(|h| h.t),
        })),
    });
    if let Some(damage) = v.damage {
        out["damage"] = json!(damage);
    }
    if let Some(l) = loadout {
        out["platform"]["loadout"] = l["weapons"].clone();
    }
    // rules 30: silent, presumed lost or confirmed lost (only while it is not reporting, so a
    // reporting fleet reads as it always did)
    if let Some(s) = standing {
        out["standing"] = s;
    }
    out
}

fn vehicles(mcp: &Mcp, only: Option<&[u64]>) -> (f64, Vec<Value>) {
    let snap = mcp.decision.world_now();
    let now_wall = clock::wall();
    let now_mono = clock::mono();
    let ops: HashMap<Uid, OpSnapshot> = mcp
        .world
        .tasks
        .current_ops()
        .into_iter()
        .map(|o| (o.uid, o))
        .collect();
    let mut out = Vec::new();
    // silent vehicles carry the console's estimate too (display only, said so in the view);
    // what an estimate reads besides its vehicle is read before any vehicle's lock
    let cells: Vec<_> = mcp
        .world
        .vehicles()
        .into_iter()
        .filter(|c| only.is_none_or(|u| u.contains(&c.uid)))
        .collect();
    let links: Vec<_> = cells.iter().map(|c| c.link_snapshot(now_mono)).collect();
    let estimates = crate::estimate::FrameContext::new(&mcp.world, now_wall, &links);
    // rules 30: our vehicles' standing (none before rules 30)
    let standings = mcp.decision.node_standings();
    for (cell, link) in cells.iter().zip(links) {
        let v = cell.read(|v| {
            let mut s = v.snapshot(cell.uid, cell.sysid, link, now_mono);
            s.estimate = estimates.estimate(cell.uid, v, &s.link);
            s
        });
        let facts = snap.vehicles.get(&duid(cell.uid));
        let standing = standings.as_ref().and_then(|s| s.of(&duid(cell.uid), facts, snap.t));
        out.push(vehicle_json(
            mcp,
            &v,
            facts,
            snap.t,
            now_wall,
            ops.get(&cell.uid),
            standing,
        ));
    }
    (now_wall, out)
}

/// The facts a vehicle's view dates, by key: `stale` in the compact view names these (and
/// `gps_glitch`, the navigation filter's flag).
const DATED: [&str; 5] = ["autopilot", "position", "nav", "battery", "home"];

/// A vehicle as `get_fleet` with `compact` shows it: what changes and what a supervisor
/// picks a vehicle by, taken from the full view so the two never disagree. The platform's
/// limits, home, link figures, status texts and the silent-link estimate are left to
/// `get_vehicle` or `get_fleet` without `compact`.
fn compact_vehicle(v: &Value) -> Value {
    let mut stale: Vec<&str> = DATED
        .into_iter()
        .filter(|k| v[*k]["stale"].as_bool().unwrap_or(true))
        .collect();
    // the GPS glitch flag is a fact of its own, with its own age (an engagement's release
    // reads it): a stale flag says nothing about the fix now
    if v["nav"]["gps_glitch"]["stale"].as_bool().unwrap_or(true) {
        stale.push("gps_glitch");
    }
    let op = &v["current_op"];
    let mut out = json!({
        "uid": v["uid"],
        "callsign": v["callsign"],
        "platform": v["platform"]["id"],
        "domain": v["platform"]["domain"],
        "armed": v["platform"]["armed"],
        "mode": v["autopilot"]["mode"],
        "lon": v["position"]["lon"],
        "lat": v["position"]["lat"],
        "alt_rel_m": v["position"]["alt_rel_m"],
        "position_age_s": v["position"]["age_s"],
        "nav_ready": v["nav"]["ready"],
        "nav_source": v["nav"]["source"],
        "gps_glitch": v["nav"]["gps_glitch"]["value"],
        "battery_pct": v["battery"]["pct"],
        "link_lost": v["link"]["lost"],
        "link_age_s": v["link"]["age_s"],
        "task": if op.is_null() {
            Value::Null
        } else {
            json!({ "intent_id": op["intent_id"], "task": op["task"], "state": op["state"] })
        },
        "stale": stale,
    });
    if let Some(damage) = v.get("damage") {
        out["damage"] = damage.clone();
    }
    // rules 30: silent, presumed_lost or lost, only while it is not reporting
    if let Some(state) = v["standing"]["state"].as_str() {
        out["standing"] = json!(state);
    }
    out
}

/// `get_fleet`: every vehicle's full view, or with `compact` one short entry each.
pub fn fleet(mcp: &Mcp, only: Option<&[u64]>, compact: bool) -> Value {
    let (t, mut vehicles) = vehicles(mcp, only);
    if compact {
        vehicles = vehicles.iter().map(compact_vehicle).collect();
    }
    let rules = mcp.decision.rules();
    let note = if compact {
        format!(
            "{STALE_NOTE} compact: one entry per vehicle; stale names its facts older than \
             the vehicle's freshness limit (or not known), which the rules refuse; \
             get_vehicle (or get_fleet without compact, with uids) has the full facts and \
             each one's age"
        )
    } else {
        STALE_NOTE.to_string()
    };
    json!({
        "t": t,
        "count": vehicles.len(),
        "compact": compact,
        "freshness": {
            "max_fact_age_s": rules.max_fact_age_s,
            "fact_age_intervals": rules.fact_age_intervals,
            "note": "a vehicle's freshness limit is max_fact_age_s, or fact_age_intervals times its link's expected report interval if larger (an acoustic link reports every 20 s)",
        },
        "note": note,
        "vehicles": vehicles,
    })
}

/// `get_vehicle`.
pub fn vehicle(mcp: &Mcp, uid: u64) -> Option<Value> {
    let (t, mut vehicles) = vehicles(mcp, Some(&[uid]));
    let v = vehicles.pop()?;
    Some(json!({ "t": t, "note": STALE_NOTE, "vehicle": v }))
}

/// `get_platforms`: the catalog, read off the async runtime (it reads a file).
pub async fn platforms(mcp: &Mcp) -> Result<Value, DecisionError> {
    let world = mcp.world.clone();
    let fail = |detail: String| DecisionError {
        status: 500,
        detail,
        intent: None,
    };
    let transit = mcp.decision.rules().group_orders();
    let mut v = tokio::task::spawn_blocking(move || crate::platforms::catalog(&world, transit))
        .await
        .map_err(|e| fail(e.to_string()))?
        .map_err(fail)?;
    v["t"] = json!(clock::wall());
    v["note"] = json!(
        "Catalog limits, not telemetry. armed means the platform carries an effect (policy: \
         every task on it needs a human), not the MAVLink arm state. in_fleet lists the \
         vehicles of each type by uid."
    );
    Ok(v)
}

/// `get_areas`.
pub fn areas(mcp: &Mcp) -> Value {
    let set = mcp.decision.areas();
    let now = clock::wall();
    let mut v = json!({
        "t": now,
        "source": set.source,
        "as_of": set.loaded_t.0 as f64 / 1000.0,
        "age_s": age(now, set.loaded_t.0 as f64 / 1000.0),
        "note": "approved: where the operator has approved operations (a route leaving it needs a human). no_go: no route may enter (the geofence check fails). engagement_zone: an engagement's whole effect circle must lie inside one. no_strike: an engagement's effect circle must stay clear of every one. Polygons are rings of [lon, lat].",
        "areas": set.areas,
    });
    // rules 27: our live minefields, no-go areas for our vehicles of the domains they catch
    let fields = mcp.decision.minefields_json();
    if !fields.is_empty() {
        v["minefields"] = Value::Array(fields);
        v["minefields_note"] = json!("Our minefields, each a no-go area (danger_m round its mines) for our vehicles of the domains that set it off (targets): the route planner goes round it, the geofence refuses a route across it, and an rtl across it goes with a warning. A lay order (task lay) is decided as an engagement is.");
    }
    v
}

/// `get_identify_options`' answer as agents read it: under rules 33 its note also says what
/// `reach_m` and `standoff_m` are (the camera's even-chance identification range, the orbit 70 %
/// of it: `tracks::reach::p50_words`, at the run's watch bar); under older rules as it was.
pub fn identify_reach_note(mut v: Value, rules: &murmur_decide::RulesConfig, watch: &murmur_decide::WatchSettings) -> Value {
    if rules.scenario_settings()
        && let Some(note) = v.get("note").and_then(Value::as_str)
    {
        let more = format!(
            "{note}. reach_m is the camera's identification reach of this contact, and standoff_m the orbit's radius: {}",
            crate::tracks::reach::p50_words(watch.bar)
        );
        v["note"] = json!(more);
    }
    v
}

/// `get_policy`.
pub fn policy(mcp: &Mcp) -> Value {
    let mut out = json!({
        "t": clock::wall(),
        "note": "First matching tier wins; no match means human. An intent with any unverified check is never auto-approved. submitter_authorizes concerns human operators only: an agent's proposal in a human tier always waits in the inbox for an operator.",
        "policy": mcp.decision.policy_json(),
        // the watch settings the run decides under (docs/SCENARIO-SETTINGS.md section 3)
        "watch": mcp.decision.watch_json(),
    });
    // rules 33: a nomination's defaults where it names none, as `GET /api/policy` gives them (the
    // effect radius is the policy's from rules 33; before them the answer was as it was)
    if mcp.decision.rules().scenario_settings() {
        out["engage_defaults"] = mcp.decision.policy_api_json()["engage_defaults"].clone();
    }
    out
}

/// Age fields for an intent's JSON (`created_t` and `expires_t` are engine milliseconds).
fn intent_ages(v: &mut Value, now: f64) {
    if let Some(ms) = v["created_t"].as_i64() {
        v["age_s"] = json!(age(now, ms as f64 / 1000.0));
    }
    if let Some(ms) = v["expires_t"].as_i64() {
        v["expires_in_s"] = json!(round(ms as f64 / 1000.0 - now, 1));
    }
}

/// `get_intents`: newest first.
pub fn intents(mcp: &Mcp, agent: &AgentId, state: Option<&str>, mine: bool, limit: usize) -> Value {
    let now = clock::wall();
    let all = mcp.decision.intents_json();
    let intents: Vec<Value> = all["intents"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|i| state.is_none_or(|s| i["state"].as_str() == Some(s)))
        .filter(|i| {
            !mine
                || (i["source"]["kind"].as_str() == Some("agent")
                    && i["source"]["id"].as_str() == Some(agent.as_str()))
        })
        .take(limit)
        .cloned()
        .map(|mut i| {
            intent_ages(&mut i, now);
            // rules 34: a group order's passing member checks counted
            group_view(&mut i, false);
            i
        })
        .collect();
    // rules 33: an identify order's best own look so far against the bar (none under older rules)
    let mut intents = intents;
    let progress = mcp.decision.identify_progress(None);
    for i in &mut intents {
        if let Some(p) = i["id"].as_u64().and_then(|id| progress.get(&id)) {
            i["identify_progress"] = p.clone();
        }
    }
    json!({
        "t": now,
        "count": intents.len(),
        "audit": all["audit"],
        "note": "Newest first. An intent's checks and policy decision were computed on the facts logged with it; its state is current.",
        "intents": intents,
    })
}

/// `get_nominations`: the engagement nominations, newest first, with their state, checks,
/// preview, signatures, watch verdict, effect, stop and assessment.
pub fn nominations(mcp: &Mcp, agent: &AgentId, mine: bool, state: Option<&str>) -> Value {
    let now = clock::wall();
    let mut list: Vec<Value> = mcp
        .decision
        .nominations_json()
        .into_iter()
        .filter(|i| state.is_none_or(|s| i["state"].as_str() == Some(s)))
        .filter(|i| {
            !mine
                || (i["source"]["kind"].as_str() == Some("agent")
                    && i["source"]["id"].as_str() == Some(agent.as_str()))
        })
        .collect();
    for i in &mut list {
        intent_ages(i, now);
    }
    json!({
        "t": now,
        "count": list.len(),
        "note": "Newest first. An engagement is an abstract effect (a point, a radius, a time). It needs the human signatures listed in engage.approvers_needed by operators with engagement authority, never its proposer; after approval the picture is held every second and any change voids it. A salvo (rules 35: params.rounds above one) is one plan for several rounds: engagement.fire.salvo lists each round's flight, the round held now and why, and the rounds asked; each round is checked at its own release, a failing one is held (the plan is not voided), and any operator may cease it.",
        "nominations": list,
    })
}

/// `get_swarms` (murmur-z07i): `/api/swarms`'s summary, narrowed to `ids`, members' uids and
/// hulls only when asked for.
pub fn swarms(mcp: &Mcp, ids: Option<&[String]>, members: bool, hull: bool) -> Value {
    let all = crate::swarms::api_json(&mcp.world, mcp.decision.reserve_pct(), || mcp.decision.group_views());
    let t_ms = all["t"].as_f64().unwrap_or(0.0);
    let list: Vec<Value> = all["swarms"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| ids.is_none_or(|ids| ids.iter().any(|i| s["id"].as_str() == Some(i.as_str()))))
        .map(|s| {
            let mut s = s.clone();
            if let Some(o) = s.as_object_mut() {
                if !members {
                    o.remove("members");
                }
                if !hull {
                    o.remove("hull");
                }
            }
            s
        })
        .collect();
    json!({
        "t": t_ms / 1000.0,
        "age_s": age(clock::wall(), t_ms / 1000.0),
        "count": list.len(),
        "low_battery_below_pct": all["low_battery_below_pct"],
        "note": "A summary of the fleet's swarms, at most a second old. ready: heard, link up and navigation ready; lost_link: silent past the link's stale threshold; unheard: never heard; low_battery: below the policy's reserve. A hull is open: its first point is not repeated.",
        "swarms": list,
    })
}

/// `get_inbox`: pending approvals and alerts, each with its age.
pub fn inbox(mcp: &Mcp) -> Value {
    let now = clock::wall();
    let mut v = mcp.decision.inbox_json();
    if let Some(pending) = v["pending"].as_array_mut() {
        for i in pending {
            intent_ages(i, now);
        }
    }
    if let Some(alerts) = v["alerts"].as_array_mut() {
        for a in alerts {
            if let Some(since) = a["since_t"].as_f64() {
                a["age_s"] = json!(age(now, since));
            }
        }
    }
    // what a person alone is holding up (`decision::blocking`, only when any): how long each
    // has waited; the agent can only name it
    if let Some(items) = v["blocking"].as_array_mut() {
        for b in items {
            if let Some(since) = b["since_t"].as_f64() {
                b["waiting_s"] = json!(age(now, since));
            }
        }
    }
    v["t"] = json!(now);
    v["note"] = json!(
        "Pending intents wait for a human operator; an agent cannot decide them. Alerts are \
         derived from the current state and clear when their cause does."
    );
    v
}

/// What `get_tracks` narrows the picture to. `ids` and `near` (bd murmur-8mu3: an agent's read
/// of one track or one place, not the whole picture) narrow the lost contacts too; the
/// affiliation, domain and staleness filters, as before, only the tracks.
pub struct TrackFilter<'a> {
    pub affiliation: Option<&'a str>,
    pub domain: Option<&'a str>,
    pub include_stale: bool,
    /// Only these track ids; one the answer does not carry is listed under `missing`.
    pub ids: Option<&'a [String]>,
    /// Only tracks whose position carried to now (`predicted`) is within this many metres of
    /// this `[lon, lat]`, and lost contacts whose last fix is.
    pub near: Option<([f64; 2], f64)>,
}

impl TrackFilter<'_> {
    /// The whole picture (the resources' read).
    pub fn all() -> Self {
        TrackFilter { affiliation: None, domain: None, include_stale: true, ids: None, near: None }
    }

    fn wants_id(&self, id: &Value) -> bool {
        self.ids.is_none_or(|ids| id.as_str().is_some_and(|id| ids.iter().any(|x| x == id)))
    }

    fn wants_place(&self, at: &Value) -> bool {
        let Some(([lon, lat], r)) = self.near else {
            return true;
        };
        match at.as_array().map(|p| (p.first().and_then(Value::as_f64), p.get(1).and_then(Value::as_f64))) {
            Some((Some(x), Some(y))) => crate::geo::haversine_m(lat, lon, y, x) <= r,
            _ => false, // no position: not near anything
        }
    }
}

/// `get_tracks`: contacts that are not ours, as the bridge's own sensors see them (Phase
/// C2). The same JSON as `/api/tracks` (perception only: that endpoint never carries
/// truth), each track with `as_of`, `age_s` and `stale`, and the estimate carried to now
/// (`pos_sigma_now_m`, `confidence_now`, `predicted`), narrowed by `filter`.
pub async fn tracks(mcp: &Mcp, filter: &TrackFilter<'_>) -> Result<Value, DecisionError> {
    let (affiliation, domain, include_stale) = (filter.affiliation, filter.domain, filter.include_stale);
    // `GET /api/tracks`'s answer: the store's own (the route's handler) when there is one, not
    // serialized for the router and parsed back (a large picture's tracks, murmur-4yj)
    let v = match mcp.decision.tracks() {
        Some(store) => store.api_json(clock::wall()),
        None => mcp.api(Method::GET, "/api/tracks", None).await?,
    };
    let now = v["t"].as_f64().unwrap_or_else(clock::wall);
    // the tracker's stale time (the run's `[watch] stale_s` from rules 33) and drop time
    // (`MURMUR_TRACK_DROP_S`, logged as `track_drop_s`), as the answer gives them, else the run's
    let stale_after = v["stale_after_s"].as_f64().unwrap_or(mcp.decision.watch().stale_s);
    let drop_after = v["drop_after_s"].as_f64().unwrap_or_else(|| crate::tracks::Settings::from_env().drop_s);
    let tracks: Vec<Value> = v["tracks"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|t| filter.wants_id(&t["id"]))
        .filter(|t| affiliation.is_none_or(|a| t["affiliation"].as_str() == Some(a)))
        .filter(|t| domain.is_none_or(|d| t["domain"].as_str() == Some(d)))
        .map(|mut t| {
            let last = t["last_seen_t"].as_f64().unwrap_or(now);
            let age_s = age(now, last);
            let stale = age_s > stale_after;
            let sigma = t["pos_sigma_m"].as_f64().unwrap_or(0.0)
                + t["sigma_growth_mps"].as_f64().unwrap_or(0.0) * age_s;
            let decay = t["confidence_decay_s"].as_f64().unwrap_or(60.0).max(1.0);
            let conf = t["confidence"].as_f64().unwrap_or(0.0) * (-age_s / decay).exp();
            let predicted = match (t["position"].as_array(), t["velocity_mps"].as_array()) {
                (Some(p), Some(vel)) if p.len() == 2 && vel.len() == 2 => {
                    let (lon, lat) = (p[0].as_f64().unwrap_or(0.0), p[1].as_f64().unwrap_or(0.0));
                    let (e, n) = (vel[0].as_f64().unwrap_or(0.0), vel[1].as_f64().unwrap_or(0.0));
                    json!([
                        round(lon + e * age_s / (111_320.0 * lat.to_radians().cos()), 6),
                        round(lat + n * age_s / 111_320.0, 6),
                    ])
                }
                _ => t["position"].clone(),
            };
            t["as_of"] = json!(last);
            t["age_s"] = json!(age_s);
            t["stale"] = json!(stale);
            t["pos_sigma_now_m"] = json!(round(sigma, 1));
            t["confidence_now"] = json!(round(conf, 3));
            t["predicted"] = predicted;
            t
        })
        .filter(|t| include_stale || t["stale"] != json!(true))
        .filter(|t| filter.wants_place(&t["predicted"]))
        .collect();
    let lost: Value = if filter.ids.is_none() && filter.near.is_none() {
        v["lost"].clone()
    } else {
        Value::Array(
            v["lost"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|l| filter.wants_id(&l["id"]) && filter.wants_place(&l["position"]))
                .cloned()
                .collect(),
        )
    };
    // an id asked for that the answer does not carry: said, not an error
    let missing: Option<Vec<Value>> = filter.ids.map(|ids| {
        let carried = |id: &str| {
            tracks.iter().chain(lost.as_array().into_iter().flatten()).any(|t| t["id"].as_str() == Some(id))
        };
        let known = |id: &str| {
            v["tracks"].as_array().into_iter().flatten().chain(v["lost"].as_array().into_iter().flatten())
                .any(|t| t["id"].as_str() == Some(id))
        };
        let mut out = Vec::new();
        for id in ids {
            if carried(id) || out.iter().any(|m: &Value| m["id"].as_str() == Some(id.as_str())) {
                continue;
            }
            let why = if known(id) {
                "left out by the other filters (affiliation, domain, include_stale, near)"
            } else {
                "no such track or lost contact in the picture"
            };
            out.push(json!({ "id": id, "why": why }));
        }
        out
    });
    let mut out = json!({
        "t": now,
        "count": tracks.len(),
        "stale_after_s": stale_after,
        "note": format!("Perception only: every track is what our own platforms' sensors reported, \
                 fused by the bridge; nobody here knows what a contact really is. position \
                 is the last fix (as_of), predicted carries it along the estimated velocity \
                 to now, pos_sigma_now_m is the 1-sigma uncertainty now (it grows while \
                 unseen) and confidence_now the existence confidence now (it decays). \
                 affiliation is an estimate from identity evidence, with its confidence and \
                 reason; hostile appears only when declared (declared: by a human operator, \
                 or by the engine's hostile-act rule on an observed act against ours, with \
                 its evidence and whether an operator confirmed it); review lists the review \
                 flags in force (a track near or moving with a declared hostile is raised to \
                 suspect for review, never declared on that). \
                 identity.kind is the best classification with its confidence, the sensors \
                 that support it and any conflict (an AIS identity that does not fit what \
                 was seen, or a call that disagrees and is not yet outweighed by agreeing \
                 looks). identity.level says how specific kind is: detect, only a size class \
                 (small_air, large_surface, ...) or, seen by ESM alone, the domain (aircraft, \
                 vessel, ground_vehicle, submerged); recognise, a family (small_uas, \
                 aircraft, small_craft, large_vessel, ...); identify, a kind (unknown_uas, \
                 light_aircraft, fishing_vessel, ...) from a sensor's identification or, with \
                 none, the AIS identity's (identity.looks, where present, says which of our \
                 sensors reached which level). The confidence is that level's: small_air at \
                 0.99 is a sure size class, not an identified contact. sources lists which \
                 of our vehicles and sensors hold the track. \
                 lost lists the contacts the tracker dropped (no detection for {drop_after} s) that \
                 every engagement keep-out still counts, from their last fix (since_t), with \
                 the regions counted now; only an operator with engagement authority may \
                 accept one for an engagement."),
        "tracks": tracks,
        // rules 16: read-only, as the console shows them
        "lost": lost,
    });
    if let Some(missing) = missing {
        out["missing"] = Value::Array(missing);
    }
    Ok(out)
}

/// `get_recent_events`: newest first.
pub fn events(mcp: &Mcp, uid: Option<u64>, limit: usize) -> Value {
    let now = clock::wall();
    let events: Vec<Value> = mcp
        .decision
        .recent_events(uid, limit)
        .into_iter()
        .map(|e| {
            json!({
                "t": e.t, "age_s": age(now, e.t), "uid": e.uid, "callsign": e.callsign,
                "kind": e.kind, "text": e.text,
            })
        })
        .collect();
    json!({
        "t": now,
        "count": events.len(),
        "note": "What the audit log recorded as vehicle.event since the bridge started (the last 500), newest first: mode changes, failsafes and autopilot status text.",
        "events": events,
    })
}

/// Rules 34: an agent's view of a group order (`preview_intent`'s answer, the intent
/// `propose_intent` answers with and `get_intents` lists): a hundred members' checks are over a
/// thousand results, past what lands whole in a model's context, so unless `members` each rule's
/// passing member results are counted (`checks_folded`) and `checks` keeps the group's own results
/// (the layout's separation, the strength) and every one that did not pass. A preview's `group`
/// says the bottom line (sent now, waiting to join, left out, each with its reasons, against the
/// minimum, and whether it re-forms) and its layout by domain; every member's share and task only
/// with `members`. Display only: the decision and the log are the engine's, whole. Anything but a
/// group order is left as it is.
pub fn group_view(v: &mut Value, members: bool) {
    // a preview's `group` holds the spec and the layout; an intent's is its spec
    let preview = v["group"].get("layout").is_some();
    let spec = if preview { v["group"]["spec"].clone() } else { v["group"].clone() };
    if !spec.is_object() {
        return;
    }
    let Some(checks) = v["checks"].as_array().cloned() else { return };
    let uids: Vec<String> = v["uids"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|u| u.as_str().map(str::to_string))
        .collect();
    // each member's class from its failing results (`member`), as the console reads them
    let mut class: BTreeMap<String, &'static str> = uids.iter().map(|u| (u.clone(), "sent")).collect();
    let mut why: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut folded: BTreeMap<String, u64> = BTreeMap::new();
    let mut kept = Vec::new();
    for c in &checks {
        let (Some(uid), rule) = (c["uid"].as_str(), c["rule"].as_str().unwrap_or("?")) else {
            kept.push(c.clone());
            continue;
        };
        if c["outcome"] == "pass" {
            *folded.entry(rule.to_string()).or_default() += 1;
            if members {
                kept.push(c.clone());
            }
            continue;
        }
        kept.push(c.clone());
        if let Some(m @ ("waiting" | "excluded")) = c["member"].as_str() {
            why.entry(uid.to_string()).or_default().push(format!("{rule}: {}", c["detail"].as_str().unwrap_or("")));
            let e = class.entry(uid.to_string()).or_insert("sent");
            if m == "excluded" {
                *e = "excluded";
            } else if *e != "excluded" {
                *e = "waiting";
            }
        }
    }
    if !members {
        v["checks"] = Value::Array(kept);
        v["checks_folded"] = json!({
            "passed_by_rule": folded,
            "note": "each rule's member checks that passed, counted; checks keeps the group's own and every one that did not pass (members true: all of them)",
        });
    }
    if !preview {
        return;
    }
    let count = |k: &str| class.values().filter(|c| **c == k).count();
    let (sent, waiting, excluded) = (count("sent"), count("waiting"), count("excluded"));
    let list = |k: &str| -> Vec<Value> {
        class
            .iter()
            .filter(|(_, c)| **c == k)
            .map(|(u, _)| json!({ "uid": u, "why": why.get(u).cloned().unwrap_or_default() }))
            .collect()
    };
    let min = spec["min_members"].as_u64().unwrap_or(1) as usize;
    let reforms = spec["reform"].as_bool().unwrap_or(false);
    let layout = &v["group"]["layout"];
    let mut summary = format!("{sent} of {} would be sent now", uids.len());
    if waiting > 0 {
        summary.push_str(&format!(", {waiting} would wait to join"));
    }
    if excluded > 0 {
        summary.push_str(&format!(", {excluded} left out"));
    }
    summary.push_str(&format!(
        "; the minimum is {min}, {}; it {}",
        if sent + waiting >= min { "met" } else { "not met: the order is refused" },
        if reforms { "re-forms when members drop, inside what was approved" } else { "does not re-form" }
    ));
    if let Some(r) = layout["refused"].as_str() {
        summary.push_str(&format!("; the layout does not fit: {r}"));
    }
    let mut g = json!({
        "spec": spec,
        "summary": summary,
        "members": uids.len(),
        "sent": sent,
        "waiting": waiting,
        "excluded": excluded,
        "min_members": min,
        "meets_minimum": sent + waiting >= min,
        "reforms": reforms,
        "waiting_members": list("waiting"),
        "excluded_members": list("excluded"),
        "layout": {
            "spread": layout["spread"],
            "domains": layout.get("domains").cloned().unwrap_or(json!([])),
            "warnings": layout.get("warnings").cloned().unwrap_or(json!([])),
        },
    });
    if let Some(r) = layout.get("refused") {
        g["layout"]["refused"] = r.clone();
    }
    if members {
        g["shares"] = layout["shares"].clone();
        g["tasks"] = v["group"]["tasks"].clone();
    }
    v["group"] = g;
}
