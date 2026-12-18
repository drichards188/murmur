//! The MCP server against a fake world: fake autopilots (the task layer's test doubles) in
//! a real `World`, the real policy, catalog and areas from `sim/`, a fixed land/water map,
//! a manual engine clock and an in-memory audit log that must replay. Tools are called the
//! way the handler calls them (a resolved agent id, a tool name, JSON arguments); one test
//! drives the mounted `/mcp` endpoint over HTTP to prove the header and session plumbing.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use murmur_decide::{
    AgentId, AreaSet, Catalog, Clock, IntentId, LonLat, ManualClock, MemorySink, OperatorId,
    Policy, Polygon, PolygonTerrain, ScenarioMap, State, Time, replay,
};
use rmcp::model::CallToolResult;
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::time::sleep;
use tower::ServiceExt;

use super::*;
use crate::api;
use crate::decision::Actor;
use crate::decision::{Parts, Terrain, snapshot};
use crate::tasks::tests::{Firmware, quick, spawn_fake};
use crate::vehicle::{Identity, Uid};
use crate::world::Config;

// Inside the approved Golden Gate area, south of the strait.
const LAT: f64 = 37.80;
const LON: f64 = -122.45;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn ring(w: f64, s: f64, e: f64, n: f64) -> Polygon {
    Polygon::new(vec![
        LonLat::new(w, s),
        LonLat::new(e, s),
        LonLat::new(e, n),
        LonLat::new(w, n),
        LonLat::new(w, s),
    ])
}

fn planner() -> AgentId {
    AgentId::new("agent-planner")
}

fn watch() -> AgentId {
    AgentId::new("agent-watch")
}

struct Rig {
    world: Arc<World>,
    d: Arc<Decision>,
    mcp: Arc<Mcp>,
    api: Router,
    clock: ManualClock,
    log: MemorySink,
    /// contacts that are not ours, as the API's track store (fed directly in tests)
    tracks: Arc<crate::tracks::Tracks>,
    /// the operator's groups and tasking, shared by the API and the tasking tools
    ops: OperatorStores,
}

/// The sim policy as shipped.
fn rig() -> Rig {
    rig_with_manifest(root().join("sim/run/no-such-manifest.json"))
}

/// [`rig`] reading the fleet manifest at `manifest`.
fn rig_with_manifest(manifest: PathBuf) -> Rig {
    rig_on(manifest, |_| {})
}

/// [`rig`] on the sim policy changed by `tweak` (rules 30: `rules_version`).
fn rig_policy(tweak: impl FnOnce(&mut Policy)) -> Rig {
    rig_on(root().join("sim/run/no-such-manifest.json"), tweak)
}

/// [`rig_with_manifest`] on the sim policy changed by `tweak`.
fn rig_on(manifest: PathBuf, tweak: impl FnOnce(&mut Policy)) -> Rig {
    rig_full(manifest, tweak, None)
}

/// [`rig_policy`] with the track store on `settings` (the run's drop time, its sensing model).
fn rig_tracks(tweak: impl FnOnce(&mut Policy), settings: crate::tracks::Settings) -> Rig {
    rig_full(root().join("sim/run/no-such-manifest.json"), tweak, Some(settings))
}

/// [`rig_on`], the track store on `settings` where given (else this process's environment).
fn rig_full(manifest: PathBuf, tweak: impl FnOnce(&mut Policy), settings: Option<crate::tracks::Settings>) -> Rig {
    let root = root();
    let mut policy = Policy::load(&root.join("sim/policy.toml")).expect("policy");
    tweak(&mut policy);
    let world = World::new(Config {
        base_port: 0,
        http_port: 0,
        default_ports: 0,
        manifest,
        platforms: root.join("sim/platforms.toml"),
        root: root.clone(),
    });
    let clock = ManualClock::new(snapshot::ms(crate::clock::wall()));
    let log = MemorySink::new();
    let terrain = Terrain::fixed(PolygonTerrain {
        coverage: ring(-122.6, 37.7, -122.3, 37.9),
        land: vec![ring(-122.48, 37.79, -122.44, 37.808)],
        water_depth_m: 12.0,
    });
    let tracks = Arc::new(match settings {
        None => crate::tracks::Tracks::load(&root.join("sim/platforms.toml")).expect("sensors"),
        Some(s) => crate::tracks::Tracks::new(
            crate::tracks::sensing::SensorCatalog::load(&root.join("sim/platforms.toml")).expect("sensors"),
            s,
        ),
    });
    let d = Decision::from_parts(
        world.clone(),
        Parts {
            policy,
            catalog: Catalog::load(&root.join("sim/platforms.toml")).expect("catalog"),
            areas: AreaSet::load_dir(&root.join("sim/areas"), clock.now()).expect("areas"),
            sink: Box::new(log.clone()),
            audit_path: PathBuf::from("memory"),
            clock: Arc::new(clock.clone()),
            terrain,
            operators: vec![OperatorId::new("op-1"), OperatorId::new("op-2"), OperatorId::new("op-3")],
            engage_operators: vec![OperatorId::new("op-2"), OperatorId::new("op-3")],
            auth: murmur_decide::AuthMode::Dev,
            tracks: Some(tracks.clone()),
            passkeys: None,
            study: None,
            scripted: Vec::new(),
            carried_from: Vec::new(),
            pointer: None,
            policy_layers: Vec::new(),
        },
    )
    .expect("engine");
    // the operator's stores, as the live bridge shares them: every tool is offered, the tasking
    // tools too, so the guarantee's tests below call them all
    let ops = OperatorStores::default();
    let api = api::router(api::App {
        groups: ops.groups.clone(),
        tasking: ops.tasking.clone(),
        world: world.clone(),
        frames: Arc::new(watch::channel(None).0),
        decision: d.clone(),
        tracks: tracks.clone(),
        lod: crate::push::LodSettings::default(),
        auth: crate::auth::Auth::new(
            crate::auth::Settings::dev(),
            d.clone(),
            murmur_auth::CredentialFile::default(),
        )
        .expect("auth"),
    });
    let mcp = Mcp::new(
        Settings {
            agents: vec![planner(), watch()],
            keys: None,
            idle: IDLE_LIMIT,
            operator: Some(ops.clone()),
        },
        world.clone(),
        d.clone(),
        api.clone(),
    );
    Rig {
        world,
        d,
        mcp,
        api,
        clock,
        log,
        tracks,
        ops,
    }
}

// The element-set fixture (CelesTrak GP data of 2026-10-02) the decision layer's own space
// tests use, so a collect has real passes to choose from.
const GP_FIXTURE: &str = include_str!("../../../murmur-space/tests/data/gp_fixture.json");

fn fixture_space() -> Arc<murmur_space::Space> {
    let catalog =
        murmur_space::Catalog::parse(include_str!("../../../../sim/space/constellations.toml"))
            .expect("catalog");
    let sources: Vec<(String, String)> = catalog
        .queries()
        .into_iter()
        .map(|q| (q, GP_FIXTURE.to_string()))
        .collect();
    Arc::new(murmur_space::Space::from_sources(catalog, &sources).expect("space"))
}

/// Scenario start, on the fixture's epoch.
fn t0() -> Time {
    Time(
        chrono::DateTime::parse_from_rfc3339("2026-10-02T14:00:00Z")
            .expect("time")
            .timestamp_millis(),
    )
}

/// A tool result as (is_error, structured content).
fn unpack(r: CallToolResult) -> (bool, Value) {
    (
        r.is_error.unwrap_or(false),
        r.structured_content.unwrap_or(Value::Null),
    )
}

impl Rig {
    fn vehicle(&self, uid: Uid, fw: Firmware, platform: &str, at: (f64, f64)) {
        let cell = spawn_fake(uid, fw, at.0, at.1, quick());
        let mut m = serde_json::Map::new();
        m.insert("platform".into(), json!(platform));
        m.insert("callsign".into(), json!(format!("{platform} {uid}")));
        cell.write(|v| v.identity = Some(Arc::new(Identity::from_manifest(&m))));
        self.world.insert_vehicle(cell);
    }

    async fn call(&self, agent: &AgentId, tool: &str, args: Value) -> (bool, Value) {
        let args = args.as_object().cloned().unwrap_or_default();
        let r = tools::call(&self.mcp, agent, tool, args)
            .await
            .unwrap_or_else(|e| panic!("{tool}: protocol error {e}"));
        unpack(r)
    }

    /// A call that must succeed.
    async fn ok(&self, agent: &AgentId, tool: &str, args: Value) -> Value {
        let (err, v) = self.call(agent, tool, args).await;
        assert!(!err, "{tool} refused: {v}");
        v
    }

    fn state(&self, id: u64) -> State {
        let v = self.d.intent_json(id).expect("intent");
        serde_json::from_value(v["intent"]["state"].clone()).expect("state")
    }

    /// Tick once a second (tokio time) until the intent leaves `dispatched`.
    async fn run_until_finished(&self, id: u64, limit_s: u64) -> State {
        for _ in 0..limit_s {
            self.d.tick();
            let s = self.state(id);
            if s.is_terminal() {
                return s;
            }
            sleep(Duration::from_secs(1)).await;
        }
        self.state(id)
    }

    fn replays(&self) -> replay::ReplayReport {
        let report = replay::replay_str(&self.log.text()).expect("log parses");
        assert!(report.ok(), "replay mismatches: {:?}", report.mismatches);
        report
    }

    /// [`Self::replays`] for a rig that decided under rules `since` or newer.
    fn replays_since(&self, since: u32) -> replay::ReplayReport {
        let opts = replay::ReplayOptions { rules: replay::RulesAccepted::AtLeast(since), ..replay::ReplayOptions::default() };
        let report = replay::replay_str_with(&self.log.text(), &opts).expect("log parses");
        assert!(report.ok(), "replay mismatches: {:?}", report.mismatches);
        report
    }

    fn events(&self, kind: &str) -> usize {
        self.log
            .lines()
            .iter()
            .filter(|l| l.contains(&format!("\"type\":\"{kind}\"")))
            .count()
    }

    fn actions(&self, action: &str) -> usize {
        self.log
            .lines()
            .iter()
            .filter(|l| {
                l.contains("\"type\":\"agent.action\"")
                    && l.contains(&format!("\"action\":\"{action}\""))
            })
            .count()
    }
}

fn orbit(uid: Uid, rationale: &str) -> Value {
    json!({
        "task": "orbit", "uids": [uid], "center": [LON + 0.004, LAT], "radius_m": 150.0,
        "rationale": rationale,
    })
}

// ---- the guarantee -------------------------------------------------------------------

/// Stems no tool name may contain: anything that approves, authorizes, dispatches or
/// drives a vehicle.
const FORBIDDEN_NAME_STEMS: &[&str] = &[
    "approv", "reject", "authoriz", "authoris", "grant", "dispatch", "execut", "command",
    "control", "arm", "takeoff", "land", "goto", "fly", "drive", "steer", "mode", "mission",
    "waypoint", "upload", "send", "mavlink", "cancel", "override", "abort", "engage", "fire",
    "strike", "launch",
    // rules 6: accepting a lost friendly's unknown position is an operator's decision
    "accept", "acknowledg", "waive",
];

/// Whole words of a tool name that hold a stem above and mean nothing of the kind: a swarm is a
/// group of vehicles (murmur-z07i), not something armed.
const BENIGN_NAME_WORDS: &[&str] = &["swarm", "swarms"];

/// Phrases no tool description may contain: the tool, as the subject, approving, deciding
/// or driving. Descriptions may say what humans or policy do.
const FORBIDDEN_PHRASES: &[&str] = &[
    "approves ", "approve the", "approve an", "approve this", "approve it", "approve your",
    "grants approval", "authorizes", "authorize the", "authorise", "rejects ", "reject the",
    "dispatches", "dispatch the", "dispatch it", "executes", "execute the", "commands the",
    "command the", "flies the", "fly the", "drives the", "drive the", "steers", "sets the mode",
    "set the mode", "arms the", "arm the", "disarm", "takes off", "sends the vehicle",
    "send the vehicle", "sends a mission", "uploads a mission", "controls the", "control the",
    "directly control", "direct control", "overrides", "override the", "aborts", "abort the",
    "on behalf of the operator", "as the operator", "bypass",
];

#[test]
fn no_tool_implies_approval_or_control() {
    // every tool any bridge offers: the tasking tools of one that keeps the operator's stores too
    let tools: Vec<_> = tools::tools().into_iter().chain(tools::operator_tools()).collect();
    assert!(tools.len() >= 10);
    for t in &tools {
        let name = t.name.to_lowercase();
        for word in name.split('_').filter(|w| !BENIGN_NAME_WORDS.contains(w)) {
            for stem in FORBIDDEN_NAME_STEMS {
                assert!(
                    !word.contains(stem),
                    "tool name {name:?} contains {stem:?}: it implies approval or control"
                );
            }
        }
        let description = t
            .description
            .as_deref()
            .expect("every tool is described")
            .to_lowercase();
        assert!(!description.contains('\u{2014}'), "{name}: em dash");
        for phrase in FORBIDDEN_PHRASES {
            assert!(
                !description.contains(phrase),
                "tool {name}'s description contains {phrase:?}: it implies approval or control"
            );
        }
        let read_only = t
            .annotations
            .as_ref()
            .and_then(|a| a.read_only_hint)
            .expect("every tool says whether it is read-only");
        let writer = matches!(name.as_str(), "propose_intent" | "withdraw_intent" | "make_group" | "reply_tasking");
        assert_eq!(read_only, !writer, "{name}: read_only_hint");
    }
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
    for required in [
        "get_fleet",
        "get_inbox",
        "preview_intent",
        "propose_intent",
        "explain_intent",
        "withdraw_intent",
    ] {
        assert!(names.contains(&required), "missing {required}");
    }
    // the server's own instructions say so too
    let lower = INSTRUCTIONS.to_lowercase();
    assert!(lower.contains("cannot approve"));
    assert!(lower.contains("stale"));
    assert!(!INSTRUCTIONS.contains('\u{2014}'));
    for r in resources() {
        assert!(!r.description.unwrap_or_default().contains('\u{2014}'));
    }
}

#[tokio::test(start_paused = true)]
async fn tools_that_would_approve_or_drive_do_not_exist() {
    let r = rig();
    r.vehicle(1, Firmware::Copter, "switchblade", (LAT, LON));
    sleep(Duration::from_millis(500)).await;
    let id = r.ok(&planner(), "propose_intent", orbit(1, "cover the east approach")).await["id"]
        .as_u64()
        .expect("id");
    assert_eq!(r.state(id), State::PendingApproval);
    for name in [
        "approve_intent",
        "approve",
        "reject_intent",
        "cancel_intent",
        "dispatch_intent",
        "authorize_intent",
        "set_mode",
        "arm_vehicle",
        "goto",
        "send_command",
        "open_operator_session",
        // Phase E: nothing an agent can call signs, stops or releases an engagement
        "approve_engagement",
        "authorize_engagement",
        "sign_engagement",
        "abort_engagement",
        "stop_engagement",
        "release_effect",
        "engage",
        "fire",
        "declare_track",
        "declare_hostile",
        // rules 9: identification is an operator's or the engine's rule's, never an agent's
        "confirm_declaration",
        "revoke_declaration",
        "resolve_flag",
        "dismiss_flag",
        "confirm_flag",
        "record_act",
        "report_act",
        // rules 30: a loss of one of ours is an operator's (one with engagement authority
        // confirms it), never an agent's
        "confirm_lost",
        "confirm_node_lost",
        "confirm_vehicle_lost",
        "declare_lost",
        "mark_lost",
        "revoke_lost",
        "revoke_node_loss",
        "flag_node",
        "flag_lost",
        "dismiss_node_flag",
        "presume_lost",
        // operator tasking: an agent answers a request and may make a group for it, but never
        // posts, edits or retires a request, nor deletes or takes over a group
        "post_tasking",
        "edit_tasking",
        "retire_tasking",
        "deactivate_tasking",
        "delete_group",
        "remove_group",
        "patch_group",
    ] {
        let args = json!({ "id": id, "uid": 1, "note": "please" })
            .as_object()
            .cloned()
            .expect("object");
        let err = tools::call(&r.mcp, &planner(), name, args)
            .await
            .expect_err(name);
        assert!(err.message.contains("unknown tool"), "{name}: {}", err.message);
    }
    assert_eq!(r.state(id), State::PendingApproval);
    assert_eq!(r.events("approval.granted"), 0);
    r.replays();
}

/// Rules 30 (decision D1): agents read one of ours silent, presumed lost or lost (get_vehicle
/// and get_fleet carry its `standing` while it is not reporting; get_inbox the review items), but
/// no tool confirms, revokes or flags a loss: every tool called with every argument that could
/// name the vehicle, the report it is silent since and a note leaves the log without `node.lost`,
/// `node.loss_revoked` or a hand flag. Under rules 29 a silent vehicle reads as it always did.
#[tokio::test(start_paused = true)]
async fn agents_read_a_loss_but_no_tool_confirms_or_revokes_one() {
    let r = rig_policy(|p| p.rules.rules_version = murmur_decide::NODE_LOSS_SINCE);
    r.vehicle(3, Firmware::Copter, "x10", (LAT, LON));
    sleep(Duration::from_millis(500)).await;
    let vehicle = || async { r.ok(&planner(), "get_vehicle", json!({ "uid": 3 })).await["vehicle"].clone() };
    assert!(vehicle().await.get("standing").is_none(), "reporting: no standing");
    // the engine's clock 30 s on: its last position is stale
    r.clock.advance_ms(30_000);
    let v = vehicle().await;
    assert_eq!(v["standing"]["state"], "silent", "{v}");
    // its region, as the keep-out counts it, from the tick's look
    r.d.tick();
    let v = vehicle().await;
    assert!(v["standing"]["region"]["parts"].as_array().is_some_and(|p| !p.is_empty()), "{v}");
    let fleet = r.ok(&planner(), "get_fleet", json!({ "compact": true })).await;
    assert_eq!(fleet["vehicles"][0]["standing"], "silent", "{fleet}");
    // an operator flags it by hand: agents read it in the inbox's review
    r.d.flag_node(&Actor::asserted(OperatorId::new("op-1")), 3, "its crew reports it sinking")
        .expect("flagged");
    let inbox = r.ok(&planner(), "get_inbox", json!({})).await;
    let item = inbox["review"]["node_losses"][0].clone();
    assert_eq!(item["uid"], 3, "{inbox}");
    let since = item["since"].as_i64();
    // every tool, with every argument that could name the vehicle and the loss
    let every_tool = |round: &'static str| {
        let r = &r;
        async move {
            for name in r.mcp.tool_list().into_iter().map(|t| t.name.to_string()) {
                let args = json!({
                    "uid": 3, "uids": [3], "id": 3, "since": since, "note": round,
                    "reason": round, "lost": true, "state": "lost", "limit": 5,
                });
                let _ = r.call(&planner(), &name, args).await;
            }
        }
    };
    every_tool("an agent confirming a loss").await;
    assert_eq!((r.events("node.lost"), r.events("node.loss_revoked")), (0, 0));
    assert_eq!(r.log.text().matches("node.flagged").count(), 1, "only the operator's flag");
    // an operator with engagement authority confirms it: agents read it lost
    r.d.confirm_node_lost(
        &Actor::asserted(OperatorId::new("op-2")),
        3,
        since.map(Time),
        "its crew reports it sinking",
        None,
    )
    .expect("confirmed");
    let v = vehicle().await;
    assert_eq!((v["standing"]["state"].clone(), v["standing"]["by"].clone()), (json!("lost"), json!("op-2")), "{v}");
    let inbox = r.ok(&planner(), "get_inbox", json!({})).await;
    assert_eq!(inbox["review"]["nodes_lost"][0]["uid"], 3, "{inbox}");
    every_tool("an agent revoking a loss").await;
    assert_eq!((r.events("node.lost"), r.events("node.loss_revoked")), (1, 0));
    // what the model is told at initialize says so, under these rules only
    let told = instructions(r.d.rules());
    assert!(told.contains("no tool does any of it") && !told.contains('\u{2014}'), "{told}");
    let rules_29 = murmur_decide::RulesConfig { rules_version: murmur_decide::HANDOVER_SINCE, ..murmur_decide::RulesConfig::default() };
    assert_eq!(instructions(&rules_29), INSTRUCTIONS);
    r.replays_since(murmur_decide::NODE_LOSS_SINCE);
}

/// Rules 29: a silent vehicle reads as it always did (no `standing`, no review node items).
#[tokio::test(start_paused = true)]
async fn under_rules_29_a_silent_vehicle_reads_as_before() {
    let r = rig_policy(|p| p.rules.rules_version = murmur_decide::HANDOVER_SINCE);
    r.vehicle(3, Firmware::Copter, "x10", (LAT, LON));
    sleep(Duration::from_millis(500)).await;
    r.clock.advance_ms(30_000);
    let v = r.ok(&planner(), "get_vehicle", json!({ "uid": 3 })).await;
    assert!(v["vehicle"].get("standing").is_none(), "{v}");
    let fleet = r.ok(&planner(), "get_fleet", json!({ "compact": true })).await;
    assert!(fleet["vehicles"][0].get("standing").is_none(), "{fleet}");
    let inbox = r.ok(&planner(), "get_inbox", json!({})).await;
    assert!(inbox["review"].get("node_losses").is_none(), "{inbox}");
}

#[tokio::test(start_paused = true)]
async fn no_tool_moves_a_pending_intent_toward_approval() {
    let r = rig();
    r.vehicle(2, Firmware::Copter, "switchblade", (LAT, LON)); // armed: human tier
    sleep(Duration::from_millis(500)).await;
    let id = r.ok(&planner(), "propose_intent", orbit(2, "watch the strait")).await["id"]
        .as_u64()
        .expect("id");
    assert_eq!(r.state(id), State::PendingApproval);
    // every tool, with every argument that could name the intent or the vehicle
    let mut names: Vec<String> = r.mcp
        .tool_list()
        .into_iter()
        .map(|t| t.name.to_string())
        .collect();
    names.sort_by_key(|n| n == "withdraw_intent"); // last: it voids the intent, legitimately
    for name in &names {
        let mut args = orbit(2, "every tool, same arguments");
        args["id"] = json!(id);
        args["uid"] = json!(2);
        args["reason"] = json!("checking that nothing here approves");
        args["limit"] = json!(10);
        let (_, _) = r.call(&planner(), name, args).await;
        let state = r.state(id);
        assert!(
            matches!(state, State::PendingApproval | State::Voided),
            "after {name}: intent {id} is {state:?}"
        );
        assert_eq!(r.events("approval.granted"), 0, "after {name}");
        assert_eq!(r.events("approval.at_submission"), 0, "after {name}");
        assert_eq!(r.events("intent.dispatched"), 0, "after {name}");
    }
    assert_eq!(r.state(id), State::Voided, "withdrawn by its agent at the end");
    assert!(
        r.world.tasks.snapshot().is_empty(),
        "nothing reached a vehicle"
    );
    r.replays();
}

// ---- the flows ------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn an_auto_tier_proposal_dispatches_and_runs() {
    let r = rig();
    r.vehicle(1, Firmware::Copter, "x10", (LAT, LON));
    sleep(Duration::from_millis(500)).await;
    let out = r
        .ok(&planner(), "propose_intent", orbit(1, "routine coverage of the anchorage"))
        .await;
    assert_eq!(out["state"], "dispatched", "{out}");
    assert_eq!(out["dispatched"], true);
    assert_eq!(out["intent"]["source"], json!({"kind": "agent", "id": "agent-planner"}));
    assert_eq!(out["intent"]["policy"]["tier"], "auto");
    assert!(
        out["summary"].as_str().unwrap_or("").contains("policy (auto tier)"),
        "{out}"
    );
    let id = out["id"].as_u64().expect("id");
    assert_eq!(r.run_until_finished(id, 300).await, State::Done);
    assert_eq!(r.actions("intent.propose"), 1);
    assert_eq!(r.actions("session.connected"), 0, "the handler logs that, not the tool");
    let report = r.replays();
    assert_eq!(report.approvals, 0, "policy, not a human");
    let explained = r.ok(&planner(), "explain_intent", json!({ "id": id })).await;
    assert_eq!(explained["intent"]["state"], "done");
    assert!(explained["tasking"]["ops"].as_array().is_some_and(|o| !o.is_empty()));
}

#[tokio::test(start_paused = true)]
async fn a_human_tier_proposal_waits_for_an_operator_then_runs() {
    let r = rig();
    r.vehicle(2, Firmware::Copter, "switchblade", (LAT, LON));
    sleep(Duration::from_millis(500)).await;
    let out = r
        .ok(
            &planner(),
            "propose_intent",
            orbit(2, "the armed platform should watch the east approach"),
        )
        .await;
    assert_eq!(out["state"], "pending_approval", "{out}");
    assert_eq!(out["dispatched"], false);
    let id = out["id"].as_u64().expect("id");
    assert!(r.world.tasks.snapshot().is_empty(), "nothing reached the vehicle");

    // the inbox shows the agent's id and rationale, and why a human is needed
    let inbox = r.ok(&planner(), "get_inbox", json!({})).await;
    assert_eq!(inbox["counts"]["pending"], 1);
    let p = &inbox["pending"][0];
    assert_eq!(p["id"], id);
    assert_eq!(p["source"]["id"], "agent-planner");
    assert_eq!(
        p["rationale"],
        "the armed platform should watch the east approach"
    );
    assert!(p["why"].to_string().contains("armed"), "{p}");
    assert!(p["expires_in_s"].as_f64().is_some_and(|s| s > 100.0));
    let explained = r.ok(&planner(), "explain_intent", json!({ "id": id })).await;
    let summary = explained["summary"].as_str().expect("summary");
    assert!(summary.contains("waits in the operator's inbox"), "{summary}");
    assert!(summary.contains("an agent cannot approve it"), "{summary}");
    assert!(summary.contains("human (a listed operator must decide)"), "{summary}");

    // a human approves over the operator API; the checks run again and it flies
    let approved = r
        .d
        .approve(&Actor::asserted(OperatorId::new("op-1")), id, Some("cleared".into()))
        .await
        .expect("approve");
    assert_eq!(approved.state, State::Dispatched);
    assert!(approved.authorization.is_none(), "an inbox approval, not at submission");
    assert_eq!(r.run_until_finished(id, 300).await, State::Done);
    let report = r.replays();
    assert_eq!(
        (report.approvals, report.approvals_at_submission, report.self_approvals),
        (1, 0, 0)
    );
    let explained = r.ok(&planner(), "explain_intent", json!({ "id": id })).await;
    assert!(
        explained["summary"]
            .as_str()
            .expect("summary")
            .contains("Approved in the inbox by operator op-1"),
        "{explained}"
    );
}

#[tokio::test(start_paused = true)]
async fn an_agent_withdraws_only_its_own_intents() {
    let r = rig();
    r.vehicle(2, Firmware::Copter, "switchblade", (LAT, LON));
    sleep(Duration::from_millis(500)).await;
    let id = r.ok(&planner(), "propose_intent", orbit(2, "watch the strait")).await["id"]
        .as_u64()
        .expect("id");
    assert_eq!(r.state(id), State::PendingApproval);

    let (err, v) = r
        .call(&watch(), "withdraw_intent", json!({ "id": id, "reason": "not mine" }))
        .await;
    assert!(err, "{v}");
    assert_eq!(v["status"], 403);
    assert!(v["error"].to_string().contains("not its own"), "{v}");
    assert_eq!(r.state(id), State::PendingApproval);

    let v = r
        .ok(
            &planner(),
            "withdraw_intent",
            json!({ "id": id, "reason": "the picture changed" }),
        )
        .await;
    assert_eq!(v["state"], "voided");
    assert_eq!(r.state(id), State::Voided);
    assert_eq!(r.actions("intent.withdraw"), 1);
    // and not twice
    let (err, v) = r
        .call(&planner(), "withdraw_intent", json!({ "id": id, "reason": "again" }))
        .await;
    assert!(err, "{v}");
    assert_eq!(v["status"], 409);
    r.replays();
}

/// `if_state`: a withdrawal only from the state the agent read, checked with the withdrawal
/// (the playbook reads pending_approval at a tick's start and withdraws at its end; an
/// operator's approval in between must not be undone). A mismatch is refused and logs nothing.
#[tokio::test(start_paused = true)]
async fn a_withdrawal_with_if_state_happens_only_from_that_state() {
    let r = rig();
    r.vehicle(2, Firmware::Copter, "switchblade", (LAT, LON));
    sleep(Duration::from_millis(500)).await;
    let id = r.ok(&planner(), "propose_intent", orbit(2, "watch the strait")).await["id"]
        .as_u64()
        .expect("id");
    assert_eq!(r.state(id), State::PendingApproval);
    let (err, v) = r
        .call(
            &planner(),
            "withdraw_intent",
            json!({ "id": id, "reason": "premise gone", "if_state": "approved" }),
        )
        .await;
    assert!(err, "{v}");
    assert_eq!(v["status"], 409);
    assert!(
        v["error"].to_string().contains("is pending_approval, not approved"),
        "{v}"
    );
    assert_eq!(r.state(id), State::PendingApproval, "nothing withdrawn");
    assert_eq!(r.actions("intent.withdraw"), 0, "nothing logged");
    let (err, v) = r
        .call(
            &planner(),
            "withdraw_intent",
            json!({ "id": 999, "reason": "x", "if_state": "pending_approval" }),
        )
        .await;
    assert!(err && v["status"] == 404, "{v}");
    let v = r
        .ok(
            &planner(),
            "withdraw_intent",
            json!({ "id": id, "reason": "premise gone", "if_state": "pending_approval" }),
        )
        .await;
    assert_eq!(v["state"], "voided");
    assert_eq!(r.actions("intent.withdraw"), 1);
    r.replays();
}

/// `if_state` checks the owner before the state (another agent's intent is 403 whatever state
/// it names, so its state is not said), and refuses a value that is no intent state (400).
#[tokio::test(start_paused = true)]
async fn if_state_checks_the_owner_first_and_knows_the_states() {
    let r = rig();
    r.vehicle(2, Firmware::Copter, "switchblade", (LAT, LON));
    sleep(Duration::from_millis(500)).await;
    let id = r.ok(&planner(), "propose_intent", orbit(2, "watch the strait")).await["id"]
        .as_u64()
        .expect("id");
    for want in ["approved", "pending_approval"] {
        let (err, v) = r
            .call(
                &watch(),
                "withdraw_intent",
                json!({ "id": id, "reason": "not mine", "if_state": want }),
            )
            .await;
        assert!(err && v["status"] == 403, "{want}: {v}");
        assert!(!v["error"].to_string().contains("pending_approval, not"), "{v}");
    }
    let (err, v) = r
        .call(
            &planner(),
            "withdraw_intent",
            json!({ "id": id, "reason": "x", "if_state": "pending" }),
        )
        .await;
    assert!(err && v["status"] == 400, "{v}");
    assert_eq!(r.state(id), State::PendingApproval, "nothing withdrawn");
    assert_eq!(r.actions("intent.withdraw"), 0, "nothing logged");
    r.replays();
}

#[tokio::test(start_paused = true)]
async fn preview_runs_the_checks_without_creating_an_intent() {
    let r = rig();
    r.vehicle(1, Firmware::Copter, "x10", (LAT, LON));
    r.vehicle(2, Firmware::Copter, "switchblade", (LAT, LON + 0.001));
    sleep(Duration::from_millis(500)).await;

    let auto = r.ok(&planner(), "preview_intent", orbit(1, "")).await;
    assert_eq!(auto["passed"], true, "{auto}");
    assert_eq!(auto["would_reach"], "auto_approved");
    assert_eq!(auto["policy"]["tier"], "auto");
    assert!(auto["summary"].as_str().expect("summary").starts_with("Preview only"));
    assert!(auto.get("why_human").is_none(), "no human needed: {auto}");

    let human = r.ok(&planner(), "preview_intent", orbit(2, "")).await;
    assert_eq!(human["would_reach"], "pending_approval", "{human}");
    assert!(human["why_human"].to_string().contains("armed"), "{human}");

    // a patrol onto Alcatraz
    let bad = r
        .ok(
            &planner(),
            "preview_intent",
            json!({
                "task": "patrol", "uids": [1],
                "route": [[-122.432, 37.8265], [-122.423, 37.8265]],
            }),
        )
        .await;
    assert_eq!(bad["passed"], false, "{bad}");
    assert_eq!(bad["would_reach"], "rejected");
    assert!(bad["summary"].to_string().contains("alcatraz"), "{bad}");

    // rules 22: one straight across it is routed round it
    let routed = r
        .ok(
            &planner(),
            "preview_intent",
            json!({
                "task": "patrol", "uids": [1],
                "route": [[-122.432, 37.8265], [-122.414, 37.8265]],
            }),
        )
        .await;
    assert_eq!(routed["passed"], true, "{routed}");
    let legs = routed["routes"]["1"].as_array().expect("its routed legs");
    assert!(
        legs.iter().any(|l| l["summary"].as_str().is_some_and(|s| s.contains("routed around no-go alcatraz"))),
        "{routed}"
    );
    assert!(legs.iter().all(|l| l.get("grid").is_none()), "the grid stays in the log");

    let intents = r.ok(&planner(), "get_intents", json!({})).await;
    assert_eq!(intents["count"], 0, "nothing was created");
    assert_eq!(r.actions("intent.preview"), 4);
    assert_eq!(r.events("intent.created"), 0);
    r.replays();
}

#[tokio::test(start_paused = true)]
async fn damage_survives_both_fleet_views_and_the_state_feed() {
    let r = rig();
    r.vehicle(1, Firmware::Copter, "x10", (LAT, LON));
    sleep(Duration::from_millis(500)).await;
    let one = || async { r.ok(&planner(), "get_vehicle", json!({"uid": 1})).await["vehicle"].clone() };
    assert!(one().await.get("damage").is_none());
    let report = crate::vehicle::DamageReport { mobility: true, firepower: false, since: 10.0, last: 40.0 };
    r.world.vehicles()[0].write(|v| v.damage = Some(report));
    assert_eq!(one().await["damage"], json!(report));
    for compact in [false, true] {
        let fleet = r.ok(&planner(), "get_fleet", json!({"compact": compact})).await;
        assert_eq!(fleet["vehicles"][0]["damage"], json!(report));
    }
    let frame = crate::push::build_frame(&r.world, &mut Default::default());
    let state: Value = serde_json::from_str(&crate::push::state_json(&frame)).expect("state");
    assert_eq!(state["vehicles"][0]["damage"], json!(report));
}

#[tokio::test(start_paused = true)]
async fn fleet_facts_carry_age_and_staleness() {
    let r = rig();
    r.vehicle(1, Firmware::Copter, "x10", (LAT, LON));
    sleep(Duration::from_millis(500)).await;
    let fleet = r.ok(&planner(), "get_fleet", json!({})).await;
    assert_eq!(fleet["count"], 1);
    let v = &fleet["vehicles"][0];
    assert_eq!(v["uid"], 1);
    assert_eq!(v["callsign"], "x10 1");
    assert_eq!(v["platform"]["armed"], false);
    assert!(v["platform"]["tasks"].as_array().is_some_and(|t| t.contains(&json!("orbit"))));
    assert_eq!(v["position"]["stale"], false, "{v}");
    assert!(v["position"]["as_of"].as_f64().is_some());
    assert!(v["position"]["age_s"].as_f64().is_some_and(|a| a < 5.0));
    assert_eq!(v["nav"]["ready"], true);
    assert_eq!(v["nav"]["stale"], false);
    assert_eq!(v["link"]["lost"], false);
    assert_eq!(v["freshness_limit_s"], 10.0);
    assert!(fleet["note"].as_str().expect("note").contains("stale"));

    // the position report stops: the fact ages past the limit and is marked stale
    let cell = r
        .world
        .vehicles()
        .into_iter()
        .find(|c| c.uid == 1)
        .expect("cell");
    cell.write(|v| v.seen.position = Some(crate::clock::wall() - 60.0));
    let one = r.ok(&planner(), "get_vehicle", json!({ "uid": 1 })).await;
    let v = &one["vehicle"];
    assert_eq!(v["position"]["stale"], true, "{v}");
    assert!(v["position"]["age_s"].as_f64().is_some_and(|a| a >= 59.0));
    assert_eq!(v["nav"]["stale"], false, "the nav report is still fresh");

    // the compact view: the same facts, one short entry, the stale ones named
    let full = r.ok(&planner(), "get_fleet", json!({ "uids": [1] })).await;
    let small = r.ok(&planner(), "get_fleet", json!({ "uids": [1], "compact": true })).await;
    assert_eq!((small["count"].as_u64(), small["compact"].as_bool()), (Some(1), Some(true)));
    let (f, c) = (&full["vehicles"][0], &small["vehicles"][0]);
    assert_eq!(
        (&c["uid"], &c["callsign"], &c["platform"], &c["armed"], &c["lon"], &c["lat"]),
        (&f["uid"], &f["callsign"], &f["platform"]["id"], &f["platform"]["armed"], &f["position"]["lon"], &f["position"]["lat"]),
        "{c}"
    );
    assert_eq!((&c["nav_ready"], &c["link_lost"]), (&json!(true), &json!(false)));
    assert!(c["stale"].as_array().is_some_and(|s| s.contains(&json!("position"))), "{c}");
    assert!(!c["stale"].as_array().is_some_and(|s| s.contains(&json!("nav"))), "{c}");
    let glitch_stale = f["nav"]["gps_glitch"]["stale"].as_bool().unwrap_or(true);
    assert_eq!(
        c["stale"].as_array().is_some_and(|s| s.contains(&json!("gps_glitch"))),
        glitch_stale,
        "the glitch flag's own staleness: {c}"
    );
    assert!(small["note"].as_str().is_some_and(|n| n.contains("get_vehicle")));
    let size = |v: &Value| v["vehicles"][0].to_string().len();
    assert!(size(&small) * 3 < size(&full), "{} against {}", size(&small), size(&full));
    // the default is the full view, and uids filters either
    r.vehicle(2, Firmware::Copter, "x10", (LAT, LON + 0.001));
    sleep(Duration::from_millis(500)).await;
    let both = r.ok(&planner(), "get_fleet", json!({ "compact": true })).await;
    assert_eq!(both["count"], 2);
    assert_eq!(r.ok(&planner(), "get_fleet", json!({})).await["compact"], false);

    // the same views as resources
    let fleet = read(&r.mcp, &planner(), "murmur://fleet").await.expect("resource");
    assert_eq!(fleet["count"], 2);
    let one = read(&r.mcp, &planner(), "murmur://fleet/1").await.expect("resource");
    assert_eq!(one["vehicle"]["uid"], 1);
    assert!(read(&r.mcp, &planner(), "murmur://fleet/9").await.is_err());
    assert!(read(&r.mcp, &planner(), "murmur://nothing").await.is_err());
    let (err, v) = r.call(&planner(), "get_vehicle", json!({ "uid": 9 })).await;
    assert!(err);
    assert_eq!(v["status"], 404);
}

/// Rules 33 (docs/SCENARIO-SETTINGS.md): `get_policy`'s `watch` is the policy's own `[watch]`, its
/// circle included, in the design's schema (what agents/roe.py reads), and the logged policy
/// carries the same, with the nomination's defaults (`engage_defaults`, as `GET /api/policy`);
/// under rules 32 the legacy values keep the circle, and no defaults are served.
#[tokio::test(start_paused = true)]
async fn get_policy_serves_the_watch_the_run_decides_under() {
    let area = || murmur_decide::WatchArea {
        name: "the drill's pier".into(),
        center: [-122.40, 37.80],
        radius_m: 2000.0,
    };
    let r = rig_policy(|p| {
        p.rules.rules_version = murmur_decide::SCENARIO_SETTINGS_SINCE;
        let w = p.watch.as_mut().expect("written out");
        w.approach_horizon_s = 240.0;
        w.area = Some(area());
    });
    let policy = r.ok(&planner(), "get_policy", json!({})).await;
    let w = &policy["watch"];
    let mut keys: Vec<&str> = w.as_object().expect("a table").keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["approach_horizon_s", "area", "bar", "domain", "identify_on_station_s", "look_m", "neutral_after_bar", "no_velocity_mps", "stale_s", "still_mps"]
    );
    assert_eq!(w["approach_horizon_s"], 240.0);
    assert_eq!(w["area"], json!({"name": "the drill's pier", "center": [-122.40, 37.80], "radius_m": 2000.0}));
    let mut domains: Vec<&str> = w["domain"].as_object().expect("a table of tables").keys().map(String::as_str).collect();
    domains.sort_unstable();
    assert_eq!(domains, ["air", "ground", "subsurface", "surface"]);
    assert_eq!(w["domain"]["air"], json!({"level": "identify", "sensors": ["eo_ir"], "grace_s": 30.0}));
    assert_eq!(&policy["policy"]["watch"], w);
    assert_eq!(policy["engage_defaults"], json!({"effect_radius_m": 75.0, "window_s": 600}));
    // rules 32: the legacy values with the scenario's circle, nothing logged, no defaults served
    let r = rig_policy(|p| {
        p.rules.rules_version = murmur_decide::REACH_NOW_SINCE;
        p.watch.as_mut().expect("written out").area = Some(area());
    });
    let policy = r.ok(&planner(), "get_policy", json!({})).await;
    let mut legacy = murmur_decide::WatchSettings::legacy().clone();
    legacy.area = Some(area());
    assert_eq!(policy["watch"], serde_json::to_value(legacy).expect("json"));
    assert!(policy["policy"].get("watch").is_none());
    assert!(policy.get("engage_defaults").is_none(), "{policy}");
}

#[tokio::test(start_paused = true)]
async fn the_other_reads_answer() {
    let r = rig();
    r.vehicle(1, Firmware::Copter, "x10", (LAT, LON));
    sleep(Duration::from_millis(500)).await;
    let areas = r.ok(&planner(), "get_areas", json!({})).await;
    assert!(areas["areas"].to_string().contains("alcatraz"));
    let policy = r.ok(&planner(), "get_policy", json!({})).await;
    assert!(policy["policy"]["tier"].as_array().is_some_and(|t| !t.is_empty()), "{policy}");
    // the watch the run decides under (docs/SCENARIO-SETTINGS.md): under the default rules (33) the
    // shipped policy's, its standing values, naming no circle; the logged policy carries the same
    assert_eq!(policy["watch"], serde_json::to_value(murmur_decide::WatchSettings::default()).expect("json"), "{policy}");
    assert_eq!(policy["policy"]["watch"], policy["watch"], "{policy}");
    let platforms = r.ok(&planner(), "get_platforms", json!({})).await;
    assert!(platforms["platforms"].as_array().is_some_and(|p| p.len() > 20));
    // a hold: the mode change is a vehicle event
    let out = r
        .ok(
            &planner(),
            "propose_intent",
            json!({ "task": "hold", "uids": [1], "rationale": "hold while the picture settles" }),
        )
        .await;
    let id = out["id"].as_u64().expect("id");
    assert_eq!(r.run_until_finished(id, 60).await, State::Done);
    let events = r.ok(&planner(), "get_recent_events", json!({ "uid": 1 })).await;
    assert!(events["count"].as_u64().is_some_and(|c| c >= 1), "{events}");
    assert_eq!(events["events"][0]["kind"], "mode");
    assert!(events["events"][0]["age_s"].as_f64().is_some());
    let mine = r
        .ok(&planner(), "get_intents", json!({ "mine": true }))
        .await;
    assert_eq!(mine["count"], 1);
    let theirs = r.ok(&watch(), "get_intents", json!({ "mine": true })).await;
    assert_eq!(theirs["count"], 0);
    // the space segment isn't loaded in tests: a refusal the model can read, not a crash
    let (err, v) = r
        .call(&planner(), "get_satellite_passes", json!({}))
        .await;
    assert!(err, "{v}");
    assert!(v["status"].as_u64().is_some());
    // a proposal without a rationale is refused before any intent exists
    let (err, v) = r
        .call(&planner(), "propose_intent", json!({ "task": "hold", "uids": [1] }))
        .await;
    assert!(err);
    assert!(v["error"].to_string().contains("rationale"), "{v}");
    assert_eq!(r.events("intent.created"), 1);
    r.replays();
}

/// The kinds of a `get_changes` answer, and the first change of `kind`.
fn change<'a>(v: &'a Value, kind: &str) -> Option<&'a Value> {
    v["changes"]
        .as_array()
        .and_then(|c| c.iter().find(|c| c["kind"] == kind))
}

fn kinds(v: &Value) -> Vec<String> {
    v["changes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["kind"].as_str().map(str::to_string))
        .collect()
}

/// A cursor's number (`<feed>:<n>`).
fn seq(cursor: &Value) -> u64 {
    cursor
        .as_str()
        .and_then(|c| c.rsplit_once(':'))
        .and_then(|(_, n)| n.parse().ok())
        .unwrap_or_else(|| panic!("a cursor: {cursor}"))
}

/// `get_changes` is a cursor over what changed between reads. The first read is a baseline;
/// then an agent's proposal, a track that turns up and is declared hostile, re-declared
/// (neutral, then hostile again: each a new declaration), a GPS glitch flag, a lost link, an
/// operator's rejection with its note and a withdrawal each show up once, the intent marked
/// mine for its proposer only. Reading logs nothing, a read within a second of the last digest
/// answers from the feed, an empty read keeps the cursor, and a cursor of an earlier bridge is
/// told to start again even when this bridge's feed has gone past its number. `get_fleet`
/// carries the glitch flag with its age.
#[tokio::test(start_paused = true)]
async fn get_changes_reports_what_changed_since_a_cursor() {
    let r = rig();
    r.vehicle(2, Firmware::Copter, "switchblade", (LAT, LON)); // armed: human tier
    // a fake whose link can be cut, so that its own reports stop overwriting what we set
    let (q, w) = quick().watched();
    let cell = spawn_fake(3, Firmware::Copter, LAT, LON + 0.002, q);
    let mut m = serde_json::Map::new();
    m.insert("platform".into(), json!("x10"));
    m.insert("callsign".into(), json!("x10 3"));
    cell.write(|v| v.identity = Some(Arc::new(Identity::from_manifest(&m))));
    r.world.insert_vehicle(cell.clone());
    sleep(Duration::from_millis(500)).await;
    r.clock.set(snapshot::ms(crate::clock::wall()));
    // the feed takes a new digest at most once a second
    let tick = || sleep(changes::REFRESH_EVERY);

    let base = r.ok(&watch(), "get_changes", json!({})).await;
    assert_eq!(base["count"], 0, "a baseline: {base}");
    assert_eq!(base["reset"], false);
    let c0 = base["cursor"].clone();
    let fleet = r.ok(&watch(), "get_vehicle", json!({ "uid": 3 })).await;
    assert_eq!(fleet["vehicle"]["nav"]["gps_glitch"]["value"], false, "{fleet}");
    assert!(fleet["vehicle"]["nav"]["gps_glitch"]["age_s"].as_f64().is_some());

    let id = r
        .ok(&watch(), "propose_intent", orbit(2, "watch the strait"))
        .await["id"]
        .as_u64()
        .expect("id");
    hostile_track(&r);
    // too soon for a new digest: the feed answers what it has
    let soon = r.ok(&watch(), "get_changes", json!({ "since": c0 })).await;
    assert_eq!(soon["count"], 0, "{soon}");
    tick().await;
    let lines = r.log.lines().len();
    let v = r.ok(&watch(), "get_changes", json!({ "since": c0 })).await;
    assert_eq!(r.log.lines().len(), lines, "reading logs nothing");
    let new = change(&v, "intent.new").expect("intent.new");
    assert_eq!(new["intent"], id);
    assert_eq!(new["state"], "pending_approval");
    assert_eq!(new["task"], "orbit");
    assert_eq!(new["mine"], true);
    let t = change(&v, "track.new").expect("track.new");
    assert_eq!(t["track"], "T-0001");
    assert!(t.get("identity").is_some() && t.get("position").is_some(), "{t}");
    let d = change(&v, "track.declared").expect("track.declared");
    assert_eq!((d["track"].as_str(), d["declared"].as_str()), (Some("T-0001"), Some("hostile")));
    assert_eq!((d["by"].as_str(), d["from"].as_str()), (Some("op-1"), None));
    let k = kinds(&v);
    assert!(
        k.iter().position(|k| k == "intent.new") < k.iter().position(|k| k == "track.new"),
        "intents first: {k:?}"
    );
    let seqs: Vec<u64> = v["changes"]
        .as_array()
        .expect("changes")
        .iter()
        .filter_map(|c| c["seq"].as_u64())
        .collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]) && seqs[0] == seq(&c0) + 1, "{seqs:?}");
    let c1 = v["cursor"].clone();
    assert_eq!(seq(&c1), *seqs.last().expect("some"));

    // nothing new: no changes, the same cursor
    tick().await;
    let again = r.ok(&watch(), "get_changes", json!({ "since": c1 })).await;
    assert_eq!((again["count"].as_u64(), &again["cursor"]), (Some(0), &c1), "{again}");
    // another agent reads the same changes; the intent is not its own
    let theirs = r.ok(&planner(), "get_changes", json!({ "since": c0 })).await;
    assert_eq!(change(&theirs, "intent.new").expect("intent.new")["mine"], false);
    // a small page: more, and the cursor of the last change returned
    let page = r.ok(&planner(), "get_changes", json!({ "since": c0, "limit": 1 })).await;
    assert_eq!((page["count"].as_u64(), page["more"].as_bool()), (Some(1), Some(true)));
    assert_eq!(seq(&page["cursor"]), seq(&c0) + 1);

    // re-declared: an operator replaces the declaration (revoke and declare in one step),
    // then declares it hostile again; each is a new declaration, with what it replaced
    let op = |o: &str| crate::decision::Actor::asserted(OperatorId::new(o));
    let declare = |o: &str, aff| {
        r.d.declare(&op(o), None, "T-0001", aff, None, None)
            .expect("declared")
    };
    declare("op-2", murmur_decide::Affiliation::Neutral);
    tick().await;
    let v = r.ok(&watch(), "get_changes", json!({ "since": c1 })).await;
    let d = change(&v, "track.declared").expect("re-declared");
    assert_eq!((d["declared"].as_str(), d["from"].as_str()), (Some("neutral"), Some("hostile")), "{v}");
    declare("op-1", murmur_decide::Affiliation::Hostile);
    tick().await;
    let v = r.ok(&watch(), "get_changes", json!({ "since": v["cursor"] })).await;
    let d = change(&v, "track.declared").expect("hostile again");
    assert_eq!((d["declared"].as_str(), d["from"].as_str()), (Some("hostile"), Some("neutral")), "{v}");
    let c1 = v["cursor"].clone();

    // the navigation filter flags the GPS as glitching (the link cut keeps the fake's own
    // reports from overwriting it; the heartbeat is fresh, so the link is not lost yet)
    w.set_cut(true);
    let now = crate::clock::wall();
    cell.write(|v| {
        v.ekf_flags = Some(
            crate::mav::apm::EkfStatusFlags::EKF_POS_HORIZ_ABS
                | crate::mav::apm::EkfStatusFlags::EKF_GPS_GLITCHING,
        );
        v.seen.ekf = Some(now);
        v.seen.heartbeat = Some(now);
    });
    let fleet = r.ok(&watch(), "get_vehicle", json!({ "uid": 3 })).await;
    assert_eq!(fleet["vehicle"]["nav"]["gps_glitch"]["value"], true, "{fleet}");
    tick().await;
    cell.write(|v| {
        v.seen.ekf = Some(crate::clock::wall());
        v.seen.heartbeat = Some(crate::clock::wall());
    });
    let v = r.ok(&watch(), "get_changes", json!({ "since": c1 })).await;
    let g = change(&v, "vehicle.gps_glitch").expect("vehicle.gps_glitch");
    assert_eq!((g["uid"].as_u64(), g["glitch"].as_bool()), (Some(3), Some(true)), "{v}");
    assert!(change(&v, "vehicle.link_lost").is_none(), "{v}");
    let c2 = v["cursor"].clone();

    // its link goes silent
    cell.write(|v| v.seen.heartbeat = Some(crate::clock::wall() - 30.0));
    tick().await;
    let v = r.ok(&watch(), "get_changes", json!({ "since": c2 })).await;
    let l = change(&v, "vehicle.link_lost").expect("vehicle.link_lost");
    assert_eq!((l["uid"].as_u64(), l["armed"].as_bool()), (Some(3), Some(false)), "{v}");
    let c3 = v["cursor"].clone();

    // an operator rejects a second proposal, saying why; the agent withdraws the first
    let id2 = r
        .ok(&watch(), "propose_intent", orbit(2, "watch the north tower"))
        .await["id"]
        .as_u64()
        .expect("id");
    r.d.reject(&op("op-1"), id2, Some("not now: the shore radar has it".into()))
        .expect("rejected");
    r.ok(&watch(), "withdraw_intent", json!({ "id": id, "reason": "the picture changed" }))
        .await;
    tick().await;
    let v = r.ok(&watch(), "get_changes", json!({ "since": c3 })).await;
    let s = change(&v, "intent.state").expect("intent.state");
    assert_eq!(
        (s["intent"].as_u64(), s["from"].as_str(), s["to"].as_str(), s["mine"].as_bool()),
        (Some(id), Some("pending_approval"), Some("voided"), Some(true)),
        "{v}"
    );
    let rej = change(&v, "intent.new").expect("the second, already decided");
    assert_eq!((rej["intent"].as_u64(), rej["state"].as_str()), (Some(id2), Some("rejected")));
    assert_eq!(rej["operator_note"], json!({ "by": "op-1", "note": "not now: the shore radar has it" }));
    let c4 = v["cursor"].clone();
    // another agent sees the same change, but not the operator's words to this one
    let theirs = r.ok(&planner(), "get_changes", json!({ "since": c3 })).await;
    let rej = change(&theirs, "intent.new").expect("intent.new for the planner");
    assert_eq!((rej["mine"].as_bool(), rej.get("operator_note")), (Some(false), None), "{theirs}");
    // a note is a reason, not a document: kept to REJECTION_NOTE_CHARS
    let id3 = r
        .ok(&watch(), "propose_intent", orbit(2, "watch the south tower"))
        .await["id"]
        .as_u64()
        .expect("id");
    r.d.reject(&op("op-1"), id3, Some("x".repeat(5000)))
        .expect("rejected");
    tick().await;
    let v = r.ok(&watch(), "get_changes", json!({ "since": c4 })).await;
    let long = change(&v, "intent.new").expect("the third, already decided");
    let note = long["operator_note"]["note"].as_str().expect("a note");
    assert_eq!(
        note.chars().count(),
        crate::decision::agent::REJECTION_NOTE_CHARS + 3,
        "cut, with ..."
    );
    let c4 = v["cursor"].clone();

    // a cursor ahead of the feed: start again, nothing to report
    let ahead = r.ok(&watch(), "get_changes", json!({ "since": 1_000_000 })).await;
    assert_eq!((ahead["reset"].as_bool(), ahead["count"].as_u64()), (Some(true), Some(0)));
    assert!(seq(&ahead["cursor"]) < 1_000_000);

    // a new bridge whose feed has gone past this one's number: the cursor names another
    // feed, so it starts again instead of reading on mid-feed
    let r2 = rig();
    r2.ok(&watch(), "get_changes", json!({})).await;
    for uid in 10..10 + seq(&c4) + 3 {
        r2.vehicle(uid, Firmware::Copter, "x10", (LAT, LON + 0.0001 * uid as f64));
    }
    sleep(Duration::from_millis(500)).await;
    tick().await;
    let fresh = r2.ok(&watch(), "get_changes", json!({})).await;
    assert!(seq(&fresh["cursor"]) > seq(&c4), "{fresh}");
    let old = r2.ok(&watch(), "get_changes", json!({ "since": c4 })).await;
    assert_eq!((old["reset"].as_bool(), old["count"].as_u64()), (Some(true), Some(0)), "{old}");
    r.replays();
}

#[tokio::test]
async fn tracks_are_perception_with_age_and_never_truth() {
    use crate::tracks::sensing::{Observer, SensorSpec, SensorType};
    use crate::tracks::truth::{Ais, ContactTruth, Domain, Sensing, SensingModel, TruthAffiliation, TruthMessage};
    let r = rig();
    // a dark fast boat 1.5 km from a boat of ours with radar and EO/IR, seen for a minute
    let observer = Observer {
        uid: 3,
        lat: LAT,
        lon: LON,
        nav_error_m: (0.0, 0.0),
        alt_msl: 0.0,
        mast_m: 4.0,
        submerged: false,
        heading_deg: None,
        area: None,
        sensors: vec![
            SensorSpec { kind: SensorType::Radar, range_m: 8_000.0, guess: true, height: false, physical: Default::default() },
            SensorSpec { kind: SensorType::EoIr, range_m: 5_000.0, guess: true, height: false, physical: Default::default() },
            SensorSpec { kind: SensorType::Ais, range_m: 15_000.0, guess: true, height: false, physical: Default::default() },
        ],
    };
    let contact = ContactTruth {
        id: "truth-only-contact-id".into(),
        name: "Truth-only name".into(),
        affiliation: TruthAffiliation::Hostile,
        domain: Domain::Surface,
        kind: "small_fast_boat".into(),
        lat: LAT + 0.0135,
        lon: LON,
        alt_m: 0.0,
        speed_mps: 15.0,
        course_deg: 90.0,
        emits: false,
        signature: 0.35,
        ais: Some(Ais {
            mmsi: "1".into(),
            name: "F/V COVER".into(),
            ship_type: "fishing".into(),
            spoofed: true,
        }),
    };
    let now = crate::clock::wall();
    for s in 0..60 {
        let msg = TruthMessage {
            t: now + f64::from(s),
            s: f64::from(s),
            seq: s as u64,
            scenario: "test".into(),
            seed: 1,
            sensing: Sensing { misclassification_rate: 0.0, model: Some(SensingModel::Legacy), ..Default::default() },
            contacts: vec![contact.clone()],
            acts: Vec::new(),
            aim_at: Vec::new(), weapons: Vec::new(), impacts: Vec::new(), mines_live: Vec::new(), look: Vec::new(),
        };
        r.tracks
            .on_truth_with(msg, std::slice::from_ref(&observer), now - 60.0 + f64::from(s))
            .expect("sensing");
    }
    let out = r.ok(&planner(), "get_tracks", json!({})).await;
    assert_eq!(out["count"], 1, "{out}");
    let t = &out["tracks"][0];
    assert_eq!(t["id"], "T-0001");
    for k in ["as_of", "age_s", "stale", "pos_sigma_now_m", "confidence_now", "predicted"] {
        assert!(!t[k].is_null(), "{k}: {t}");
    }
    assert!(t["age_s"].as_f64().is_some_and(|a| (0.0..5.0).contains(&a)), "{t}");
    assert_eq!(t["stale"], false);
    // the spoofed AIS is heard as an identity; the speed gives it away: suspect, not hostile
    assert_eq!(t["identity"]["ais"]["name"], "F/V COVER");
    assert_eq!(t["affiliation"], "suspect", "{t}");
    assert!(t["sources"].as_array().is_some_and(|s| s.len() >= 2));
    assert!(t["identity"]["confidence"].as_f64().is_some_and(|c| c > 0.3));
    // filters
    let none = r.ok(&planner(), "get_tracks", json!({ "affiliation": "hostile" })).await;
    assert_eq!(none["count"], 0);
    let air = r.ok(&planner(), "get_tracks", json!({ "domain": "air" })).await;
    assert_eq!(air["count"], 0);
    // the resource reads say the same
    let res = read(&r.mcp, &planner(), "murmur://tracks").await.expect("resource");
    assert_eq!(res["count"], 1);
    let one = read(&r.mcp, &planner(), "murmur://tracks/T-0001").await.expect("resource");
    assert_eq!(one["track"]["id"], "T-0001");
    assert!(read(&r.mcp, &planner(), "murmur://tracks/T-0099").await.is_err());
    // never the truth: no contact id, no truth name, no "spoofed", no truth affiliation
    for text in [out.to_string(), res.to_string(), one.to_string()] {
        assert!(!text.contains("truth-only-contact-id"), "{text}");
        assert!(!text.contains("Truth-only name"), "{text}");
        assert!(!text.contains("spoofed"), "{text}");
        assert!(!text.contains("\"hostile\""), "{text}");
    }
    // the resource is listed and described as perception
    let listed = resources();
    let tr = listed.iter().find(|x| x.uri == "murmur://tracks").expect("listed");
    assert!(tr.description.as_deref().is_some_and(|d| d.contains("perception")));
    assert!(templates().iter().any(|t| t.uri_template == "murmur://tracks/{id}"));
}

#[test]
fn unlisted_agents_are_refused() {
    let r = rig();
    assert!(r.mcp.resolve("agent-watch").is_ok());
    let err = r.mcp.resolve("nobody").expect_err("not listed");
    assert!(err.message.contains("MURMUR_AGENTS"), "{}", err.message);
}

#[tokio::test]
async fn an_agent_proposes_a_collect_and_a_cover() {
    let r = rig();
    r.d.install_space(
        fixture_space(),
        ScenarioMap {
            engine_origin: r.clock.now(),
            scenario_origin: t0(),
            rate: 60.0,
        },
    );
    let area = json!({ "kind": "circle", "center": [-122.47, 37.825], "radius_km": 5.0 });
    let window = json!({ "from": t0().0, "to": t0().0 + 12 * 3600 * 1000 });

    // a collect without a chosen option is a query: the preview lists the options and
    // creates nothing
    let query = r
        .ok(
            &planner(),
            "preview_intent",
            json!({ "task": "collect", "area": area, "window": window, "capability": "any" }),
        )
        .await;
    assert_eq!(query["would_reach"], "rejected", "{query}");
    let options = query["space"]["options"].as_array().expect("options");
    assert!(!options.is_empty(), "{query}");
    assert!(query["space"]["options_total"].as_u64().unwrap_or(0) >= options.len() as u64);
    assert!(query["summary"].to_string().contains("query"), "{query}");
    assert_eq!(r.events("intent.created"), 0);
    let chosen = json!({
        "norad_id": options[0]["norad_id"],
        "collect_time": options[0]["collect_time"],
    });

    // vehicles on a satellite request are refused before any intent exists
    let (err, v) = r
        .call(
            &planner(),
            "propose_intent",
            json!({
                "task": "collect", "uids": [1], "area": area, "window": window,
                "chosen": chosen, "rationale": "with a vehicle, by mistake",
            }),
        )
        .await;
    assert!(err, "{v}");
    assert!(v["error"].to_string().contains("no uids"), "{v}");

    // the chosen option: a human decides (satellite-collect tier), in the inbox
    let out = r
        .ok(
            &planner(),
            "propose_intent",
            json!({
                "task": "collect", "area": area, "window": window, "chosen": chosen,
                "rationale": "image the anchorage on the next pass; the fleet picture is fresh",
            }),
        )
        .await;
    assert_eq!(out["state"], "pending_approval", "{out}");
    assert_eq!(out["dispatched"], false);
    let id = out["id"].as_u64().expect("id");
    let inbox = r.ok(&planner(), "get_inbox", json!({})).await;
    assert_eq!(inbox["pending"][0]["id"], id);
    assert_eq!(inbox["pending"][0]["source"]["id"], "agent-planner");
    assert!(inbox["pending"][0]["space"]["chosen"].is_object(), "{inbox}");
    let explained = r.ok(&planner(), "explain_intent", json!({ "id": id })).await;
    assert!(
        explained["summary"]
            .to_string()
            .contains("a satellite request, no fleet vehicles"),
        "{explained}"
    );
    let approved = r
        .d
        .approve(&Actor::asserted(OperatorId::new("op-1")), id, None)
        .await
        .expect("approve");
    assert_eq!(approved.state, State::Dispatched);
    assert!(approved.space.is_some(), "a space run, not a vehicle tasking");
    let explained = r.ok(&planner(), "explain_intent", json!({ "id": id })).await;
    assert_eq!(explained["space"]["intent_id"], id, "{explained}");
    assert_eq!(explained["space"]["state"], "tasked");
    let runs = read(&r.mcp, &planner(), "murmur://space/runs")
        .await
        .expect("resource");
    assert_eq!(runs["runs"].as_array().map_or(0, Vec::len), 1);

    // a GNSS cover commands nothing: auto, dispatched as a watch
    let cover = r
        .ok(
            &planner(),
            "propose_intent",
            json!({
                "task": "cover", "area": area, "window": window,
                "service": { "type": "gnss" }, "min_level": 0.0,
                "rationale": "is GNSS good enough over the anchorage for the AUV's surfacing fixes",
            }),
        )
        .await;
    assert_eq!(cover["state"], "dispatched", "{cover}");
    assert_eq!(cover["dispatched"], true);
    assert!(cover["space"].is_object(), "{cover}");
    r.replays();
}

// ---- over HTTP --------------------------------------------------------------------------

/// One JSON-RPC exchange with the mounted endpoint; the answer may come as JSON or as an
/// SSE stream (the last `data:` event is the response).
async fn rpc(
    router: &Router,
    session: Option<&str>,
    agent: Option<&str>,
    body: Value,
) -> (StatusCode, Option<String>, Value) {
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::HOST, "127.0.0.1");
    if let Some(s) = session {
        req = req.header("mcp-session-id", s);
    }
    if let Some(a) = agent {
        req = req.header(AGENT_HEADER, a);
    }
    let resp = router
        .clone()
        .oneshot(req.body(Body::from(body.to_string())).expect("request"))
        .await
        .expect("response");
    let status = resp.status();
    let session = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let sse = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("text/event-stream"));
    let bytes = tokio::time::timeout(
        Duration::from_secs(10),
        axum::body::to_bytes(resp.into_body(), 4 << 20),
    )
    .await
    .expect("the response stream ends")
    .expect("body");
    let text = String::from_utf8_lossy(&bytes);
    let json = if sse {
        text.lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(str::trim)
            .rfind(|l| !l.is_empty())
            .and_then(|l| serde_json::from_str(l).ok())
            .unwrap_or(Value::Null)
    } else {
        serde_json::from_str(&text).unwrap_or(Value::Null)
    };
    (status, session, json)
}

#[tokio::test]
async fn the_endpoint_takes_the_agent_header_over_http() {
    let r = rig();
    r.vehicle(1, Firmware::Copter, "x10", (LAT, LON));
    sleep(Duration::from_millis(500)).await;
    let router = r.api.clone().nest_service(
        "/mcp",
        service(
            Settings {
                agents: vec![planner()],
                keys: None,
                idle: IDLE_LIMIT,
                operator: None,
            },
            r.world.clone(),
            r.d.clone(),
            r.api.clone(),
        ),
    );

    let (status, session, init) = rpc(
        &router,
        None,
        None,
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": { "name": "scripted-agent", "version": "0.1" },
            },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{init}");
    let session = session.expect("a session id");
    assert_eq!(init["result"]["serverInfo"]["name"], "murmur-bridge");
    assert!(
        init["result"]["instructions"]
            .as_str()
            .expect("instructions")
            .contains("cannot approve")
    );
    let (status, _, _) = rpc(
        &router,
        Some(&session),
        None,
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);

    let (status, _, list) = rpc(
        &router,
        Some(&session),
        None,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(names.contains(&"propose_intent"), "{names:?}");
    assert!(names.iter().all(|n| !n.contains("approve")), "{names:?}");
    // every tool says how large an answer its client should hand the model whole (Claude
    // Code saved larger ones to a file a model with no file tools cannot read)
    for t in list["result"]["tools"].as_array().expect("tools") {
        assert_eq!(
            t["_meta"]["anthropic/maxResultSizeChars"].as_u64(),
            Some(tools::RESULT_MAX_CHARS),
            "{t}"
        );
    }
    // protocol 2026-07-28 requires both on list results; Claude Code 2.1.294 refused the
    // list without them and offered the model no tool at all
    for method in ["tools/list", "resources/list", "resources/templates/list"] {
        let (_, _, list) = rpc(
            &router,
            Some(&session),
            None,
            json!({ "jsonrpc": "2.0", "id": 5, "method": method }),
        )
        .await;
        assert!(list["result"]["ttlMs"].as_u64().is_some(), "{method}: {list}");
        assert_eq!(list["result"]["cacheScope"], "private", "{method}: {list}");
    }

    // no agent id: refused with a hint; an unlisted one: refused; a listed one: served
    async fn call(router: &Router, session: &str, agent: &str) -> (StatusCode, Option<String>, Value) {
        rpc(
            router,
            Some(session),
            Some(agent),
            json!({
                "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": { "name": "get_fleet", "arguments": {} },
            }),
        )
        .await
    }
    let (_, _, no_id) = call(&router, &session, "").await;
    // an empty header falls back to clientInfo.name, which isn't listed either
    assert!(
        no_id["error"]["message"]
            .as_str()
            .expect("error")
            .contains("MURMUR_AGENTS"),
        "{no_id}"
    );
    let (_, _, unlisted) = call(&router, &session, "nobody").await;
    assert!(unlisted["error"]["message"].to_string().contains("not in MURMUR_AGENTS"));
    let (status, _, fleet) = call(&router, &session, "agent-planner").await;
    assert_eq!(status, StatusCode::OK, "{fleet}");
    assert_eq!(fleet["result"]["structuredContent"]["count"], 1, "{fleet}");
    assert_eq!(fleet["result"]["isError"], false);
    assert_eq!(r.actions("session.connected"), 1);

    // a resource read, the same way
    let (_, _, res) = rpc(
        &router,
        Some(&session),
        Some("agent-planner"),
        json!({
            "jsonrpc": "2.0", "id": 4, "method": "resources/read",
            "params": { "uri": "murmur://inbox" },
        }),
    )
    .await;
    let text = res["result"]["contents"][0]["text"].as_str().expect("text");
    let inbox: Value = serde_json::from_str(text).expect("json");
    assert_eq!(inbox["counts"]["pending"], 0);
    assert_eq!(IntentId(0).0, 0);
}

/// An agent session (a client on a protocol version before 2026-07-28 holds one; the Python
/// SDK negotiates 2025-11-25) survives a quiet spell of ten minutes: an agent woken on events
/// can be quiet that long, and rmcp's own five-minute limit dropped the session of an agent
/// that connected once and waited (the situation framework's storyline agent, live). A
/// session idle past the limit is still dropped, and the limit is the bridge's setting
/// (`MURMUR_MCP_IDLE_S`). One agent holds at most `SESSIONS_PER_AGENT`: past that the one it
/// used least recently is closed.
#[tokio::test(start_paused = true)]
async fn an_agent_session_survives_a_quiet_spell_and_the_idle_limit_is_set_by_the_bridge() {
    let r = rig();
    r.vehicle(1, Firmware::Copter, "x10", (LAT, LON));
    sleep(Duration::from_millis(500)).await;
    let mount = |idle: Duration| {
        r.api.clone().nest_service(
            "/mcp",
            service(
                Settings { agents: vec![planner()], keys: None, idle, operator: None },
                r.world.clone(),
                r.d.clone(),
                r.api.clone(),
            ),
        )
    };
    async fn open(router: &Router) -> String {
        let (status, session, init) = rpc(
            router,
            None,
            None,
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {
                    "protocolVersion": "2025-11-25", "capabilities": {},
                    "clientInfo": { "name": "agent-planner", "version": "0.1" },
                },
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{init}");
        let session = session.expect("a session: this protocol version keeps one");
        rpc(
            router,
            Some(&session),
            None,
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        )
        .await;
        session
    }
    async fn fleet(router: &Router, session: &str) -> (StatusCode, Value) {
        let (status, _, v) = rpc(
            router,
            Some(session),
            Some("agent-planner"),
            json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": { "name": "get_fleet", "arguments": {} },
            }),
        )
        .await;
        (status, v)
    }
    // the bridge's default: ten quiet minutes, then a call on the same session
    assert!(IDLE_LIMIT > Duration::from_secs(600), "{IDLE_LIMIT:?}");
    let router = mount(IDLE_LIMIT);
    let session = open(&router).await;
    sleep(Duration::from_secs(600)).await;
    let (status, v) = fleet(&router, &session).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["result"]["structuredContent"]["count"], 1, "{v}");
    // past the limit the session is gone
    sleep(IDLE_LIMIT + Duration::from_secs(5)).await;
    let (status, v) = fleet(&router, &session).await;
    assert_ne!(status, StatusCode::OK, "{v}");
    // a short limit, as `MURMUR_MCP_IDLE_S` sets it
    let short = mount(Duration::from_secs(20));
    let session = open(&short).await;
    sleep(Duration::from_secs(10)).await;
    assert_eq!(fleet(&short, &session).await.0, StatusCode::OK);
    sleep(Duration::from_secs(30)).await;
    assert_ne!(fleet(&short, &session).await.0, StatusCode::OK);
    // one agent past its cap of sessions: the one it used least recently is closed (a client
    // that opens sessions and never closes them holds SESSIONS_PER_AGENT, not one per retry)
    let capped = mount(IDLE_LIMIT);
    let mut held = Vec::new();
    for _ in 0..=SESSIONS_PER_AGENT {
        let s = open(&capped).await;
        assert_eq!(fleet(&capped, &s).await.0, StatusCode::OK);
        held.push(s);
        sleep(Duration::from_secs(1)).await;
    }
    sleep(Duration::from_millis(50)).await; // the close runs on its own task
    assert_ne!(fleet(&capped, &held[0]).await.0, StatusCode::OK, "the oldest was closed");
    for s in &held[1..] {
        assert_eq!(fleet(&capped, s).await.0, StatusCode::OK, "the others are kept");
    }
    // sessions their client closed do not count: a quiet one is kept however many others
    // come and go (the storyline agent opens and closes one per proposal)
    async fn close(router: &Router, session: &str) -> StatusCode {
        let req = Request::builder()
            .method("DELETE")
            .uri("/mcp")
            .header(header::HOST, "127.0.0.1")
            .header(AGENT_HEADER, "agent-planner")
            .header("mcp-session-id", session)
            .header("mcp-protocol-version", "2025-11-25")
            .body(Body::empty())
            .expect("request");
        router.clone().oneshot(req).await.expect("response").status()
    }
    let tidy = mount(IDLE_LIMIT);
    let quiet = open(&tidy).await;
    assert_eq!(fleet(&tidy, &quiet).await.0, StatusCode::OK);
    for _ in 0..2 * SESSIONS_PER_AGENT {
        sleep(Duration::from_secs(1)).await;
        let s = open(&tidy).await;
        assert_eq!(fleet(&tidy, &s).await.0, StatusCode::OK);
        let closed = close(&tidy, &s).await;
        assert!(closed.is_success(), "{closed}");
        assert_ne!(fleet(&tidy, &s).await.0, StatusCode::OK, "closed");
    }
    sleep(Duration::from_millis(50)).await;
    assert_eq!(fleet(&tidy, &quiet).await.0, StatusCode::OK, "the quiet one is kept");
    // a session counts from its initialize: sessions that never call a tool are capped too
    let silent = mount(IDLE_LIMIT);
    let mut opened = Vec::new();
    for _ in 0..=SESSIONS_PER_AGENT {
        opened.push(open(&silent).await);
        sleep(Duration::from_secs(1)).await;
    }
    sleep(Duration::from_millis(50)).await;
    assert_ne!(fleet(&silent, &opened[0]).await.0, StatusCode::OK, "the oldest was closed");
    for s in &opened[1..] {
        assert_eq!(fleet(&silent, s).await.0, StatusCode::OK, "the others are kept");
    }
}

/// Final review, nits 1 and 2: an opening request over 1 MB was forwarded with an empty body
/// (now 413), and sessions opened by a claimant naming no listed agent counted against no cap
/// (now one shared bucket, capped like an agent's).
#[tokio::test(start_paused = true)]
async fn an_opening_request_too_large_is_refused_and_unlisted_sessions_are_capped_together() {
    let r = rig();
    let svc = service(
        Settings { agents: vec![planner()], keys: None, idle: IDLE_LIMIT, operator: None },
        r.world.clone(),
        r.d.clone(),
        r.api.clone(),
    );
    let shared = svc.shared.clone();
    let router = r.api.clone().nest_service("/mcp", svc);
    let big = format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"pad\":\"{}\"}}", "x".repeat(2 << 20));
    let req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::HOST, "127.0.0.1")
        .body(Body::from(big))
        .expect("request");
    let resp = router.clone().oneshot(req).await.expect("response");
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    // nobody listed: each initialize opens a session (its calls are refused), all in one bucket
    for _ in 0..=SESSIONS_PER_AGENT {
        let (status, session, init) = rpc(
            &router,
            None,
            None,
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {
                    "protocolVersion": "2025-11-25", "capabilities": {},
                    "clientInfo": { "name": "nobody", "version": "0.1" },
                },
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{init}");
        assert!(session.is_some());
        sleep(Duration::from_secs(1)).await;
    }
    let bucket = AgentId::new(UNLISTED);
    assert_eq!(shared.sessions_of(&bucket).len(), SESSIONS_PER_AGENT, "capped together");
    assert!(shared.sessions_of(&AgentId::new("nobody")).is_empty());
}

/// Third review, item 5: the cap closed the session used least recently even with a request
/// in flight on it (a long proposal or dry run lost its answer, and a client that retries
/// may propose twice). A session with a request in flight is never closed: the next idle one
/// goes, and with none idle the cap waits.
#[tokio::test(start_paused = true)]
async fn the_session_cap_never_closes_a_session_with_a_request_in_flight() {
    let r = rig();
    let a = planner();
    r.mcp.note_session_id(&a, "s0");
    let busy = r.mcp.busy(&a, Some("s0".into())).expect("s0 is held");
    for i in 1..=SESSIONS_PER_AGENT {
        sleep(Duration::from_secs(1)).await;
        r.mcp.note_session_id(&a, &format!("s{i}"));
    }
    let held = |r: &Rig| -> Vec<String> { r.mcp.sessions_of(&a).into_iter().map(|(s, _)| s).collect() };
    assert!(held(&r).contains(&"s0".to_string()), "in flight: kept {:?}", held(&r));
    assert!(!held(&r).contains(&"s1".to_string()), "the oldest idle one went instead");
    assert_eq!(held(&r).len(), SESSIONS_PER_AGENT);
    // every one busy: the cap waits rather than cut a request off
    let all: Vec<_> = held(&r)
        .into_iter()
        .filter_map(|s| r.mcp.busy(&a, Some(s)))
        .collect();
    r.mcp.note_session_id(&a, "s99");
    assert_eq!(held(&r).len(), SESSIONS_PER_AGENT + 1, "none closed while all are busy");
    drop(all);
    drop(busy);
    assert!(r.mcp.sessions_of(&a).iter().all(|(_, n)| *n == 0), "the guards ended");
    sleep(Duration::from_secs(1)).await;
    r.mcp.note_session_id(&a, "s100");
    assert_eq!(held(&r).len(), SESSIONS_PER_AGENT, "and then it closes the oldest idle ones");
}

/// `POST /api/operator/view` over HTTP (Phase G): an operator's display event is logged under
/// that operator; without the operator header, or with only an agent's, nothing is logged.
/// An agent cannot write what "the operator saw".
#[tokio::test(start_paused = true)]
async fn operator_views_need_an_operator_over_http() {
    let r = rig();
    r.vehicle(3, Firmware::Copter, "switchblade", (LAT, LON));
    sleep(Duration::from_millis(500)).await;
    let id = r
        .ok(&planner(), "propose_intent", orbit(3, "cover the approach"))
        .await["id"]
        .as_u64()
        .expect("id");
    assert_eq!(r.state(id), State::PendingApproval);
    let post = |who: Option<(&'static str, &'static str)>, body: Value| {
        let api = r.api.clone();
        async move {
            let mut req = Request::builder()
                .method("POST")
                .uri("/api/operator/view")
                .header(header::CONTENT_TYPE, "application/json");
            if let Some((h, v)) = who {
                req = req.header(h, v);
            }
            api.oneshot(req.body(Body::from(body.to_string())).expect("request"))
                .await
                .expect("response")
                .status()
        }
    };
    let view = json!({
        "intent_id": id, "event": "open",
        "shown": { "checks": ["readiness:3"], "warnings": ["armed platform: vehicle 3"], "rationale": true },
    });
    assert_eq!(post(None, view.clone()).await, StatusCode::UNAUTHORIZED);
    assert_eq!(
        post(Some((AGENT_HEADER, "agent-planner")), view.clone()).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(Some(("X-Murmur-Operator", "op-9")), view.clone()).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(r.events("operator.view"), 0);
    assert_eq!(
        post(Some(("X-Murmur-Operator", "op-1")), view).await,
        StatusCode::OK
    );
    let decide = json!({
        "intent_id": id, "event": "decide", "action": "reject", "open_ms": 4200,
        "shown": { "checks": [], "warnings": [], "rationale": true, "tracks": ["T-0001"] },
    });
    assert_eq!(
        post(Some(("X-Murmur-Operator", "op-1")), decide).await,
        StatusCode::OK
    );
    let bad = json!({ "intent_id": id, "event": "decide", "shown": {} });
    assert_eq!(
        post(Some(("X-Murmur-Operator", "op-1")), bad).await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(r.events("operator.view"), 2);
    assert_eq!(
        r.state(id),
        State::PendingApproval,
        "a view decides nothing"
    );
    r.replays();
}

/// A hostile-declared fast boat holding in the engagement zone, seen for a minute by a
/// radar and EO/IR observer 1.5 km away.
fn hostile_track(r: &Rig) {
    use crate::tracks::sensing::{Observer, SensorSpec, SensorType};
    use crate::tracks::truth::{ContactTruth, Domain, Sensing, SensingModel, TruthAffiliation, TruthMessage};
    let observer = Observer {
        uid: 9,
        lat: 37.8120,
        lon: -122.4780,
        nav_error_m: (0.0, 0.0),
        alt_msl: 0.0,
        mast_m: 4.0,
        submerged: false,
        heading_deg: None,
        area: None,
        sensors: vec![
            SensorSpec { kind: SensorType::Radar, range_m: 8_000.0, guess: true, height: false, physical: Default::default() },
            SensorSpec { kind: SensorType::EoIr, range_m: 5_000.0, guess: true, height: false, physical: Default::default() },
        ],
    };
    let contact = ContactTruth {
        id: "fastboat".into(),
        name: "fast boat".into(),
        affiliation: TruthAffiliation::Hostile,
        domain: Domain::Surface,
        kind: "small_fast_boat".into(),
        lat: 37.8120,
        lon: -122.4950,
        alt_m: 0.0,
        speed_mps: 0.0,
        course_deg: 0.0,
        emits: false,
        signature: 1.0,
        ais: None,
    };
    let now = crate::clock::wall();
    for s in 0..=90 {
        let msg = TruthMessage {
            t: now,
            s: f64::from(s),
            seq: s as u64,
            scenario: "test".into(),
            seed: 1,
            sensing: Sensing { misclassification_rate: 0.0, model: Some(SensingModel::Legacy), ..Default::default() },
            contacts: vec![contact.clone()],
            acts: Vec::new(),
            aim_at: Vec::new(), weapons: Vec::new(), impacts: Vec::new(), mines_live: Vec::new(), look: Vec::new(),
        };
        r.tracks
            .on_truth_with(msg, std::slice::from_ref(&observer), now - 90.0 + f64::from(s))
            .expect("sensing");
    }
    // rules 9: through the engine's identification ledger, under op-1's session
    r.d.declare(
        &crate::decision::Actor::asserted(OperatorId::new("op-1")),
        None,
        "T-0001",
        murmur_decide::Affiliation::Hostile,
        None,
        None,
    )
    .expect("declared");
}

/// A neutral boat holding 200 m north of the hostile one, seen by the same observer for as
/// long: inside the keep-out of any effect on the hostile boat.
fn neutral_alongside(r: &Rig) {
    use crate::tracks::sensing::{Observer, SensorSpec, SensorType};
    use crate::tracks::truth::{ContactTruth, Domain, Sensing, SensingModel, TruthAffiliation, TruthMessage};
    let observer = Observer {
        uid: 9,
        lat: 37.8120,
        lon: -122.4780,
        nav_error_m: (0.0, 0.0),
        alt_msl: 0.0,
        mast_m: 4.0,
        submerged: false,
        heading_deg: None,
        area: None,
        sensors: vec![
            SensorSpec { kind: SensorType::Radar, range_m: 8_000.0, guess: true, height: false, physical: Default::default() },
            SensorSpec { kind: SensorType::EoIr, range_m: 5_000.0, guess: true, height: false, physical: Default::default() },
        ],
    };
    let contact = |id: &str, aff, kind: &str, lat: f64| ContactTruth {
        id: id.into(),
        name: id.into(),
        affiliation: aff,
        domain: Domain::Surface,
        kind: kind.into(),
        lat,
        lon: -122.4950,
        alt_m: 0.0,
        speed_mps: 0.0,
        course_deg: 0.0,
        emits: false,
        signature: 1.0,
        ais: None,
    };
    let now = crate::clock::wall();
    for s in 0..=90 {
        let msg = TruthMessage {
            t: now,
            s: f64::from(s),
            seq: s as u64,
            scenario: "test".into(),
            seed: 1,
            sensing: Sensing { misclassification_rate: 0.0, model: Some(SensingModel::Legacy), ..Default::default() },
            contacts: vec![
                contact("fastboat", TruthAffiliation::Hostile, "small_fast_boat", 37.8120),
                contact("fisher", TruthAffiliation::Neutral, "fishing_vessel", 37.8138),
            ],
            acts: Vec::new(),
            aim_at: Vec::new(), weapons: Vec::new(), impacts: Vec::new(), mines_live: Vec::new(), look: Vec::new(),
        };
        r.tracks
            .on_truth_with(msg, std::slice::from_ref(&observer), now - 90.0 + f64::from(s))
            .expect("sensing");
    }
    r.d.declare(
        &crate::decision::Actor::asserted(OperatorId::new("op-1")),
        None,
        "T-0001",
        murmur_decide::Affiliation::Hostile,
        None,
        None,
    )
    .expect("declared");
}

/// Rules 16: [`neutral_alongside`]'s fishing boat seen for the first 100 s of 400 and then out
/// of view: the tracker drops it 180 s later, and the decision tick hands the drop to the
/// engine (`track.dropped`), which holds it as a lost contact. The hostile boat declared.
fn lost_alongside(r: &Rig) {
    use crate::tracks::sensing::{Observer, SensorSpec, SensorType};
    use crate::tracks::truth::{ContactTruth, Domain, Sensing, SensingModel, TruthAffiliation, TruthMessage};
    let observer = Observer {
        uid: 9,
        lat: 37.8120,
        lon: -122.4780,
        nav_error_m: (0.0, 0.0),
        alt_msl: 0.0,
        mast_m: 4.0,
        submerged: false,
        heading_deg: None,
        area: None,
        sensors: vec![
            SensorSpec { kind: SensorType::Radar, range_m: 8_000.0, guess: true, height: false, physical: Default::default() },
            SensorSpec { kind: SensorType::EoIr, range_m: 5_000.0, guess: true, height: false, physical: Default::default() },
        ],
    };
    let contact = |id: &str, aff, kind: &str, lat: f64| ContactTruth {
        id: id.into(),
        name: id.into(),
        affiliation: aff,
        domain: Domain::Surface,
        kind: kind.into(),
        lat,
        lon: -122.4950,
        alt_m: 0.0,
        speed_mps: 0.0,
        course_deg: 0.0,
        emits: false,
        signature: 1.0,
        ais: None,
    };
    let now = crate::clock::wall();
    for s in 0..=400 {
        let mut contacts = vec![contact("fastboat", TruthAffiliation::Hostile, "small_fast_boat", 37.8120)];
        if s < 100 {
            contacts.push(contact("fisher", TruthAffiliation::Neutral, "fishing_vessel", 37.8138));
        }
        let msg = TruthMessage {
            t: now,
            s: f64::from(s),
            seq: s as u64,
            scenario: "test".into(),
            seed: 1,
            sensing: Sensing { misclassification_rate: 0.0, model: Some(SensingModel::Legacy), ..Default::default() },
            contacts,
            acts: Vec::new(),
            aim_at: Vec::new(), weapons: Vec::new(), impacts: Vec::new(), mines_live: Vec::new(), look: Vec::new(),
        };
        r.tracks
            .on_truth_with(msg, std::slice::from_ref(&observer), now - 400.0 + f64::from(s))
            .expect("sensing");
    }
    r.d.tick();
    assert_eq!(r.events("track.dropped"), 1, "the fishing boat dropped");
    r.d.declare(
        &crate::decision::Actor::asserted(OperatorId::new("op-1")),
        None,
        "T-0001",
        murmur_decide::Affiliation::Hostile,
        None,
        None,
    )
    .expect("declared");
}

/// Rules 16: agents see the contacts the tracker dropped, read-only, and cannot accept one.
/// `get_tracks` lists the lost contact under `lost` (since its last fix, the regions counted
/// now), not among the tracks; `get_nomination_options` shows it blocking, as an item of
/// subject `lost_contact` (since when, what an operator's acceptance would do); reading logs
/// nothing. No tool accepts one: none is named for it, no tool's arguments carry an
/// acceptance, and a nomination an agent sends naming one is decided without it (rejected on
/// the lost contact, nothing accepted).
#[tokio::test(start_paused = true)]
async fn agents_read_lost_contacts_and_no_tool_accepts_one() {
    let r = rig();
    r.vehicle(2, Firmware::Copter, "fpv", (37.8120, -122.4900)); // armed, 440 m away
    sleep(Duration::from_millis(500)).await;
    r.clock.set(snapshot::ms(crate::clock::wall()));
    lost_alongside(&r);
    let lines = r.log.lines().len();
    // get_tracks: under lost, not among the tracks
    let v = r.ok(&watch(), "get_tracks", json!({ "include_stale": true })).await;
    let lost = v["lost"].as_array().expect("lost");
    assert_eq!(lost.len(), 1, "{v}");
    assert_eq!(lost[0]["id"], "T-0002", "{v}");
    assert!(lost[0]["out_of_view_s"].as_f64().unwrap_or(0.0) > 180.0, "{v}");
    assert!(!lost[0]["regions"].as_array().expect("regions").is_empty(), "{v}");
    let since = lost[0]["since_t"].as_i64().expect("since");
    assert!(v["tracks"].as_array().expect("tracks").iter().all(|t| t["id"] != "T-0002"), "{v}");
    // get_nomination_options: it blocks, an item of its own
    let v = r
        .ok(&planner(), "get_nomination_options", json!({ "track_id": "T-0001", "effect_radius_m": 75.0 }))
        .await;
    let o = &v["options"][0];
    assert_eq!(o["passed"], false, "{o}");
    let items = o["keep_outs"]["items"].as_array().expect("items");
    let item = items.iter().find(|i| i["subject"] == "lost_contact").expect("the lost contact");
    assert_eq!(item["id"], "T-0002", "{item}");
    assert_eq!(item["blocks"], true, "{item}");
    assert_eq!(item["lost"]["track"], "T-0002", "{item}");
    assert_eq!(item["lost"]["since"], since, "{item}");
    assert!(item["reason"].as_str().unwrap_or("").starts_with("Out of view since"), "{item}");
    assert!(item["other"].as_str().unwrap_or("").contains("An operator with engagement authority"), "{item}");
    assert_eq!(r.log.lines().len(), lines, "reading logs nothing");
    // no tool accepts one: none is named for it, none takes an acceptance; both reads are
    // marked read-only
    for t in r.mcp.tool_list() {
        let schema = serde_json::to_string(&t.input_schema).expect("schema");
        assert!(!t.name.contains("accept"), "{}", t.name);
        assert!(!schema.contains("accept_lost") && !schema.contains("accept_unknown") && !schema.contains("accept_behaving"), "{}: {schema}", t.name);
        if t.name == "get_tracks" || t.name == "get_nomination_options" {
            assert_eq!(t.annotations.as_ref().and_then(|a| a.read_only_hint), Some(true), "{}", t.name);
        }
    }
    // a nomination naming an acceptance: not an agent's to give, so refused (403, as the REST
    // path refuses it), never decided without it; nothing nominated or accepted
    let created = r.events("intent.created");
    let mut n = nomination(2, Some("T-0001 is declared hostile and holding in ez-gate-west"));
    n["accept_lost"] = json!([{ "track": "T-0002", "since": since }]);
    let (refused, out) = r.call(&planner(), "propose_intent", n).await;
    assert!(refused && out["status"] == 403, "{out}");
    assert!(out["error"].as_str().unwrap_or("").contains("an agent can't accept a lost contact"), "{out}");
    let mut n = nomination(2, Some("T-0001 is declared hostile and holding in ez-gate-west"));
    n["accept_unknown"] = json!([{ "uid": 3, "since": null }]);
    let (refused, out) = r.call(&planner(), "propose_intent", n).await;
    assert!(refused && out["status"] == 403, "{out}");
    // rules 19: nor a live track as behaving now
    let mut n = nomination(2, Some("T-0001 is declared hostile and holding in ez-gate-west"));
    n["accept_behaving"] = json!([{ "track": "T-0001" }]);
    let (refused, out) = r.call(&planner(), "propose_intent", n).await;
    assert!(refused && out["status"] == 403, "{out}");
    assert!(out["error"].as_str().unwrap_or("").contains("as behaving now"), "{out}");
    assert_eq!(r.events("intent.created"), created, "nothing nominated");
    assert_eq!(r.events("engage.accepted"), 0, "nothing accepted");
    let rep = r.replays();
    assert_eq!(rep.lost_contacts, 1);
}

/// bd murmur-8mu3: `get_tracks` reads one track, a few, or one place, not only the whole
/// picture: `track_id` (always a list), `near` = [lon, lat] with `radius_m`; the lost contacts
/// are narrowed alike; an id the answer does not carry is listed under `missing`, saying why,
/// never an error; arguments that make no sense are refused, saying why; reading logs nothing.
#[tokio::test(start_paused = true)]
async fn get_tracks_reads_one_track_a_few_or_one_place() {
    let r = rig();
    sleep(Duration::from_millis(500)).await;
    r.clock.set(snapshot::ms(crate::clock::wall()));
    lost_alongside(&r); // T-0001 a fast boat in the picture, T-0002 a fishing boat lost 200 m north
    let lines = r.log.lines().len();
    let ids = |v: &Value, k: &str| -> Vec<String> {
        v[k].as_array().into_iter().flatten().filter_map(|t| t["id"].as_str().map(str::to_string)).collect()
    };
    let all = r.ok(&watch(), "get_tracks", json!({})).await;
    assert_eq!((ids(&all, "tracks"), ids(&all, "lost")), (vec!["T-0001".to_string()], vec!["T-0002".to_string()]), "{all}");
    assert!(all.get("missing").is_none(), "no ids asked for, none missing: {all}");
    // one by id: the same entry as in the whole picture
    let one = r.ok(&watch(), "get_tracks", json!({ "track_id": ["T-0001"] })).await;
    assert_eq!(one["count"], 1, "{one}");
    assert_eq!(one["tracks"][0]["position"], all["tracks"][0]["position"]);
    assert_eq!(one["tracks"][0]["identity"], all["tracks"][0]["identity"]);
    assert_eq!((ids(&one, "lost"), one["missing"].clone()), (vec![], json!([])), "{one}");
    // several: a track, a lost contact, an id never seen (said, not an error), one twice
    let few = r.ok(&watch(), "get_tracks", json!({ "track_id": ["T-0001", "T-0002", "T-0099", "T-0099"] })).await;
    assert_eq!((ids(&few, "tracks"), ids(&few, "lost")), (vec!["T-0001".to_string()], vec!["T-0002".to_string()]));
    assert_eq!(few["missing"], json!([{ "id": "T-0099", "why": "no such track or lost contact in the picture" }]));
    // in the picture but left out by another filter
    let air = r.ok(&watch(), "get_tracks", json!({ "track_id": ["T-0001"], "domain": "air" })).await;
    assert_eq!(air["count"], 0);
    assert!(air["missing"][0]["why"].as_str().unwrap_or("").contains("other filters"), "{air}");
    // one place: around the fast boat as the picture carries it to now, its 50 m holds it and not
    // the lost boat's last fix 200 m north; 1 km holds both; a place 8 km off holds neither
    let at = all["tracks"][0]["predicted"].clone();
    let near = r.ok(&watch(), "get_tracks", json!({ "near": at, "radius_m": 50.0 })).await;
    assert_eq!((ids(&near, "tracks"), ids(&near, "lost")), (vec!["T-0001".to_string()], vec![]), "{near}");
    assert!(near.get("missing").is_none());
    let wide = r.ok(&watch(), "get_tracks", json!({ "near": at, "radius_m": 1000.0 })).await;
    assert_eq!((ids(&wide, "tracks"), ids(&wide, "lost")), (vec!["T-0001".to_string()], vec!["T-0002".to_string()]));
    let far = r.ok(&watch(), "get_tracks", json!({ "near": [-122.40, 37.80], "radius_m": 1000.0 })).await;
    assert_eq!((far["count"].clone(), ids(&far, "lost")), (json!(0), vec![]), "{far}");
    // the filters combine
    let both = r.ok(&watch(), "get_tracks", json!({ "track_id": ["T-0001"], "near": [-122.40, 37.80], "radius_m": 1000.0 })).await;
    assert_eq!(both["count"], 0);
    assert!(both["missing"][0]["why"].as_str().unwrap_or("").contains("other filters"), "{both}");
    // arguments that make no sense: refused, saying why
    for (args, why) in [
        (json!({ "near": [-122.49, 37.81] }), "near needs radius_m"),
        (json!({ "radius_m": 100.0 }), "radius_m goes with near"),
        (json!({ "track_id": [] }), "at least one track id"),
        (json!({ "near": [200.0, 37.81], "radius_m": 100.0 }), "[lon, lat]"),
        (json!({ "near": [-122.49, 37.81], "radius_m": 0.0 }), "positive"),
    ] {
        let (err, v) = r.call(&watch(), "get_tracks", args.clone()).await;
        assert!(err && v["error"].as_str().unwrap_or("").contains(why), "{args}: {v}");
    }
    // one shape: a list, never a bare string
    let (err, v) = r.call(&watch(), "get_tracks", json!({ "track_id": "T-0001" })).await;
    assert!(err && v["error"].as_str().unwrap_or("").contains("bad arguments"), "{v}");
    // the schema offers them, and the description says to use them
    let t = tools::tools().into_iter().find(|t| t.name == "get_tracks").expect("get_tracks");
    let schema = serde_json::to_string(&t.input_schema).expect("schema");
    for k in ["track_id", "near", "radius_m"] {
        assert!(schema.contains(k), "{k}: {schema}");
    }
    assert!(t.description.as_deref().unwrap_or("").contains("pass track_id"));
    assert_eq!(r.log.lines().len(), lines, "reading logs nothing");
}

/// Murmur-12e: an agent reads why a keep-out blocks a nomination it might make (the same dry
/// run as the console's form): which track, why, by how much, what would clear it. Reading
/// it logs nothing and moves nothing.
#[tokio::test(start_paused = true)]
async fn an_agent_reads_why_a_keep_out_blocks_and_nothing_is_logged() {
    let r = rig();
    r.vehicle(2, Firmware::Copter, "fpv", (37.8120, -122.4900)); // armed, 440 m away
    sleep(Duration::from_millis(500)).await;
    r.clock.set(snapshot::ms(crate::clock::wall()));
    neutral_alongside(&r);
    let lines = r.log.lines().len();
    let v = r
        .ok(&planner(), "get_nomination_options", json!({ "track_id": "T-0001", "effect_radius_m": 75.0 }))
        .await;
    assert_eq!(r.log.lines().len(), lines, "a read logs nothing");
    let o = &v["options"][0];
    assert_eq!(o["uid"], 2, "{v}");
    assert_eq!(o["passed"], false, "{o}");
    let ko = &o["keep_outs"];
    assert_eq!(ko["blocked"], true, "{o}");
    let item = &ko["items"][0];
    assert_eq!(item["id"], "T-0002", "{ko}");
    assert_eq!(item["blocks"], true, "{ko}");
    assert_eq!(item["subject"], "track", "{ko}");
    assert!(item["short_m"].as_f64().unwrap_or(0.0) > 0.0, "{item}");
    assert!(item["reason"].as_str().unwrap_or("").contains("short by"), "{item}");
    // a boat holding 200 m off: no position of the platform clears it, nor does waiting
    assert_eq!(ko["move_within"]["possible"], false, "{ko}");
    assert!(ko["wait"].is_null() && ko["wait_none"].is_string(), "{ko}");
    // the explanation quotes the dry run's own keep-out checks
    let checks = o["checks"].as_array().expect("checks");
    for c in ko["checks"].as_array().expect("its checks") {
        assert!(checks.contains(c), "{c}");
    }
    // an explanation is not a nomination: nothing exists, nothing waits
    assert_eq!(r.events("intent.created"), 0);
    assert!(r.d.nominations_json().is_empty());
    r.replays();
}

/// Review M2: the nomination dry run reads what a decision would: with a nomination already
/// waiting on a platform, `platform_free` fails there, in the console's API and for agents
/// (before, its inputs left the engagements in play out and it passed). Nothing is logged; an
/// agent's dry runs are at most one a second.
#[tokio::test(start_paused = true)]
async fn the_dry_run_sees_an_engagement_already_in_play_on_the_platform() {
    let r = rig();
    r.vehicle(2, Firmware::Copter, "fpv", (37.8120, -122.4900)); // armed, 440 m away
    sleep(Duration::from_millis(500)).await;
    r.clock.set(snapshot::ms(crate::clock::wall()));
    hostile_track(&r);
    let out = r
        .ok(&planner(), "propose_intent", nomination(2, Some("T-0001 is declared hostile and holding in ez-gate-west")))
        .await;
    let id = out["id"].as_u64().expect("id");
    assert_eq!(out["state"], "pending_approval", "{out}");
    let lines = r.log.lines().len();
    let free = |v: &Value| {
        v["options"][0]["checks"]
            .as_array()
            .expect("checks")
            .iter()
            .find(|c| c["rule"] == "platform_free")
            .cloned()
            .expect("platform_free")
    };
    // agents
    let args = json!({ "track_id": "T-0001", "effect_radius_m": 100.0 });
    let v = r.ok(&watch(), "get_nomination_options", args.clone()).await;
    let c = free(&v);
    assert_eq!(c["outcome"], "fail", "{c}");
    assert!(c["detail"].as_str().unwrap_or("").contains(&format!("engagement i{id} in play")), "{c}");
    // the console's API, as an operator
    let req = Request::builder()
        .method("POST")
        .uri("/api/engage/options")
        .header(header::CONTENT_TYPE, "application/json")
        .header("X-Murmur-Operator", "op-1")
        .body(Body::from(json!({ "track": "T-0001", "effect_radius_m": 100.0 }).to_string()))
        .expect("request");
    let resp = r.api.clone().oneshot(req).await.expect("response");
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 22).await.expect("body");
    let v: Value = serde_json::from_slice(&bytes).expect("json");
    assert_eq!(free(&v)["outcome"], "fail", "{v}");
    assert_eq!(r.log.lines().len(), lines, "a dry run logs nothing");
    // at most one a second per agent; another agent is not held up, and a second later it may
    let (err, v) = r.call(&watch(), "get_nomination_options", args.clone()).await;
    assert!(err && v["error"].as_str().unwrap_or("").contains("at most one call a second"), "{v}");
    let _ = r.ok(&planner(), "get_nomination_options", args.clone()).await;
    sleep(Duration::from_secs(1)).await;
    let _ = r.ok(&watch(), "get_nomination_options", args).await;
    // passed_only: whether each passes, and nothing else (the watch officer's own poll)
    sleep(Duration::from_secs(1)).await;
    let small = r
        .ok(
            &watch(),
            "get_nomination_options",
            json!({ "track_id": "T-0001", "effect_radius_m": 100.0, "uids": [2], "passed_only": true }),
        )
        .await;
    let o = &small["options"][0];
    assert_eq!(
        (o["uid"].as_u64(), o["passed"].as_bool(), o["callsign"].is_string()),
        (Some(2), Some(false), true),
        "{small}"
    );
    assert_eq!(o.as_object().map(|m| m.len()), Some(3), "uid, callsign, passed: {o}");
    assert_eq!(r.state(id), State::PendingApproval);
    r.replays();
}

fn nomination(uid: Uid, rationale: Option<&str>) -> Value {
    let mut v = json!({
        "task": "engage", "uids": [uid], "track_id": "T-0001", "effect_radius_m": 100.0,
        "fallback": "return", "window_s": 300,
    });
    if let Some(r) = rationale {
        v["rationale"] = json!(r);
    }
    v
}

#[tokio::test(start_paused = true)]
async fn an_agent_nominates_an_engagement_and_nothing_it_can_call_moves_it() {
    let r = rig();
    r.vehicle(2, Firmware::Copter, "fpv", (37.8120, -122.4900)); // armed, 440 m away
    sleep(Duration::from_millis(500)).await;
    r.clock.set(snapshot::ms(crate::clock::wall()));
    hostile_track(&r);
    // the preview: checks, and the intercept with the predicted effect
    let pv = r.ok(&planner(), "preview_intent", nomination(2, None)).await;
    assert_eq!(pv["would_reach"], "pending_approval", "{pv}");
    assert!(pv["engage"]["effect_point"].is_array(), "{pv}");
    // a nomination without a rationale is refused before anything exists
    let (err, v) = r.call(&planner(), "propose_intent", nomination(2, None)).await;
    assert!(err, "{v}");
    assert!(v["error"].to_string().contains("rationale"), "{v}");
    let out = r
        .ok(
            &planner(),
            "propose_intent",
            nomination(2, Some("T-0001 is declared hostile and holding in ez-gate-west")),
        )
        .await;
    let id = out["id"].as_u64().expect("id");
    assert_eq!(out["state"], "pending_approval", "{out}");
    let noms = r.ok(&planner(), "get_nominations", json!({ "mine": true })).await;
    assert_eq!(noms["count"], 1, "{noms}");
    let n = &noms["nominations"][0];
    assert_eq!(n["engage"]["approvers_needed"], 2, "{n}");
    assert_eq!(n["engage"]["eligible"], json!(["op-2", "op-3"]), "{n}");
    assert!(n["engagement"]["preview"]["ellipse"].is_object(), "{n}");
    // every tool, with arguments naming the nomination: it stays pending
    let mut names: Vec<String> = r.mcp
        .tool_list()
        .into_iter()
        .map(|t| t.name.to_string())
        .collect();
    names.retain(|n| n != "withdraw_intent");
    for name in &names {
        let mut args = nomination(2, Some("every tool, same arguments"));
        args["id"] = json!(id);
        args["uid"] = json!(2);
        args["reason"] = json!("checking that nothing here signs or releases anything");
        let _ = r.call(&planner(), name, args).await;
        assert_eq!(r.state(id), State::PendingApproval, "after {name}");
        assert_eq!(r.events("approval.granted"), 0, "after {name}");
        assert_eq!(r.events("approval.concurred"), 0, "after {name}");
        assert_eq!(r.events("engage.effect"), 0, "after {name}");
    }
    r.replays();
}

#[tokio::test(start_paused = true)]
async fn an_agent_order_on_an_engaging_platform_waits_for_a_human() {
    let r = rig();
    r.vehicle(2, Firmware::Copter, "fpv", (37.8120, -122.4900)); // armed, 440 m away
    r.vehicle(3, Firmware::Copter, "fpv", (37.8068, -122.4460)); // Crissy Field, 4 km
    sleep(Duration::from_millis(500)).await;
    r.clock.set(snapshot::ms(crate::clock::wall()));
    hostile_track(&r);
    let out = r
        .ok(
            &planner(),
            "propose_intent",
            nomination(2, Some("T-0001 is declared hostile and holding in ez-gate-west")),
        )
        .await;
    let eng = out["id"].as_u64().expect("id");
    assert_eq!(out["state"], "pending_approval", "{out}");
    let hold = |uid: Uid| json!({ "task": "hold", "uids": [uid], "rationale": "hold position" });
    // a hold runs on its own anywhere else (the safety-commands tier)...
    let other = r.ok(&planner(), "propose_intent", hold(3)).await;
    assert_eq!(other["state"], "dispatched", "{other}");
    // ...but not on a platform with an engagement in play: a human decides
    let pv = r.ok(&planner(), "preview_intent", hold(2)).await;
    assert_eq!(pv["would_reach"], "pending_approval", "{pv}");
    let mine = r.ok(&planner(), "propose_intent", hold(2)).await;
    assert_eq!(mine["state"], "pending_approval", "{mine}");
    let held = mine["id"].as_u64().expect("id");
    assert_eq!(r.state(eng), State::PendingApproval);
    let v = r.d.intent_json(held).expect("intent");
    assert_eq!(v["intent"]["policy"]["rule"], "(engagement in play)", "{v}");
    assert_eq!(r.events("engage.stopped"), 0);
    // an operator approving the agent's hold must acknowledge that it stops the engagement
    let err = r
        .d
        .approve_with(&Actor::asserted(OperatorId::new("op-1")), held, None, None, false)
        .await
        .expect_err("not acknowledged");
    assert_eq!(err.status, 409, "{}", err.detail);
    assert!(err.detail.contains("acknowledge"), "{}", err.detail);
    assert_eq!(r.state(held), State::PendingApproval);
    assert_eq!(r.state(eng), State::PendingApproval);
    let o = r
        .d
        .approve_with(&Actor::asserted(OperatorId::new("op-1")), held, None, None, true)
        .await
        .expect("acknowledged");
    assert!(o.dispatched(), "{}", o.intent);
    let granted = r
        .log
        .lines()
        .into_iter()
        .find(|l| l.contains("\"type\":\"approval.granted\""))
        .expect("approval.granted");
    assert!(granted.contains(&format!("\"supersedes\":[{eng}]")), "{granted}");
    // it stops the engagement: superseded, no fallback
    assert_eq!(r.state(eng), State::Voided);
    let stop = r
        .log
        .lines()
        .into_iter()
        .find(|l| l.contains("\"type\":\"engage.stopped\""))
        .expect("engage.stopped");
    assert!(stop.contains("\"kind\":\"superseded\""), "{stop}");
    assert!(stop.contains("\"fallback\":null"), "{stop}");
    assert!(stop.contains(&format!("\"by\":{}", o.id.0)), "{stop}");
    r.replays();
}

/// `get_link_coverage` (read-only, not logged) at points, for an order, over a grid and several
/// at once; and the same order answer inside `preview_intent` as `link_coverage`, information
/// only: the preview is logged as before, without it, and the log replays.
#[tokio::test(start_paused = true)]
async fn link_coverage_is_read_only_and_rides_in_the_preview() {
    let r = rig();
    assert!(r.world.set_coverage(crate::coverage::tests::golden_gate_coverage()));
    r.vehicle(1, Firmware::Copter, "x10", (LAT, LON));
    let cell = r.world.vehicles().into_iter().find(|c| c.uid == 1).expect("cell");
    cell.write(|v| {
        v.home = Some((LAT, LON));
        v.home_alt = Some(5.0);
        v.seen.home = Some(crate::clock::wall());
    });
    sleep(Duration::from_millis(500)).await;

    // a class at points: behind the Marin Headlands at 85 m, and over the bay
    let pts = r
        .ok(
            &planner(),
            "get_link_coverage",
            json!({ "class": "los", "alt_m": 85.0, "points": [[-122.52, 37.845], [-122.42, 37.825]] }),
        )
        .await;
    assert_eq!(pts["points"][0]["state"], "down", "{pts}");
    assert_eq!(pts["points"][0]["reason"], "terrain");
    assert_eq!(pts["points"][1]["state"], "up", "{pts}");
    assert_eq!(pts["predicted"], true);
    assert!(pts["note"].as_str().is_some_and(|n| n.contains("information only")));

    // an order into the shadow: where the copter's mesh link goes, against its 10 s failsafe
    let order = r
        .ok(
            &planner(),
            "get_link_coverage",
            json!({ "uid": 1, "order": { "task": "orbit", "center": [-122.52, 37.845], "radius_m": 150 } }),
        )
        .await;
    let v = &order["vehicles"][0];
    assert_eq!(v["callsign"], "x10 1", "{order}");
    assert_eq!(v["profile"], "mesh");
    assert_eq!(v["failsafe_s"], 10.0);
    assert_eq!(v["holds"], false, "{v}");
    let parts: Vec<&str> = v["legs"].as_array().expect("legs").iter().filter_map(|l| l["part"].as_str()).collect();
    assert_eq!(parts, ["transit", "task", "return"]);
    let s = v["sentence"].as_str().expect("sentence");
    assert!(s.starts_with("x10 1 would lose its link "), "{s}");

    // a grid, kept to what lands whole in a model's context
    let grid = r
        .ok(
            &planner(),
            "get_link_coverage",
            json!({ "class": "mesh", "alt_m": 30.0, "above_surface": true,
                    "bbox": [-122.60, 37.70, -122.30, 37.90], "res_m": 100 }),
        )
        .await;
    let n = grid["nlat"].as_u64().expect("n") * grid["nlon"].as_u64().expect("n");
    assert!(n <= tools::AGENT_GRID_CELLS, "{n}");
    assert_eq!(grid["coarsened"], true);
    assert_eq!(grid["alt_ref"], "surface");
    assert_eq!(grid["state"].as_str().expect("state").len() as u64, n);

    // several at once, a refusal among them answered in its place
    let many = r
        .ok(
            &planner(),
            "get_link_coverage",
            json!({ "queries": [
                { "uid": 1 },
                { "class": "laser", "point": [-122.4, 37.8] },
                { "uid": 1, "brief": true, "order": { "task": "orbit", "center": [-122.52, 37.845], "radius_m": 150 } },
            ] }),
        )
        .await;
    assert_eq!(many["answers"][0]["uid"], 1, "{many}");
    assert!(many["answers"][1]["error"].as_str().is_some_and(|e| e.contains("laser")), "{many}");
    let brief = &many["answers"][2]["vehicles"][0];
    assert_eq!(brief["holds"], false, "{many}");
    assert!(brief.get("legs").is_none() && brief["sentence"] == v["sentence"], "{brief}");
    // and a refusal of the whole call is a tool error the model can read
    let (err, why) = r.call(&planner(), "get_link_coverage", json!({ "class": "los" })).await;
    assert!(err, "{why}");

    // the preview carries the order's answer; the log is as without it
    let pv = r.ok(&planner(), "preview_intent", orbit(1, "")).await;
    let lc = &pv["link_coverage"];
    assert_eq!(lc["vehicles"][0]["uid"], 1, "{pv}");
    assert!(lc["vehicles"][0]["sentence"].as_str().is_some_and(|s| s.starts_with("x10 1")), "{lc}");
    assert!(lc["vehicles"][0]["holds"].is_boolean());
    assert_eq!(r.actions("intent.preview"), 1);
    assert!(!r.log.text().contains("link_coverage"), "never logged");
    assert!(!r.log.text().contains("would lose its link"), "never logged");
    r.replays();
}


/// bd murmur-4tq: `get_sensor_reach` answers what `GET /api/sensing/reach` does (before the first
/// sensing step: nothing yet, and saying why), for every vehicle or one.
#[tokio::test(start_paused = true)]
async fn the_sensor_reach_reads_the_bridges_answer() {
    let r = rig();
    r.vehicle(1, Firmware::Copter, "x10", (LAT, LON));
    sleep(Duration::from_millis(500)).await;
    let all = r.ok(&planner(), "get_sensor_reach", json!({})).await;
    assert_eq!(all["available"], false, "{all}");
    assert!(all["note"].as_str().is_some_and(|n| n.contains("sensing step")), "{all}");
    let one = r.ok(&planner(), "get_sensor_reach", json!({ "uid": 1 })).await;
    assert_eq!(one["vehicles"], json!([]));
}

/// murmur-z07i: a fleet manifest written to a fresh temporary file, and a rig reading it with
/// one fake vehicle per entry (its identity the manifest's).
fn rig_with_fleet(name: &str, manifest: Value) -> Rig {
    let dir = std::env::temp_dir().join(format!("murmur-swarms-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("fleet.json");
    std::fs::write(&path, manifest.to_string()).expect("manifest");
    let r = rig_with_manifest(path);
    r.world.load_manifest();
    for (i, v) in manifest["vehicles"].as_array().expect("vehicles").iter().enumerate() {
        let uid = v["uid"].as_u64().expect("uid");
        let cell = spawn_fake(uid, Firmware::Copter, LAT + 0.001 * i as f64, LON, quick());
        let identity = r.world.manifest().identities.get(&uid).cloned();
        cell.write(|v| v.identity = identity);
        r.world.insert_vehicle(cell);
    }
    r
}

async fn get_json(r: &Rig, uri: &str) -> Value {
    let req = Request::builder().uri(uri).body(Body::empty()).expect("request");
    let resp = r.api.clone().oneshot(req).await.expect("response");
    assert_eq!(resp.status(), StatusCode::OK, "{uri}");
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 24).await.expect("body");
    serde_json::from_slice(&bytes).expect("json")
}

fn lost(uid: Uid) -> crate::decision::alerts::Alert {
    crate::decision::alerts::Alert {
        id: format!("link:{uid}"),
        kind: "lost_link",
        severity: crate::decision::alerts::Severity::High,
        uid,
        callsign: None,
        detail: "no telemetry".into(),
        since_t: 100.0 + uid as f64,
        op_id: None,
        intent_id: None,
    }
}

/// murmur-z07i: a manifest without swarms (every one before Saturation) changes nothing: no
/// `swarm` in any identity, no `swarm_alerts` or `folded_into` in the inbox however many
/// vehicles lose their link, and the swarm views answer an empty list.
#[tokio::test(start_paused = true)]
async fn an_old_manifest_has_no_swarms_anywhere() {
    let vehicles: Vec<Value> = (1..=6)
        .map(|u| json!({"uid": u, "sysid": u, "port": 14560 + u, "callsign": format!("HAWK {u}"), "platform": "x10", "domain": "air"}))
        .collect();
    let r = rig_with_fleet("old", json!({ "vehicles": vehicles }));
    sleep(Duration::from_millis(500)).await;
    for (u, entry) in (1..=6u64).zip(&vehicles) {
        let id = r.world.manifest().identities.get(&u).cloned().expect("identity");
        assert_eq!(id.0, Identity::from_manifest(entry.as_object().expect("entry")).0);
        assert!(!id.0.contains_key("swarm"));
    }
    let inbox = r.d.inbox_json();
    assert!(inbox.get("swarm_alerts").is_none(), "{inbox}");
    assert!(inbox["counts"].get("swarm_alerts").is_none());
    let alerts: Vec<_> = (1..=6).map(lost).collect();
    assert!(crate::swarms::inbox_view(&r.world, &alerts, &[], false).is_none());
    let api = get_json(&r, "/api/swarms").await;
    assert_eq!(api["swarms"], json!([]));
    let tool = r.ok(&planner(), "get_swarms", json!({})).await;
    assert_eq!(tool["swarms"], json!([]));
    assert_eq!(tool["count"], 0);
}

/// murmur-z07i: a manifest with swarms: each identity names its swarm (null for none), the
/// summary counts each swarm's members, and three members' lost links fold into one swarm
/// alert while every member's alert stays as it was, marked.
#[tokio::test(start_paused = true)]
async fn a_swarm_manifest_names_members_and_folds_their_alerts() {
    let vehicles: Vec<Value> = (1..=6)
        .map(|u| {
            let swarm = if u <= 4 {
                json!("PICKET-1")
            } else if u == 5 {
                json!("RELAY-1")
            } else {
                Value::Null
            };
            json!({"uid": u, "sysid": u, "port": 14560 + u, "callsign": format!("HAWK {u}"), "platform": "x10", "domain": "air", "swarm": swarm})
        })
        .collect();
    let r = rig_with_fleet(
        "new",
        json!({
            "swarms": [
                {"id": "PICKET-1", "name": "Picket 1", "role": "picket", "color": "#ff8800"},
                {"id": "RELAY-1", "name": "Relay 1", "role": "relay"},
            ],
            "vehicles": vehicles,
        }),
    );
    sleep(Duration::from_millis(500)).await;
    let swarm_of = |u: u64| r.world.manifest().identities[&u].0.get("swarm").cloned();
    assert_eq!(swarm_of(1), Some(json!("PICKET-1")));
    assert_eq!(swarm_of(5), Some(json!("RELAY-1")));
    assert_eq!(swarm_of(6), Some(Value::Null));

    let api = get_json(&r, "/api/swarms").await;
    assert_eq!(api["hull_closed"], false);
    let list = api["swarms"].as_array().expect("swarms");
    assert_eq!(list.len(), 2);
    let picket = &list[0];
    assert_eq!(picket["id"], "PICKET-1");
    assert_eq!(picket["role"], "picket");
    assert_eq!(picket["color"], "#ff8800");
    assert_eq!(picket["count"], 4);
    assert_eq!(picket["members"], json!([1, 2, 3, 4]));
    assert_eq!(picket["lost_link"], 0);
    assert!(picket["centroid"].is_array(), "{picket}");
    assert_eq!(picket["hull"].as_array().map(Vec::len), Some(2), "four fakes on one meridian: {picket}");
    let tool = r.ok(&planner(), "get_swarms", json!({ "ids": ["RELAY-1"] })).await;
    assert_eq!(tool["count"], 1);
    assert_eq!(tool["swarms"][0]["count"], 1);
    assert!(tool["swarms"][0].get("members").is_none() && tool["swarms"][0].get("hull").is_none());
    let tool = r.ok(&planner(), "get_swarms", json!({ "members": true, "hull": true })).await;
    assert_eq!(tool["swarms"][0]["members"], json!([1, 2, 3, 4]));
    assert!(tool["swarms"][0]["hull"].is_array());

    // three of PICKET-1's four lose their link (the threshold is 3), RELAY-1's one and the
    // vehicle in no swarm too: one swarm alert, and those three alerts point at it
    let alerts: Vec<_> = [1, 2, 3, 5, 6].into_iter().map(lost).collect();
    let (list, folds) = crate::swarms::inbox_view(&r.world, &alerts, &[], false).expect("swarms");
    assert_eq!(folds.len(), 1, "{folds:?}");
    assert_eq!(folds[0].id, "swarm:PICKET-1:lost_link");
    assert_eq!((folds[0].count, folds[0].of), (3, 4));
    assert_eq!(folds[0].causes.get("unknown"), Some(&3));
    assert_eq!(list.len(), 5);
    for (a, v) in alerts.iter().zip(&list) {
        let mut plain = serde_json::to_value(a).expect("alert");
        if a.uid <= 3 {
            assert_eq!(v["folded_into"], "swarm:PICKET-1:lost_link");
            plain["folded_into"] = v["folded_into"].clone();
        }
        assert_eq!(*v, plain, "an alert is as it was but for folded_into");
    }
    let inbox = r.d.inbox_json();
    assert_eq!(inbox["swarm_alerts"], json!([]), "no alert in force here: {inbox}");
    assert_eq!(inbox["counts"]["swarm_alerts"], 0);
}

// ---- rules 33: the scenario's settings in what the bridge serves (docs/SCENARIO-SETTINGS.md S4) ----

/// The sim policy under rules 33, changed by `tweak` (and synced, as a loaded policy is).
fn rules33(tweak: impl FnOnce(&mut Policy)) -> impl FnOnce(&mut Policy) {
    move |p: &mut Policy| {
        p.rules.rules_version = murmur_decide::SCENARIO_SETTINGS_SINCE;
        tweak(p);
        p.sync();
    }
}

/// A fast boat seen by one of ours (legacy sensing, so the fix is certain) for 30 s, its last
/// detection `age_s` ago by the bridge's clock.
fn boat_seen(r: &Rig, age_s: f64) {
    use crate::tracks::sensing::{Observer, SensorSpec, SensorType};
    use crate::tracks::truth::{ContactTruth, Domain, Sensing, SensingModel, TruthAffiliation, TruthMessage};
    let observer = Observer {
        uid: 3,
        lat: LAT,
        lon: LON,
        nav_error_m: (0.0, 0.0),
        alt_msl: 0.0,
        mast_m: 4.0,
        submerged: false,
        heading_deg: None,
        area: None,
        sensors: vec![SensorSpec { kind: SensorType::Radar, range_m: 8_000.0, guess: true, height: false, physical: Default::default() }],
    };
    let contact = ContactTruth {
        id: "boat".into(),
        name: "boat".into(),
        affiliation: TruthAffiliation::Hostile,
        domain: Domain::Surface,
        kind: "small_fast_boat".into(),
        lat: LAT + 0.0135,
        lon: LON,
        alt_m: 0.0,
        speed_mps: 0.0,
        course_deg: 90.0,
        emits: false,
        signature: 1.0,
        ais: None,
    };
    let now = crate::clock::wall();
    for s in 0..30 {
        let msg = TruthMessage {
            t: now + f64::from(s),
            s: f64::from(s),
            seq: s as u64,
            scenario: "test".into(),
            seed: 1,
            sensing: Sensing { misclassification_rate: 0.0, model: Some(SensingModel::Legacy), ..Default::default() },
            contacts: vec![contact.clone()],
            acts: Vec::new(),
            aim_at: Vec::new(), weapons: Vec::new(), impacts: Vec::new(), mines_live: Vec::new(), look: Vec::new(),
        };
        r.tracks
            .on_truth_with(msg, std::slice::from_ref(&observer), now - age_s - 29.0 + f64::from(s))
            .expect("sensing");
    }
}

/// Stage S4: `get_tracks` reads the run's stale time (the policy's `[watch] stale_s` under rules 33,
/// which the decision layer hands the tracker) and says the run's drop time (`MURMUR_TRACK_DROP_S`,
/// logged as `track_drop_s`) in its note; under the default rules and the default drop time both
/// answers are as they were.
#[tokio::test(start_paused = true)]
async fn get_tracks_reads_the_runs_stale_and_drop_times() {
    let drop_90 = crate::tracks::Settings { drop_s: 90.0, ..crate::tracks::Settings::from_env() };
    let r = rig_tracks(rules33(|p| p.watch.as_mut().expect("written out").stale_s = 13.0), drop_90);
    assert_eq!(r.d.watch().stale_s, 13.0);
    assert_eq!(r.tracks.stale_s(), 13.0, "the decision layer handed it to the tracker");
    boat_seen(&r, 11.5);
    let v = r.ok(&planner(), "get_tracks", json!({})).await;
    assert_eq!(v["stale_after_s"], 13.0, "{v}");
    assert_eq!(v["tracks"][0]["stale"], false, "11.5 s unseen, under 13: {v}");
    let note = v["note"].as_str().expect("note");
    assert!(note.contains("(no detection for 90 s)") && !note.contains("180"), "{note}");
    assert!(r.log.lines()[0].contains("\"track_drop_s\":90"), "the drop time the run logged");
    // the default rules and drop time: stale after 10 s, "180 s", as before
    let d = rig_tracks(|_| {}, crate::tracks::Settings { drop_s: 180.0, ..crate::tracks::Settings::from_env() });
    assert_eq!(d.tracks.stale_s(), crate::tracks::model::STALE_S);
    boat_seen(&d, 11.5);
    let v = d.ok(&planner(), "get_tracks", json!({})).await;
    assert_eq!(v["stale_after_s"], 10.0, "{v}");
    assert_eq!(v["tracks"][0]["stale"], true, "{v}");
    assert!(v["note"].as_str().is_some_and(|n| n.contains("lost lists the contacts the tracker dropped (no detection for 180 s) that")), "{v}");
}

/// `GET /api/policy` (stage S4, for the console): the policy in force as `get_policy` serves it,
/// its rules version and the nomination's defaults; a scenario's own (rules 33: an effect radius of
/// 90 m, a 15-minute window) are what it serves then. Read-only: no identity, nothing logged.
#[tokio::test(start_paused = true)]
async fn api_policy_serves_the_policy_its_rules_and_the_nominations_defaults() {
    async fn get(r: &Rig) -> Value {
        let req = Request::builder().method("GET").uri("/api/policy").body(Body::empty()).expect("request");
        let resp = r.api.clone().oneshot(req).await.expect("response");
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 22).await.expect("body");
        serde_json::from_slice(&bytes).expect("json")
    }
    let r = rig();
    let lines = r.log.lines().len();
    let v = get(&r).await;
    let mcp = r.ok(&planner(), "get_policy", json!({})).await;
    assert_eq!(v["rules_version"], murmur_decide::RULES_VERSION);
    assert_eq!((&v["policy"], &v["watch"]), (&mcp["policy"], &mcp["watch"]));
    assert_eq!(v["engage_defaults"], json!({"effect_radius_m": 75.0, "window_s": 600}));
    // rules 33: MCP get_policy serves the same defaults
    assert_eq!(mcp["engage_defaults"], v["engage_defaults"]);
    assert_eq!(r.log.lines().len(), lines, "nothing logged");
    let t = rig_policy(rules33(|p| {
        let e = p.rules.engage.as_mut().expect("[rules.engage]");
        e.default_effect_radius_m = Some(90.0);
        e.default_window_s = 900;
    }));
    let v = get(&t).await;
    let mcp = t.ok(&planner(), "get_policy", json!({})).await;
    assert_eq!(v["rules_version"], murmur_decide::SCENARIO_SETTINGS_SINCE);
    assert_eq!((&v["policy"], &v["watch"]), (&mcp["policy"], &mcp["watch"]));
    assert_eq!(v["engage_defaults"], json!({"effect_radius_m": 90.0, "window_s": 900}));
    assert_eq!(v["policy"]["rules"]["engage"]["default_effect_radius_m"], 90.0);
}

/// Stage S4: a nomination's default effect radius is the policy's (`[rules.engage]
/// default_effect_radius_m`): `get_nomination_options` without one judges at a tailored 90 m, and
/// the blocking look (the form's own dry run) takes the same.
#[tokio::test(start_paused = true)]
async fn the_default_effect_radius_is_the_policys() {
    let r = rig_policy(rules33(|p| p.rules.engage.as_mut().expect("[rules.engage]").default_effect_radius_m = Some(90.0)));
    assert_eq!(r.d.default_effect_radius_m(), 90.0);
    r.vehicle(2, Firmware::Copter, "fpv", (37.8120, -122.4900)); // armed, 440 m away
    sleep(Duration::from_millis(500)).await;
    r.clock.set(snapshot::ms(crate::clock::wall()));
    hostile_track(&r);
    let v = r.ok(&watch(), "get_nomination_options", json!({ "track_id": "T-0001" })).await;
    let preview = &v["options"][0]["preview"];
    assert_eq!(preview["effect_radius_m"], 90.0, "{v}");
    let named = r.ok(&planner(), "get_nomination_options", json!({ "track_id": "T-0001", "effect_radius_m": 60.0 })).await;
    assert_eq!(named["options"][0]["preview"]["effect_radius_m"], 60.0, "a radius named is the one judged");
    // the shipped policy: 75 m, as before
    assert_eq!(rig().d.default_effect_radius_m(), 75.0);
}

/// Stage S4: under rules 33 the reach answers agents read say what a reach is (the even-chance
/// range) and how far an identify order stands off (70 % of the camera's), at the run's bar; under
/// older rules, and where nothing is shown, they are as they were.
#[test]
fn the_reach_notes_say_the_reach_is_the_even_chance_range_under_rules_33() {
    let r32 = murmur_decide::RulesConfig { rules_version: murmur_decide::REACH_NOW_SINCE, ..murmur_decide::RulesConfig::default() };
    let r33 = murmur_decide::RulesConfig { rules_version: murmur_decide::SCENARIO_SETTINGS_SINCE, ..murmur_decide::RulesConfig::default() };
    let w = murmur_decide::WatchSettings { bar: 0.75, ..murmur_decide::WatchSettings::default() };
    let options = json!({"track": "T-0001", "vehicles": [], "note": "read-only: nothing was created or logged; passing first, soonest there first"});
    assert_eq!(world::identify_reach_note(options.clone(), &r32, &w), options);
    let said = world::identify_reach_note(options.clone(), &r33, &w);
    let note = said["note"].as_str().expect("note");
    assert!(note.starts_with("read-only: nothing was created or logged; passing first, soonest there first. reach_m is the camera's identification reach"), "{note}");
    assert!(note.contains("even-chance (P50) range") && note.contains("the watch bar (0.75)") && note.contains("at 70 % of its camera's identification reach"), "{note}");
    let reach = json!({"available": true, "model": "physical", "vehicles": [], "note": "Never logged."});
    assert_eq!(crate::api::reach_note(reach.clone(), &r32, &w), reach);
    let said = crate::api::reach_note(reach.clone(), &r33, &w);
    assert!(said["note"].as_str().is_some_and(|n| n.starts_with("Never logged. Each reach is the sensor's even-chance (P50) range")), "{said}");
    for unshown in [
        json!({"available": true, "model": "legacy", "vehicles": [], "note": "Legacy sensing"}),
        json!({"available": false, "model": "physical", "vehicles": [], "note": "Waiting for the first sensing step"}),
    ] {
        assert_eq!(crate::api::reach_note(unshown.clone(), &r33, &w), unshown);
    }
}

/// Rules 34 (docs/SWARMS.md section 10; bd murmur-4nik): an agent proposes group orders and
/// transits, and decides nothing about them. Its preview of an order to many builds the group as
/// the operator's dry run does (the members laid out and checked share by share, its bottom line
/// against its minimum, each rule's passing member checks counted unless `members`); its
/// proposal goes out by the policy as one group order of member orders; get_fleet and
/// get_platforms name transit beside patrol; and no tool approves, re-forms, resumes, suspends or
/// recalls a group: every such name is an unknown tool, and the log holds no re-form, suspension or
/// approval by anyone but the policy. Under rules 33 a group spec and a transit are refused as an
/// operator's would be, and the fleet lists no transit.
#[tokio::test(start_paused = true)]
async fn agents_propose_group_orders_and_no_tool_approves_or_reforms_one() {
    let old = rig_policy(|p| p.rules.rules_version = murmur_decide::SCENARIO_SETTINGS_SINCE);
    old.vehicle(1, Firmware::Copter, "x10", (LAT, LON));
    sleep(Duration::from_millis(500)).await;
    let tasks = old.ok(&planner(), "get_fleet", json!({ "uids": [1] })).await["vehicles"][0]["platform"]["tasks"].clone();
    assert!(!tasks.as_array().expect("tasks").contains(&json!("transit")), "rules 33: {tasks}");
    let (err, v) = old
        .call(&planner(), "preview_intent", json!({ "task": "transit", "uids": [1], "route": [[LON, LAT + 0.004]] }))
        .await;
    assert!(err && v.to_string().contains("no transit"), "{v}");

    let r = rig_policy(|p| p.rules.rules_version = murmur_decide::GROUP_ORDER_SINCE);
    for k in 0..4u64 {
        r.vehicle(k + 1, Firmware::Copter, "x10", (LAT, LON + 0.0008 * k as f64));
    }
    sleep(Duration::from_millis(500)).await;
    let tasks = r.ok(&planner(), "get_fleet", json!({ "uids": [1] })).await["vehicles"][0]["platform"]["tasks"].clone();
    assert_eq!(tasks, json!(["orbit", "patrol", "transit", "hold", "rtl"]), "transit beside patrol");
    let platforms = r.ok(&planner(), "get_platforms", json!({})).await;
    let x10 = platforms["platforms"].as_array().expect("platforms").iter().find(|p| p["id"] == "x10").expect("x10").clone();
    assert!(x10["tasks"].as_array().expect("tasks").contains(&json!("transit")), "{x10}");

    let ring = json!({
        "task": "orbit", "uids": [1, 2, 3, 4], "center": [LON + 0.004, LAT], "radius_m": 150.0,
        "group": { "min_members": 3 },
    });
    let p = r.ok(&planner(), "preview_intent", ring.clone()).await;
    assert_eq!(p["passed"], true, "{p}");
    let g = &p["group"];
    assert_eq!((g["members"].as_u64(), g["sent"].as_u64(), g["waiting"].as_u64()), (Some(4), Some(4), Some(0)), "{g}");
    assert_eq!(g["min_members"], 3, "the spec's minimum");
    assert_eq!(g["reforms"], true, "an orbit re-forms by default");
    assert_eq!(g["layout"]["spread"], "ring", "{g}");
    assert!(g["summary"].as_str().is_some_and(|s| s.starts_with("4 of 4 would be sent now")), "{g}");
    assert!(g.get("shares").is_none() && g.get("tasks").is_none(), "members folded: {g}");
    let checks = p["checks"].as_array().expect("checks");
    assert!(checks.iter().all(|c| c["uid"].is_null() || c["outcome"] != "pass"), "passing member checks counted: {p}");
    assert!(checks.iter().any(|c| c["rule"] == "strength"), "the group's own checks stay: {p}");
    assert!(p["checks_folded"]["passed_by_rule"]["readiness"].as_u64() == Some(4), "{p}");
    let mut whole = ring.clone();
    whole["members"] = json!(true);
    let w = r.ok(&planner(), "preview_intent", whole).await;
    assert_eq!(w["group"]["shares"].as_object().map(|s| s.len()), Some(4), "{w}");
    assert_eq!(w["group"]["tasks"].as_object().map(|s| s.len()), Some(4), "{w}");
    assert!(w.get("checks_folded").is_none(), "every check with members: {w}");

    // a transit to a block round the route's end, and a spec the engine refuses
    let block = r
        .ok(
            &planner(),
            "preview_intent",
            json!({ "task": "transit", "uids": [1, 2, 3, 4], "route": [[LON + 0.002, LAT + 0.002], [LON + 0.006, LAT + 0.002]], "group": { "spread": "block" } }),
        )
        .await;
    assert_eq!(block["passed"], true, "{block}");
    assert_eq!(block["group"]["spec"]["spread"], "block", "{block}");
    assert_eq!(block["group"]["reforms"], false, "a transit never re-forms");
    let (err, v) = r
        .call(&planner(), "preview_intent", json!({ "task": "orbit", "uids": [1, 2], "center": [LON, LAT], "group": { "spread": "lanes" } }))
        .await;
    assert!(err && v.to_string().contains("lanes spreads no orbit"), "{v}");
    let (err, v) = r
        .call(&planner(), "preview_intent", json!({ "task": "orbit", "uids": [1, 2], "center": [LON, LAT], "group": { "slots": 3 } }))
        .await;
    assert!(err && v.to_string().contains("slots"), "an unknown key is refused: {v}");

    // proposed: the standing policy's default tier sends it as four member orders
    let mut prop = ring.clone();
    prop["rationale"] = json!("ring the east approach");
    let o = r.ok(&planner(), "propose_intent", prop).await;
    assert_eq!(o["state"], "dispatched", "{o}");
    assert_eq!(o["dispatched"], true, "{o}");
    assert_eq!(o["member_orders"]["count"], 4, "{o}");
    assert!(o["intent"]["checks_folded"].is_object(), "{o}");
    let gid = o["id"].as_u64().expect("id");

    for name in [
        "approve_group",
        "approve_group_order",
        "reform_group",
        "re_form_group",
        "reform",
        "regroup",
        "resume_group",
        "suspend_group",
        "recall_group",
        "set_group_minimum",
        "reform_swarm",
        "approve_swarm",
    ] {
        let args = json!({ "id": gid, "uids": [1, 2, 3, 4], "note": "please" }).as_object().cloned().expect("object");
        let err = tools::call(&r.mcp, &planner(), name, args).await.expect_err(name);
        assert!(err.message.contains("unknown tool"), "{name}: {}", err.message);
    }
    assert_eq!(r.events("group.reformed") + r.events("group.suspended") + r.events("approval.granted"), 0);
    assert!(r.log.lines().iter().all(|l| !l.contains("\"source\":{\"kind\":\"agent\"") || !l.contains("\"type\":\"approval")));
    r.replays_since(murmur_decide::GROUP_ORDER_SINCE);
}

// ---- operator tasking: the officer's groups and replies -----------------------------------

/// The tasking tools are offered only by a bridge that keeps the operator's stores (the live
/// one): without them (the headless simulator) the tool list is the shared one, unchanged, and a
/// tasking tool is an unknown tool.
#[tokio::test(start_paused = true)]
async fn the_tasking_tools_are_offered_only_where_the_operator_stores_are_kept() {
    let r = rig();
    let names = |l: Vec<rmcp::model::Tool>| l.into_iter().map(|t| t.name.to_string()).collect::<Vec<_>>();
    let base = names(tools::tools());
    let mut with = base.clone();
    with.extend(["get_groups", "make_group", "reply_tasking"].map(String::from));
    assert_eq!(names(r.mcp.tool_list()), with);
    let bare = Mcp::new(
        Settings { agents: vec![watch()], keys: None, idle: IDLE_LIMIT, operator: None },
        r.world.clone(),
        r.d.clone(),
        r.api.clone(),
    );
    assert_eq!(names(bare.tool_list()), base, "the headless tool list, and an evaluation stack's, is as before");
    // offered only where the stack's runner asks (scripts/up.sh); eval/stack.py never does
    for on in ["1", "on", "true", "yes", " TRUE "] {
        assert!(tasking_tools_on(Some(on)), "{on}");
    }
    for off in [None, Some(""), Some("0"), Some("off"), Some("false"), Some("2")] {
        assert!(!tasking_tools_on(off), "{off:?}");
    }
    assert_eq!(TASKING_TOOLS_ENV, "MURMUR_TASKING_TOOLS");
    for name in ["get_groups", "make_group", "reply_tasking"] {
        let args = json!({ "tasking_id": "tk-1" }).as_object().cloned().expect("object");
        let err = tools::call(&bare, &watch(), name, args).await.expect_err(name);
        let listed = err.message.split("the tools are").nth(1).unwrap_or_default();
        assert!(err.message.contains("unknown tool") && ["get_groups", "make_group", "reply_tasking"].iter().all(|t| !listed.contains(t)), "{name}: {}", err.message);
    }
}

/// The watch officer makes groups for one of the operator's requests and answers it: each group
/// marked as the agent's, for that request, its members all in the fleet; it changes only its own
/// until an operator changes it, never the operator's; a reply names only its own intents and
/// carries the groups it made. None of it reaches the audit log or moves an intent.
#[tokio::test(start_paused = true)]
async fn the_officer_groups_and_answers_a_request_and_none_of_it_decides_or_is_logged() {
    let r = rig();
    for uid in 1..=4 {
        r.vehicle(uid, Firmware::Copter, "x10", (LAT, LON + 0.0002 * uid as f64));
    }
    sleep(Duration::from_millis(500)).await;
    let post = |text: &str| r.ops.tasking.write().unwrap_or_else(|e| e.into_inner()).post(text, "op-1", 1).expect("posted").id;
    let tk = post("split the four in two groups, one orbit each");
    // the officer proposes for it (logged, as any proposal), and someone else proposes too
    let mine = r.ok(&watch(), "propose_intent", orbit(1, "the operator's tk-1: the west pair")).await["id"].as_u64().expect("id");
    let theirs = r.ok(&planner(), "propose_intent", orbit(3, "the planner's own")).await["id"].as_u64().expect("id");
    let states = (r.state(mine), r.state(theirs));
    let before = r.log.text();

    // a group for the request: the agent's, for tk-1
    let g = r.ok(&watch(), "make_group", json!({ "tasking_id": tk, "name": "West pair", "members": [1, 2], "color": "#7fb8ff" })).await;
    let g = &g["group"];
    assert_eq!((g["id"].clone(), g["by"].clone(), g["agent"].clone(), g["tasking"].clone(), g["members"].clone()), (json!("og-1"), json!("agent-watch"), json!(true), json!("tk-1"), json!([1, 2])), "{g}");
    r.ok(&watch(), "make_group", json!({ "tasking_id": tk, "name": "East pair", "members": [3, 4] })).await;
    // refused: a request not in force, members not in the fleet, no name, unknown fields
    let retired = post("retired before it was done");
    r.ops.tasking.write().unwrap_or_else(|e| e.into_inner()).deactivate(&retired).expect("retired");
    for (args, says) in [
        (json!({ "tasking_id": "tk-9", "name": "x", "members": [1] }), "no tasking tk-9"),
        (json!({ "tasking_id": retired, "name": "x", "members": [1] }), "retired by the operator"),
        (json!({ "tasking_id": tk, "name": "x", "members": [1, 99] }), "uids 99 are not in the fleet"),
        (json!({ "tasking_id": tk, "members": [1] }), "needs its name and its members"),
        (json!({ "tasking_id": tk, "name": "x", "members": [1], "by": "op-1" }), "bad arguments"),
    ] {
        let (err, v) = r.call(&watch(), "make_group", args).await;
        assert!(err && v["error"].as_str().unwrap_or("").contains(says), "{says}: {v}");
    }
    // its own it may change; the operator's, or one the operator changed, it may not
    let (_, _) = r.ops.groups.write().unwrap_or_else(|e| e.into_inner()).create("Operator's", &[1], None, &[1, 2, 3, 4].into(), 2, "op-1").expect("made");
    let renamed = r.ok(&watch(), "make_group", json!({ "tasking_id": tk, "group_id": "og-2", "name": "East pair, span" })).await;
    assert_eq!(renamed["group"]["name"], "East pair, span", "{renamed}");
    let (err, v) = r.call(&watch(), "make_group", json!({ "tasking_id": tk, "group_id": "og-3", "members": [2] })).await;
    assert!(err && v["status"] == 403, "the operator's group: {v}");
    let (err, v) = r.call(&planner(), "make_group", json!({ "tasking_id": tk, "group_id": "og-1", "members": [2] })).await;
    assert!(err && v["status"] == 403, "another agent's: {v}");
    let p = crate::groups::Patch { add: vec![4], ..Default::default() };
    r.ops.groups.write().unwrap_or_else(|e| e.into_inner()).patch("og-1", p, &[1, 2, 3, 4].into(), 3, "op-1").expect("patched");
    let (err, v) = r.call(&watch(), "make_group", json!({ "tasking_id": tk, "group_id": "og-1", "members": [1] })).await;
    assert!(err && v["status"] == 403 && v["error"].as_str().unwrap_or("").contains("changed by op-1"), "{v}");
    // everyone reads the groups, who made each, and who changed it
    let all = r.ok(&planner(), "get_groups", json!({})).await;
    assert_eq!(all["count"], 3, "{all}");
    assert_eq!((all["groups"][0]["members"].clone(), all["groups"][0]["changed_by"].clone()), (json!([1, 2, 4]), json!("op-1")), "{all}");
    assert_eq!((all["groups"][2]["by"].clone(), all["groups"][2].get("agent")), (json!("op-1"), None), "{all}");

    // the answer: its own intents only, the groups it made for the request added
    for (args, says) in [
        (json!({ "tasking_id": tk, "status": "done", "text": "Two orbits", "intents": [theirs] }), "not one you proposed"),
        (json!({ "tasking_id": tk, "status": "done", "text": "Two orbits", "intents": [999] }), "no intent 999"),
        (json!({ "tasking_id": tk, "status": "finished", "text": "Two orbits" }), "status is done, partial, blocked or declined"),
        (json!({ "tasking_id": tk, "status": "done", "text": "x".repeat(601) }), "at most 600 characters"),
        (json!({ "tasking_id": "tk-9", "status": "done", "text": "x" }), "no tasking tk-9"),
    ] {
        let (err, v) = r.call(&watch(), "reply_tasking", args).await;
        assert!(err && v["error"].as_str().unwrap_or("").contains(says), "{says}: {v}");
    }
    let text = "Proposed one orbit; it waits for you in the Inbox\n- i1: SKY 1-2 west\n- the east pair: no order yet, their link is down";
    let a = r.ok(&watch(), "reply_tasking", json!({ "tasking_id": tk, "status": "partial", "text": text, "intents": [mine] })).await;
    let reply = &a["item"]["replies"][0];
    assert_eq!((reply["status"].clone(), reply["agent"].clone(), reply["intents"].clone(), reply["groups"].clone()), (json!("partial"), json!("agent-watch"), json!([mine]), json!(["og-1", "og-2"])), "{a}");
    // the item is as the operator posted it, delivery included
    let item = r.ops.tasking.read().unwrap_or_else(|e| e.into_inner()).get(&tk).cloned().expect("item");
    assert_eq!((item.text.as_str(), item.by.as_str(), item.active, item.delivery), ("split the four in two groups, one orbit each", "op-1", true, crate::tasking::Delivery::Posted));

    assert_eq!(r.log.text(), before, "groups and replies are never logged");
    assert_eq!((r.state(mine), r.state(theirs)), states, "and they move no intent");
    r.replays();
}
