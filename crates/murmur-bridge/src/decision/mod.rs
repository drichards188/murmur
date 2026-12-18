//! The decision layer in the bridge (Phase C): every action, from the console, the API or
//! (Phase F) an agent, goes intent -> checks -> policy -> (auto | human) -> dispatch.
//!
//! **Who the human is.** A human tier needs a human decision. An operator's own request is
//! one: when the tier has `submitter_authorizes = true` (the default in `sim/policy.toml`),
//! the engine approves it at submission (`approval.at_submission`) and it is dispatched at
//! once, with [`Outcome::authorization`] saying which tier the operator authorized. With
//! `submitter_authorizes = false` it waits in the inbox (HTTP 202). An agent's proposal in a
//! human tier always waits in the inbox for an operator.
//!
//! The bridge owns one [`murmur_decide::Engine`] (policy `sim/policy.toml`, catalog
//! `sim/platforms.toml`, areas `sim/areas/`, audit log `logs/audit/<run-id>.jsonl`, the real
//! clock) behind one lock. This module is the only code that holds it.
//!
//! **One path to the vehicles.** [`crate::tasks::TaskManager::dispatch`] takes only an
//! [`AuthorizedOrder`]. Its fields are private to this module and it has no public
//! constructor, so the only way to make one is [`Decision`]'s dispatch step, which first
//! gets a `DispatchOrder` from `Engine::dispatch` (legal only for an intent in
//! `auto_approved` or `approved`, and logged as `intent.dispatched`) and builds the order
//! from it. (A test-only constructor exists under `#[cfg(test)]` for the task layer's own
//! tests.)
//!
//! **Operators** (rules 8; `crate::auth`). Every request acts for an [`Actor`]. In a
//! credentials run (the default) that is an operator who logged in with their own password:
//! each login opens one engine session ([`Decision::open_login`], `session.opened` with
//! `auth: password`), its end (logout, expiry, a credential removed or changed) closes it
//! ([`Decision::close_login`], `session.closed`), and a consequential signature (every
//! engagement signature, any tier with `step_up`) re-checks the password first
//! ([`crate::auth::StepUpChecked`], then `Engine::step_up`). The roster is the credential
//! file's operators when the run starts. In a dev run (`MURMUR_AUTH=dev`, logged as such)
//! requests name their operator in the `X-Murmur-Operator` header against
//! `MURMUR_OPERATORS` and `MURMUR_ENGAGE_OPERATORS` (who must be operators too, or the bridge
//! does not start), each operator gets one session opened on first use, and the legacy
//! `POST /api/tasks` and track declarations without a header act as the first listed
//! operator. Only `crate::auth` and this module open engine sessions. The agent path (Phase
//! F's MCP server, `crate::mcp`) is [`agent`]: it gets an `AgentPort` per agent, never a
//! session.
//!
//! **The loop** ([`Decision::run`], once a second): expire overdue approvals, write vehicle
//! events (mode changes, failsafes, STATUSTEXT) to the audit log, void waiting intents the
//! world invalidated, report each dispatched intent's per-vehicle op states and finish it
//! when every op has ended, then push the inbox to WebSocket clients if it changed.
//!
//! **Engagements** (Phase E, [`engage`]). `task = "engage"` nominates an abstract effect on
//! a declared-hostile track with one armed platform. The engine checks it, holds it for two
//! operators with engagement authority (`MURMUR_ENGAGE_OPERATORS`; never its proposer),
//! stores the picture they approved, and every second the loop lets it hold that picture,
//! release the effect or stop it with its recorded fallback; `POST
//! /api/intents/{id}/abort` lets any operator stop it before the effect.
//!
//! **The queue** (rules 5, [`queue`]). An approved order for a vehicle the link can't carry
//! it to now is held, not sent into a dead link; each tick it is offered again on the world
//! then, re-checked before it goes, and it survives a bridge restart.
//!
//! **Voiding.** A waiting intent (pending or approved, not yet dispatched) is voided when a
//! target vehicle goes silent for longer than its freshness limit, `rules.max_fact_age_s` or
//! `rules.fact_age_intervals` expected report intervals of its link if larger (60 s for an
//! acoustic AUV reporting every 20 s; its facts could no
//! longer support the decision), or when another intent is dispatched to one of its vehicles
//! (superseded: approving it later would silently undo the newer order).

pub mod agent;
pub(crate) mod alerts;
pub mod blocking;
pub mod cancel;
mod civil;
pub mod engage;
mod failsafe;
pub mod groups;
pub mod ident;
pub mod identify;
mod message;
mod mines;
/// Rules 30: one of ours silent, presumed lost, confirmed lost (docs/NODE-LOSS.md).
pub mod nodes;
mod preload;
pub mod queue;
pub mod snapshot;
pub mod space;
pub(crate) mod terrain;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use murmur_decide::{
    AnchorConfig, Anchors, AreaSet, AuditSink, AuthMethod, AuthMode, Catalog, Clock, Constraints, StepUpAct,
    Engine, EngineError, Intent, IntentId, JsonlFile, LonLat, OperatorId, OperatorSession,
    OperatorView, Order, Policy, Proposal, Rationale, ScenarioMap, SessionId, SpaceSegment, State,
    Task, TaskOutcome, Time, Uid as DUid, rules,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::watch;

use self::snapshot::{bridge_uid, duid};
pub use self::terrain::Terrain;
use crate::clock;
use crate::tasks::{
    OpState, OrderError, TaskKind, TaskOrder, TaskParams, TaskRequest, Tasking, TaskingSnapshot,
};
use crate::tracks::Tracks;
use crate::vehicle::{Uid, VehicleCell};
use crate::world::World;

/// An orbit request without a radius gets this (as the task layer always flew it).
pub const DEFAULT_ORBIT_RADIUS_M: f64 = 200.0;
/// Collect and cover never reach the vehicle task layer.
const SPACE_NOT_VEHICLES: &str = "collect and cover request satellites: they run in the space executor, not the vehicle task layer";
/// How many times a space answer is prepared again, outside the lock, when the segment was
/// reloaded between the preparation and the lock ([`Decision::lock_with_space`]).
const SPACE_PREPARE_ATTEMPTS: usize = 3;
/// The WebSocket inbox message lists this many recent intents.
const PUSH_INTENTS: usize = 50;

/// Who a request acts for: an operator and, in a credentials run, the login session it came
/// in on (`crate::auth` makes those, after checking the password; the session must still be
/// open). An operator named by the request itself ([`Actor::asserted`]) acts only in a dev
/// run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Actor {
    operator: OperatorId,
    login: Option<SessionId>,
}

impl Actor {
    /// An operator the request names (dev mode, tests); refused in a credentials run.
    pub fn asserted(operator: OperatorId) -> Actor {
        Actor {
            operator,
            login: None,
        }
    }

    /// An operator on their login session (`crate::auth` only, for a session
    /// [`Decision::open_login`] opened).
    pub(crate) fn logged_in(operator: OperatorId, session: SessionId) -> Actor {
        Actor {
            operator,
            login: Some(session),
        }
    }

    pub fn operator(&self) -> &OperatorId {
        &self.operator
    }

    /// The login session (credentials run), if any.
    pub fn login(&self) -> Option<SessionId> {
        self.login
    }
}

impl std::fmt::Display for Actor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.operator.fmt(f)
    }
}

/// An order the engine released for an approved (or auto-approved) intent: the only thing
/// [`crate::tasks::TaskManager::dispatch`] accepts. Made only in this module, from the
/// `DispatchOrder` that `Engine::dispatch` returns, or (engagements, [`engage`]) from the
/// engine's `EngageOrder` and `FallbackOrder`.
pub struct AuthorizedOrder {
    intent: IntentId,
    order: TaskOrder,
}

impl AuthorizedOrder {
    /// For the task layer: the intent's number and the order to run.
    pub(crate) fn into_parts(self) -> (u64, TaskOrder) {
        (self.intent.0, self.order)
    }

    /// Task-layer tests only (no engine in front); intent 0.
    #[cfg(test)]
    pub(crate) fn unchecked(order: TaskOrder) -> AuthorizedOrder {
        AuthorizedOrder {
            intent: IntentId(0),
            order,
        }
    }
}

/// `POST /api/intents`: the console's task request plus the intent fields.
#[derive(Debug, Clone, Deserialize)]
pub struct IntentRequest {
    pub task: String,
    /// Vehicle tasks: the vehicles. Collect and cover: none.
    #[serde(default)]
    pub uids: Vec<Uid>,
    #[serde(flatten)]
    pub params: TaskParams,
    /// Collect and cover: area, window, capability or service, ... (see [`space`]).
    #[serde(flatten)]
    pub space: space::SpaceParams,
    /// Engage: track, effect radius, window, fallback (see [`engage`]). Rules 21: an identify
    /// order's track is its `track` too.
    #[serde(flatten)]
    pub engage: engage::EngageParams,
    /// Rules 21, identify: the operator's standoff, metres (absent: the engine's).
    #[serde(default)]
    pub standoff_m: Option<f64>,
    /// Rules 27, lay: the number of mines, spaced evenly along its line (`route`).
    #[serde(default)]
    pub count: Option<u32>,
    /// Rules 27, lay: the hours each mine stays live after its laying, then inert (mandatory).
    #[serde(default)]
    pub live_h: Option<f64>,
    #[serde(default)]
    pub constraints: Constraints,
    #[serde(default)]
    pub rationale: Option<String>,
    /// Rules 34: a group order's spec (its spread, minimum, layer base, wait, whether it re-forms;
    /// absent: the engine's defaults). From rules 34 an order of an ordinary kind to more than one
    /// vehicle is a group order whether it gives one or not.
    #[serde(default)]
    pub group: Option<murmur_decide::group::GroupSpec>,
}

impl From<TaskRequest> for IntentRequest {
    fn from(r: TaskRequest) -> Self {
        IntentRequest {
            task: r.task,
            uids: r.uids,
            params: r.params,
            space: space::SpaceParams::default(),
            engage: engage::EngageParams::default(),
            standoff_m: None,
            count: None,
            live_h: None,
            constraints: Constraints::default(),
            rationale: None,
            group: None,
        }
    }
}

/// An API error: HTTP status, a sentence for the operator, and the intent if one exists.
#[derive(Debug, Clone)]
pub struct DecisionError {
    pub status: u16,
    pub detail: String,
    pub intent: Option<Value>,
}

impl DecisionError {
    pub(crate) fn new(status: u16, detail: impl Into<String>) -> Self {
        DecisionError {
            status,
            detail: detail.into(),
            intent: None,
        }
    }
}

fn engine_err(e: EngineError) -> DecisionError {
    let status = match &e {
        EngineError::UnknownIntent(_) => 404,
        EngineError::Proposal(_) => 400,
        EngineError::NotOwner { .. } => 403,
        EngineError::Illegal { .. }
        | EngineError::Expired(_)
        | EngineError::ViewNotPending { .. }
        | EngineError::ChecksFailedAtApproval(_)
        | EngineError::SpaceIntent(_)
        | EngineError::NotDispatchable { .. }
        | EngineError::NotACollect(_)
        | EngineError::EngageIntent(_)
        | EngineError::NotAnEngagement(_)
        | EngineError::AlreadySigned { .. }
        | EngineError::EngageLifecycle { .. }
        | EngineError::StalePicture { .. }
        | EngineError::PlanChanged { .. }
        | EngineError::NoPicture { .. }
        | EngineError::SupersedesEngagement { .. }
        | EngineError::NotAccepted { .. }
        | EngineError::NotAcceptedContact { .. }
        | EngineError::NotAcceptedTrack { .. }
        | EngineError::NotWrittenOff(_)
        | EngineError::NotUnspent(_)
        // rules 30: a confirmation or revocation of a loss the engine refused
        | EngineError::NodeLoss(_) => 409,
        EngineError::EngagementNeedsAuthority(_)
        | EngineError::ProposerCannotApprove { .. }
        | EngineError::NotOnRoster { .. } => 403,
        // rules 8: the signer must (re-)enter their credential
        EngineError::NotAuthenticated { .. } | EngineError::StepUpRequired { .. } => 401,
        _ => 500,
    };
    DecisionError::new(status, e.to_string())
}

/// What a decision call produced.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub id: IntentId,
    pub state: State,
    pub intent: Value,
    /// Set once the intent was dispatched.
    pub tasking: Option<TaskingSnapshot>,
    /// The submitting operator's request was itself the human decision a human tier asks
    /// for: `{by, at_submission, tier, reason, why}` (see [`authorization_json`]).
    pub authorization: Option<Value>,
    /// Collect and cover, once dispatched: the simulated run (see [`space::SpaceRun::json`]).
    pub space: Option<Value>,
}

impl Outcome {
    /// Handed on: to the vehicle task layer, or to the space executor.
    pub fn dispatched(&self) -> bool {
        self.tasking.is_some() || self.space.is_some()
    }
}

/// Where things are, from the environment (see `main.rs`).
pub struct Settings {
    pub policy: PathBuf,
    pub catalog: PathBuf,
    pub areas: PathBuf,
    pub audit: PathBuf,
    /// The run's operators: the credential file's (credentials run, set by `crate::auth`), or
    /// `MURMUR_OPERATORS` (dev run).
    pub operators: Vec<OperatorId>,
    /// Those whose sessions carry engagement authority: the credential file's flag, or
    /// `MURMUR_ENGAGE_OPERATORS` (dev run).
    pub engage_operators: Vec<OperatorId>,
    /// Rules 12, a credentials run: those whose credential is harness-held (`scripted`) when
    /// the run starts, fixed for the run on the roster (`main` sets it from the file).
    pub scripted: Vec<OperatorId>,
    /// How operators are authenticated (`MURMUR_AUTH`: credentials unless `dev`).
    pub auth: AuthMode,
    pub tidewater: Option<String>,
    /// A baked land/water grid for the domain rule when there is no tidewater
    /// (`MURMUR_LAND_WATER_GRID`; world v3's H1, the headless simulator's worlds): see
    /// [`terrain`]. Not read with a tidewater URL.
    pub land_water: Option<PathBuf>,
    /// Run-time anchors of the audit log (`logs/anchors/<run-id>.anchors`, or
    /// `MURMUR_ANCHOR_DIR`; every `MURMUR_ANCHOR_EVERY` events, 100, and one for the decisions
    /// of each tick's batch, at its end: [`Decision::tick`]; `MURMUR_ANCHOR_CMD` gets each
    /// one). `MURMUR_ANCHORS=0` turns them off.
    pub anchors: Option<AnchorConfig>,
    /// Rules 6: the file naming this station's last audit log (`logs/audit/.last-run-<http
    /// port>`, kept across clean stops too): lost-link values it still owed back are carried
    /// over at start.
    pub last_run: Option<PathBuf>,
    /// Where the previous run's open intents come from (`MURMUR_RESUME`, see [`queue`]).
    pub resume: queue::ResumeFrom,
    /// The pointer to this run's log and the intents it leaves open
    /// (`logs/audit/.resume-<MURMUR_HTTP_PORT>.json`; none with `MURMUR_RESUME=0`).
    pub pointer: Option<PathBuf>,
    /// Rules 10 (`main` sets them in a credentials run): the relying party and the operators'
    /// passkeys from the credential file, and the study the run is (`MURMUR_STUDY`).
    pub passkeys: Option<murmur_decide::PasskeyRoster>,
    pub study: Option<murmur_decide::Study>,
}

impl Settings {
    pub fn from_env(root: &Path, catalog: &Path) -> Settings {
        let var = |k: &str| std::env::var(k).ok().filter(|s| !s.trim().is_empty());
        let run = var("MURMUR_RUN_ID").unwrap_or_else(|| {
            let id = civil::compact_utc(clock::utc() as i64);
            format!("{id}-{}", std::process::id())
        });
        let operators: Vec<OperatorId> = var("MURMUR_OPERATORS")
            .unwrap_or_else(|| "op-1".into())
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(OperatorId::new)
            .collect();
        let engage_operators: Vec<OperatorId> = var("MURMUR_ENGAGE_OPERATORS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(OperatorId::new)
            .collect();
        Settings {
            policy: var("MURMUR_POLICY")
                .map_or_else(|| root.join("sim/policy.toml"), PathBuf::from),
            catalog: catalog.to_path_buf(),
            areas: var("MURMUR_AREAS").map_or_else(|| root.join("sim/areas"), PathBuf::from),
            audit: root.join("logs/audit").join(format!("{run}.jsonl")),
            operators,
            engage_operators,
            scripted: Vec::new(),
            // `main` sets it, and in a credentials run the roster, from `crate::auth::Settings`
            // (a dev run unless MURMUR_AUTH=credentials)
            auth: AuthMode::Dev,
            tidewater: var("MURMUR_TIDEWATER_URL"),
            land_water: var("MURMUR_LAND_WATER_GRID").map(PathBuf::from),
            last_run: Some(root.join("logs/audit").join(format!(
                ".last-run-{}",
                var("MURMUR_HTTP_PORT").and_then(|p| p.parse::<u16>().ok()).unwrap_or(8765)
            ))),
            anchors: (var("MURMUR_ANCHORS").as_deref() != Some("0")).then(|| AnchorConfig {
                path: var("MURMUR_ANCHOR_DIR")
                    .map_or_else(|| root.join("logs/anchors"), PathBuf::from)
                    .join(format!("{run}.anchors")),
                every: var("MURMUR_ANCHOR_EVERY")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(100),
                cmd: var("MURMUR_ANCHOR_CMD"),
            }),
            resume: match var("MURMUR_RESUME").as_deref() {
                Some("0") => queue::ResumeFrom::Off,
                Some("1") | None => queue::ResumeFrom::Pointer {
                    window_s: var("MURMUR_RESUME_WINDOW_S")
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(queue::RESUME_WINDOW_S),
                },
                Some(path) => queue::ResumeFrom::Log(PathBuf::from(path)),
            },
            pointer: (var("MURMUR_RESUME").as_deref() != Some("0")).then(|| {
                let port = var("MURMUR_HTTP_PORT").unwrap_or_else(|| "8765".into());
                root.join("logs/audit").join(format!(".resume-{}.json", port.trim()))
            }),
            passkeys: None,
            study: None,
        }
    }
}

/// A clock both the engine and the snapshot builder read.
#[derive(Clone)]
struct SharedClock(Arc<dyn Clock + Send + Sync>);

impl Clock for SharedClock {
    fn now(&self) -> Time {
        self.0.now()
    }
}

/// A dispatched intent the loop follows until its ops end.
struct Running {
    tasking: Arc<Tasking>,
    /// op id -> (state, not moving) last written to the log
    reported: HashMap<u64, (OpState, bool)>,
    /// rules 21: an identify order still looking: its op done (the orbit established) does
    /// not end it, the engine's step does
    look: bool,
    /// rules 30: its ops on vehicles confirmed lost (the engine ended them `lost`): never
    /// reported again, and no part of how the order ended
    lost: HashSet<u64>,
}

struct Core {
    engine: Engine,
    /// Dev run: one session per asserted operator, opened on first use.
    sessions: BTreeMap<OperatorId, OperatorSession>,
    /// Credentials run: one session per login, by its engine session id.
    logins: BTreeMap<SessionId, OperatorSession>,
    running: BTreeMap<IntentId, Running>,
    /// every tasking an intent produced
    taskings: BTreeMap<IntentId, Arc<Tasking>>,
    /// dispatched collects and covers (running, and the last finished ones)
    space_runs: BTreeMap<IntentId, space::SpaceRun>,
    /// dispatched engagements: the platform's intercept, then any fallback
    engagements: BTreeMap<IntentId, engage::EngageRun>,
    /// rules 6: per platform, its one lost-link parameter job and its own values owed back
    /// (outlives the engagements' runs)
    params: BTreeMap<Uid, engage::ParamLane>,
    /// rules 6: why the start could not carry over what the last run owed (and when)
    carry_problem: Option<(String, f64)>,
    /// `operator.view` budget per operator: (tokens, monotonic seconds when last filled)
    view_budget: BTreeMap<OperatorId, (f64, f64)>,
    /// resumed intents a vehicle had started, waiting for their vehicles to connect
    follow: BTreeMap<IntentId, queue::PendingFollow>,
    /// the open intents last written to the pointer file, and when (monotonic s)
    pointer_written: Option<(Vec<u64>, f64)>,
    /// the fleet identity last written beside the log, and when it was last looked at
    fleet_written: Option<queue::FleetIdentity>,
    fleet_looked: Option<f64>,
    /// rules 9: the latest observed acts and what the engine made of them (display)
    acts: Vec<Value>,
    /// rules 16: the claims on lost contacts as of the last tick (the review list)
    lost_claims: Vec<Value>,
    /// rules 27: the fields carried over from the last run went to the truth side again
    mines_resent: bool,
    /// rules 30: the bridge's side of our vehicles' standing (hand flags, notices; display)
    nodes: nodes::NodeView,
}

/// `operator.view` events an operator may log: a burst of this many, refilled at
/// [`VIEW_RATE_PER_S`] (a console posts a handful per card; more is not instrumentation).
const VIEW_BURST: f64 = 40.0;
const VIEW_RATE_PER_S: f64 = 10.0;

pub struct Decision {
    world: Arc<World>,
    clock: SharedClock,
    catalog: Catalog,
    /// The catalog with the physical model's sensor reaches on its facts (bd murmur-1u4):
    /// the facts of a run on that sensing model ([`Decision::facts_catalog`]).
    catalog_physical: Catalog,
    areas: AreaSet,
    operators: Vec<OperatorId>,
    engage_operators: Vec<OperatorId>,
    /// How operators are authenticated (logged in `run.started`).
    auth: AuthMode,
    terrain: Terrain,
    rules: murmur_decide::RulesConfig,
    /// The watch settings this run decides under (`Policy::effective_watch`; see
    /// docs/SCENARIO-SETTINGS.md): the policy's `[watch]` from rules 33, else the legacy values
    /// with the scenario's area. MCP `get_policy` serves them.
    watch: murmur_decide::WatchSettings,
    /// The track store (tests inject one; the bridge uses the process-wide one).
    tracks: Option<Arc<Tracks>>,
    audit_path: PathBuf,
    /// The audit log's run-time anchors, when on (set once by [`Decision::load`]).
    anchors: std::sync::OnceLock<Anchors>,
    core: Mutex<Core>,
    updates: watch::Sender<Arc<String>>,
    /// Vehicle events the loop logged, for agents (`agent::RecentEvents`).
    recent: agent::RecentEvents,
    /// Operators' rejection notes, for agents to read with the intent (display only).
    rejection_notes: agent::RejectionNotes,
    /// The space segment the engine has, shared: collect and cover queries are answered
    /// with it before the decision lock is taken ([`Decision::prepare_space`]).
    space: std::sync::RwLock<Option<Arc<SpaceSegment>>>,
    /// `[queue]` of the policy (rules 5).
    queue_cfg: murmur_decide::QueueConfig,
    /// The pointer file this run keeps ([`queue`]), if any (set once by [`Decision::load`]).
    pointer: std::sync::OnceLock<PathBuf>,
    /// The fleet identity file beside the audit log (set once by [`Decision::load`]).
    fleet_file: std::sync::OnceLock<PathBuf>,
    /// Itself, for the task layer's write-ahead of a vehicle start (rules 7: the op logs it
    /// through the decision lock before sending it).
    me: std::sync::Weak<Decision>,
    /// What a person alone is holding up, as of the last look ([`blocking`]; display only).
    blocking: Mutex<blocking::Cache>,
    /// The decisions message's intents as last written ([`message`]; display only).
    intent_texts: Mutex<message::IntentTexts>,
    /// A tick's call for the decisions message, which [`Decision::run`]'s publisher answers
    /// beside the tick (bd murmur-jvdc: the console's message never holds the tick up).
    publish_due: tokio::sync::Notify,
}

/// Everything [`Decision::from_parts`] needs (tests pass a memory sink and a manual clock).
pub struct Parts {
    pub policy: Policy,
    pub catalog: Catalog,
    pub areas: AreaSet,
    pub sink: Box<dyn AuditSink + Send>,
    pub audit_path: PathBuf,
    pub clock: Arc<dyn Clock + Send + Sync>,
    pub terrain: Terrain,
    pub operators: Vec<OperatorId>,
    pub engage_operators: Vec<OperatorId>,
    /// Rules 12, a credentials run: the operators whose credential is harness-held at the
    /// start (logged on the roster; empty: none).
    pub scripted: Vec<OperatorId>,
    pub auth: AuthMode,
    pub tracks: Option<Arc<Tracks>>,
    /// Rules 10, a credentials run: the relying party and the operators' passkeys when the run
    /// starts (logged on the roster), and the study it is, if one.
    pub passkeys: Option<murmur_decide::PasskeyRoster>,
    pub study: Option<murmur_decide::Study>,
    /// Rules 12: what earlier runs' logs still owed, as the start read them
    /// (`engage::read_carry`): logged in `run.started` and owed back from there.
    pub carried_from: Vec<murmur_decide::replay::CarriedFrom>,
    /// Rules 15: the station's `.last-run` pointer, by its file name (`run.started`'s `pointer`):
    /// a later start whose pointer can't be read falls back to this station's newest log.
    pub pointer: Option<String>,
    /// Rules 33: the files the policy was built from (`Policy::load_layers`), logged in
    /// `run.started` (`policy_layers`); empty for a policy not read from a file (a test).
    pub policy_layers: Vec<murmur_decide::Layer>,
}

/// The decision rules a run is asked to decide under (`MURMUR_RULES`): none (unset or empty) for
/// the default, [`rules::RULES_VERSION`]; the default or the rules being built
/// ([`rules::RULES_NEWEST`], docs/NODE-LOSS.md section 8) by number; anything else is an error that
/// stops the bridge.
pub(crate) fn rules_asked(v: Option<&str>) -> Result<Option<u32>, String> {
    let Some(v) = v.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    match v.parse::<u32>() {
        Ok(n) if n == rules::RULES_VERSION || n == rules::RULES_NEWEST => Ok(Some(n)),
        _ => Err(format!(
            "MURMUR_RULES={v}: this build decides under rules {} (the default) or {} only",
            rules::RULES_VERSION,
            rules::RULES_NEWEST
        )),
    }
}

/// Remove `path` if it is an empty file (a start that failed before writing to it).
fn remove_if_empty(path: &Path) {
    if std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() == 0) {
        let _ = std::fs::remove_file(path);
    }
}

impl Decision {
    /// Load policy, catalog and areas, open the audit log and start the engine. Any failure
    /// stops the bridge: without the decision layer nothing may reach a vehicle.
    pub fn load(world: Arc<World>, s: &Settings) -> Result<Arc<Decision>, String> {
        let (mut policy, policy_layers) = Policy::load_layers(&s.policy).map_err(|e| e.to_string())?;
        // the decision rules being built, only when asked for by number
        if let Some(n) = rules_asked(std::env::var("MURMUR_RULES").ok().as_deref())? {
            if n != policy.rules.rules_version {
                println!("rules: deciding under decision rules {n} (MURMUR_RULES), not yet the default {}", rules::RULES_VERSION);
            }
            policy.rules.rules_version = n;
        }
        // rules 10: a study requires its participant's passkey at every step-up, whatever the
        // policy file says, unless the explicit override allows a password (logged; never
        // evidence)
        if let Some(st) = &s.study {
            match &st.password_step_up {
                None if policy.approval.step_up_factor != Some(murmur_decide::StepUpFactor::Passkey) => {
                    println!("study: step-ups by passkey ([approval] step_up_factor = \"passkey\" for this run)");
                    policy.approval.step_up_factor = Some(murmur_decide::StepUpFactor::Passkey);
                }
                None => {}
                Some(why) => println!(
                    "study: PASSWORD STEP-UPS ALLOWED by MURMUR_STUDY_PASSWORD_STEP_UP ({why}): logged, and this run is not evidence about people"
                ),
            }
        }
        let catalog = Catalog::load(&s.catalog).map_err(|e| e.to_string())?;
        // the bridge's clock, never the wall clock itself: the facts are stamped on it, and a
        // wall clock that steps must not move the log's times or the ages decided on
        // (murmur-dup)
        let clock: Arc<dyn Clock + Send + Sync> = Arc::new(clock::BridgeClock);
        let areas = AreaSet::load_dir(&s.areas, clock.now()).map_err(|e| e.to_string())?;
        if let Some(dir) = s.audit.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        if s.operators.is_empty() {
            return Err(match s.auth {
                AuthMode::Dev => "MURMUR_OPERATORS lists no operator".into(),
                AuthMode::Credentials => "the credential file holds no operator".into(),
            });
        }
        // rules 12: what earlier runs' logs still owe, read before this run's log is opened
        // (a reused run id appends to the same file) and recorded in its first line; a
        // pointer or a log that can't be read is a failed carry there, never a failed start
        let followups = policy.rules.followups();
        let reading = engage::CarryReading {
            catalog: &catalog,
            anchors_dir: s.anchors.as_ref().and_then(|a| a.path.parent()),
            rules15: policy.rules.carry_followups(),
        };
        let carried_from = match (&s.last_run, followups) {
            (Some(pointer), true) => engage::read_carry(pointer, &reading),
            _ => Vec::new(),
        };
        // rules 15: the station's pointer, named in run.started
        let pointer = s
            .last_run
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|f| f.to_string_lossy().into_owned())
            .filter(|_| policy.rules.carry_followups());
        let file = JsonlFile::open(&s.audit).map_err(|e| format!("{}: {e}", s.audit.display()))?;
        // a start that fails from here on leaves no empty log or anchor file behind (a log
        // reused by its run id, already written, stays)
        let undo = |e: String| -> String {
            remove_if_empty(&s.audit);
            if let Some(cfg) = &s.anchors {
                remove_if_empty(&cfg.path);
            }
            e
        };
        // anchored from its first event on: an anchor file that can't be opened stops the
        // bridge like an audit log that can't
        let anchors = match &s.anchors {
            Some(cfg) => Some(
                // timed on the log's own clock
                Anchors::open_with(cfg, &s.audit, Box::new(clock::BridgeClock))
                    .map_err(|e| undo(format!("anchors {}: {e}", cfg.path.display())))?
                    .with_utc(Box::new(clock::UtcClock)),
            ),
            None => None,
        };
        let sink: Box<dyn AuditSink + Send> = match &anchors {
            Some(a) => Box::new(a.sink(file)),
            None => Box::new(file),
        };
        let d = Decision::from_parts(
            world,
            Parts {
                policy,
                catalog,
                areas,
                sink,
                audit_path: s.audit.clone(),
                clock,
                terrain: Terrain::with_grid(s.tidewater.as_deref(), s.land_water.as_deref()),
                operators: s.operators.clone(),
                engage_operators: s.engage_operators.clone(),
                scripted: s.scripted.clone(),
                auth: s.auth,
                tracks: None,
                passkeys: s.passkeys.clone(),
                study: s.study.clone(),
                carried_from,
                pointer,
                policy_layers,
            },
        )
        .map_err(undo)?;
        if let Some(a) = anchors {
            let _ = d.anchors.set(a);
        }
        if let Some(p) = &s.pointer {
            let _ = d.pointer.set(p.clone());
        }
        let _ = d.fleet_file.set(queue::fleet_file(&s.audit));
        // the previous run's open intents (queued, approved, under way), carried over
        let previous = queue::previous_log(&s.resume, s.pointer.as_deref(), &s.audit);
        if let Some(prev) = &previous {
            let name = prev
                .file_name()
                .map_or_else(|| prev.display().to_string(), |n| n.to_string_lossy().into_owned());
            // its anchors, where this run keeps its own (`<dir>/<log stem>.anchors`), and the
            // fleet it had (`<log>.fleet.json`): without either, nothing is carried unless
            // MURMUR_RESUME_UNVERIFIED=1 says to go without
            let anchors = s.anchors.as_ref().and_then(|cfg| {
                let stem = prev.file_stem()?.to_string_lossy().into_owned();
                let file = cfg.path.parent()?.join(format!("{stem}.anchors"));
                std::fs::read_to_string(file).ok()
            });
            let fleet = std::fs::read(queue::fleet_file(prev))
                .ok()
                .and_then(|b| serde_json::from_slice::<queue::FleetIdentity>(&b).ok());
            let unverified = std::env::var("MURMUR_RESUME_UNVERIFIED").as_deref() == Ok("1");
            let missing: Vec<&str> = [
                anchors.is_none().then_some("its anchor file"),
                fleet.is_none().then_some("its fleet identity"),
            ]
            .into_iter()
            .flatten()
            .collect();
            let check = queue::CarryCheck { anchors, fleet };
            let run = if missing.is_empty() || unverified {
                if !missing.is_empty() {
                    eprintln!(
                        "decision: {name}: carried over without {} (MURMUR_RESUME_UNVERIFIED=1)",
                        missing.join(" or ")
                    );
                }
                std::fs::read_to_string(prev)
                    .map_err(|e| format!("{}: {e}", prev.display()))
                    .and_then(|text| d.carry_over(&name, &text, &check))
            } else {
                Err(format!(
                    "{name}: {} can't be read, so it can't be checked: nothing carried over (MURMUR_RESUME_UNVERIFIED=1 carries it over unchecked)",
                    missing.join(" and ")
                ))
            };
            match run {
                Ok(ids) if ids.is_empty() => {}
                Ok(ids) => println!(
                    "decision: carried {} open intent(s) over from {name}: {}",
                    ids.len(),
                    ids.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
                ),
                Err(e) => eprintln!("decision: nothing carried over: {e}"),
            }
        }
        // rules 29: the fleet's starting tasks, the previous watch's orders, handed over at the
        // start; none when this run carries on from an earlier log (its vehicles are that
        // run's, past their start)
        if let Some(prev) = &previous {
            println!(
                "decision: this run carries on from {}: the fleet's starting tasks are not handed over",
                prev.display()
            );
        } else {
            let t0 = std::time::Instant::now();
            match d.hand_over_starts() {
                Ok(0) => {}
                Ok(n) => println!(
                    "decision: handed over {n} starting task(s) from the fleet file in {:.0} ms (queued until each vehicle can be reached)",
                    t0.elapsed().as_secs_f64() * 1000.0
                ),
                Err(e) => eprintln!("decision: {e}"),
            }
        }
        // rules 6: lost-link values the last run on this port still owed back (rules 12: the
        // engine took them in run.started; their lanes, the pointer to this log)
        if followups {
            d.seed_carried(s.last_run.as_deref());
        } else if let Some(pointer) = &s.last_run {
            d.carry_restores(pointer);
        }
        // the start's batch (what was carried over, what is owed back): anchored before the
        // first tick
        d.commit_anchors();
        Ok(d)
    }

    /// The end of a batch (bd murmur-fqid): one anchor for every decision logged since the
    /// last anchor, one fsync for all of them ([`Anchors::commit`]). The tick commits at its
    /// end, under the lock; what is logged between ticks (an operator's or an agent's request,
    /// the task layer's write-ahead of a vehicle start, the queue) is in the next tick's
    /// batch; the start commits its own, and the shutdown anchor covers the last.
    fn commit_anchors(&self) {
        if let Some(a) = self.anchors.get()
            && let Err(e) = a.commit()
        {
            // the events are logged: the anchor stays due, and the next commit tries again
            eprintln!("anchor {}: {e}", a.path().display());
        }
    }

    /// The anchor file, when the log is anchored.
    pub fn anchor_path(&self) -> Option<PathBuf> {
        self.anchors.get().map(Anchors::path)
    }

    /// A clean shutdown: under the decision lock (no event being written, none after),
    /// anchor the log's head and close it behind the anchor, let the anchor command finish,
    /// and exit with the lock still held.
    pub fn shutdown_and_exit(&self) -> ! {
        let mut core = self.lock();
        // rules 8: every login's session ends with the run, on the record
        let logins = std::mem::take(&mut core.logins);
        for (_, s) in logins {
            if let Err(e) = core.engine.close_operator_session(s, "bridge stopped") {
                eprintln!("decision: closing a session at shutdown: {e}");
            }
        }
        if let Some(a) = self.anchors.get() {
            match a.close() {
                Ok(_) => a.flush_hook(),
                Err(e) => eprintln!("anchor {}: {e}", a.path().display()),
            }
        }
        // a clean stop leaves nothing to carry over: the next run starts afresh (only a
        // crash, or `MURMUR_RESUME=<log>`, carries open intents into a new run)
        if let Some(p) = self.pointer.get() {
            queue::drop_pointer(p, &self.audit_path);
        }
        std::process::exit(0)
    }

    pub fn from_parts(world: Arc<World>, p: Parts) -> Result<Arc<Decision>, String> {
        let clock = SharedClock(p.clock);
        let rules = p.policy.rules.clone();
        let queue_cfg = p.policy.queue();
        // rules 33: the watch this run decides under, with the scenario's area under older rules
        let watch = p.policy.effective_watch();
        // the operators this run admits, logged in run.started: every engagement operator
        // must be an operator too, or the bridge does not start
        let roster = murmur_decide::Roster::new(p.operators.clone(), p.engage_operators.clone())
            .map_err(|e| match p.auth {
                AuthMode::Dev => format!(
                    "{e} (MURMUR_OPERATORS: {:?}, MURMUR_ENGAGE_OPERATORS: {:?})",
                    p.operators, p.engage_operators
                ),
                AuthMode::Credentials => format!("{e} (the credential file's operators)"),
            })?
            .with_auth(p.auth);
        // rules 10: the relying party and the passkeys the run starts with, and a study
        let roster = match p.passkeys {
            Some(k) => roster.with_passkeys(k),
            None => roster,
        };
        let roster = match p.study {
            Some(s) => roster.with_study(s),
            None => roster,
        };
        // rules 12: the scripted operators, fixed at the start (a credentials run's)
        let roster = match p.auth {
            AuthMode::Credentials => roster.with_scripted(p.scripted.clone()),
            AuthMode::Dev => roster,
        };
        // the run's stale time, which the tracker's drop age is never under
        let stale_s = p.policy.rules.watch().stale_s;
        let engine = Engine::start(
            p.policy,
            Some(p.areas.clone()),
            roster,
            murmur_decide::StartCarry {
                pointer: p.pointer,
                from: p.carried_from,
                // rules 16: the tracker's drop age (the injected tracker's, else this process's
                // settings, which the store `tracks::init` makes later reads too), never under the
                // run's stale time (the store is handed this policy's watch before its first
                // truth message, `Tracks::set_watch`)
                track_drop_s: Some(crate::tracks::drop_floor(
                    p.tracks
                        .as_ref()
                        .map_or_else(|| crate::tracks::Settings::from_env().drop_s, |t| t.drop_s()),
                    stale_s,
                )),
                policy_layers: p.policy_layers,
            },
            Box::new(clock.clone()),
            p.sink,
        )
        .map_err(|e| e.to_string())?;
        let d = Arc::new_cyclic(|me| Decision {
            me: me.clone(),
            world,
            clock,
            // rules 34: each platform's group-order figures on its facts (a decision's fact from
            // rules 34 only; older runs' facts as before)
            catalog_physical: if rules.group_orders() { p.catalog.formed() } else { p.catalog.clone() }.reaching(murmur_decide::Reaches::Physical),
            catalog: if rules.group_orders() { p.catalog.formed() } else { p.catalog },
            areas: p.areas,
            operators: p.operators,
            engage_operators: p.engage_operators,
            auth: p.auth,
            terrain: p.terrain,
            rules,
            watch,
            tracks: p.tracks,
            audit_path: p.audit_path,
            anchors: std::sync::OnceLock::new(),
            core: Mutex::new(Core {
                engine,
                sessions: BTreeMap::new(),
                logins: BTreeMap::new(),
                running: BTreeMap::new(),
                taskings: BTreeMap::new(),
                space_runs: BTreeMap::new(),
                engagements: BTreeMap::new(),
                params: BTreeMap::new(),
                carry_problem: None,
                view_budget: BTreeMap::new(),
                follow: BTreeMap::new(),
                pointer_written: None,
                fleet_written: None,
                fleet_looked: None,
                acts: Vec::new(),
                lost_claims: Vec::new(),
                mines_resent: false,
                nodes: nodes::NodeView::default(),
            }),
            updates: watch::channel(Arc::new(String::new())).0,
            recent: agent::RecentEvents::default(),
            rejection_notes: agent::RejectionNotes::default(),
            space: std::sync::RwLock::new(None),
            queue_cfg,
            pointer: std::sync::OnceLock::new(),
            fleet_file: std::sync::OnceLock::new(),
            blocking: Mutex::new(blocking::Cache::default()),
            intent_texts: Mutex::new(message::IntentTexts::default()),
            publish_due: tokio::sync::Notify::new(),
        });
        // rules 33: a store a test injects reads the run's watch settings from the start (main
        // and the headless simulator hand them to the process-wide one as they make it)
        if let Some(t) = &d.tracks {
            t.set_watch(d.tracker_watch());
        }
        d.publish();
        Ok(d)
    }

    /// Rules 33 (docs/SCENARIO-SETTINGS.md section 3): the watch settings the tracker reads (its
    /// stale time, and whether and when it calls a contact neutral by its classification), from
    /// the ones these rules decide under (`RulesConfig::watch`: under older rules the legacy
    /// ones, which change nothing the tracker did). The tracker reads no policy of its own: the
    /// store is given them before its first truth message (`Tracks::set_watch`).
    pub fn tracker_watch(&self) -> crate::tracks::model::TrackerWatch {
        crate::tracks::model::TrackerWatch::of(&self.watch)
    }

    pub fn audit_path(&self) -> &Path {
        &self.audit_path
    }

    pub fn terrain_configured(&self) -> bool {
        self.terrain.configured()
    }

    /// The baked land/water grid the domain rule reads, when it reads one (no tidewater).
    pub fn terrain_grid(&self) -> Option<String> {
        self.terrain.grid_source()
    }

    /// Give the engine the space segment (once `crate::space` has loaded it), with the
    /// scenario clock as a map from the engine clock. Until then collects and covers fail
    /// closed ("no space segment loaded"). Given again (the element sets changed on disk and
    /// `crate::space` reloaded them), the engine logs the new segment and, rules 11, every
    /// running collect and cover is re-checked against it ([`Self::recheck_space_runs`]).
    pub fn install_space(&self, space: Arc<murmur_space::Space>, map: ScenarioMap) {
        let seg = match SpaceSegment::new(space).and_then(|s| s.with_scenario_map(map)) {
            Ok(s) => Arc::new(s),
            Err(e) => return eprintln!("decision: space segment: {e}"),
        };
        if let Err(e) = self.lock().engine.set_space(Box::new(seg.clone())) {
            return eprintln!("decision: space segment: {e}");
        }
        *self.space.write().unwrap_or_else(|e| e.into_inner()) = Some(seg);
        self.publish();
        self.recheck_space_runs();
    }

    /// Rules 11: every running collect and cover checked again against the segment the
    /// engine holds now. The query runs here, outside the decision lock (a collect at the
    /// request time of the answer it was tasked on, so only the segment can change it; a
    /// cover over its sample points); the engine decides on the answer under the lock
    /// ([`murmur_decide::Engine::recheck_space`]): unchanged (nothing logged), still
    /// feasible (`rechecked`; a cover's watch takes the new outages), or no longer feasible
    /// (`missed`, the intent failed, the run ended). Called when the segment is reloaded;
    /// on the same segment every answer is unchanged.
    pub fn recheck_space_runs(&self) {
        if self.rules.rules_version < rules::SPACE_FOLLOWUPS_SINCE {
            return;
        }
        let Some(seg) = self.space.read().unwrap_or_else(|e| e.into_inner()).clone() else {
            return;
        };
        let running: Vec<(IntentId, Task, Option<Time>)> = {
            let core = self.lock();
            let scen = core.engine.scenario_map().scenario(self.clock.now());
            core.space_runs
                .iter()
                .filter(|(_, run)| !run.finished())
                // a collect whose pass has come was collected: nothing to re-check
                .filter(|(_, run)| run.collect_time().is_none_or(|t| scen < t))
                .filter_map(|(id, _)| {
                    let i = core.engine.intent(*id)?;
                    Some((*id, i.spec().task.clone(), i.space_answer().and_then(|a| a.now())))
                })
                .collect()
        };
        if running.is_empty() {
            return;
        }
        for (id, task, now) in running {
            let t = self.clock.now();
            let prepared = match now {
                Some(now) => murmur_decide::prepare_space_at(&seg, &task, t, now, &self.rules),
                None => murmur_decide::prepare_space(&seg, &task, t, &self.rules),
            };
            let prepared = match prepared {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("decision: space re-check {id}: {e}");
                    continue;
                }
            };
            let mut guard = self.lock();
            let core = &mut *guard;
            let now = self.clock.now();
            let scen = core.engine.scenario_map().scenario(now);
            match core.engine.recheck_space(id, prepared) {
                Ok(murmur_decide::SpaceRecheck::Unchanged) => {}
                Ok(murmur_decide::SpaceRecheck::Holds { detail }) => {
                    let answer = core.engine.intent(id).and_then(|i| i.space_answer().cloned());
                    if let Some(run) = core.space_runs.get_mut(&id) {
                        run.replan(answer.as_ref(), now, scen, detail);
                    }
                }
                Ok(murmur_decide::SpaceRecheck::Lost { detail }) => {
                    if let Some(run) = core.space_runs.get_mut(&id) {
                        run.lost(now, scen, detail);
                    }
                }
                Ok(murmur_decide::SpaceRecheck::Unknown { reason }) => {
                    eprintln!("decision: space re-check {id}: the later answer could not be computed: {reason}");
                    if let Some(run) = core.space_runs.get_mut(&id) {
                        run.unknown(clock::wall(), reason);
                    }
                }
                Err(e) => eprintln!("decision: space re-check {id}: {e}"),
            }
        }
        self.publish();
    }

    /// A collect's or cover's space question answered now, outside the decision lock (a
    /// week of Starlink coverage takes over a second of SGP4): the engine uses the answer for
    /// the check that follows if it is still fresh then ([`murmur_decide::PreparedSpace`]),
    /// so agents' and operators' space queries never hold the lock the picture tick needs.
    async fn prepare_space(&self, task: &Task) -> Option<murmur_decide::PreparedSpace> {
        if !task.is_space() {
            return None;
        }
        let seg = self.space.read().unwrap_or_else(|e| e.into_inner()).clone()?;
        let task = task.clone();
        let t = self.clock.now();
        let rules = self.rules.clone();
        tokio::task::spawn_blocking(move || {
            murmur_decide::prepare_space(&seg, &task, t, &rules).ok()
        })
        .await
        .ok()
        .flatten()
    }

    fn lock(&self) -> MutexGuard<'_, Core> {
        self.core.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The decision lock, with `task`'s space answer prepared outside it and handed to the
    /// engine for the check that follows ([`Self::prepare_space`]). If the segment was
    /// reloaded between the preparation and the lock, the engine would not take the answer
    /// (a cover is never computed under the lock: the check would fail closed), so the lock
    /// is released and the answer prepared again, a few times. A vehicle task takes the lock
    /// plainly.
    async fn lock_with_space(&self, task: &Task) -> MutexGuard<'_, Core> {
        if !task.is_space() {
            return self.lock();
        }
        let mut prepared = self.prepare_space(task).await;
        for attempt in 1..=SPACE_PREPARE_ATTEMPTS {
            // the guard never lives across an await: taken, judged and either kept or
            // dropped inside a plain call
            if let Some(guard) = self.lock_if_fits(&mut prepared, attempt == SPACE_PREPARE_ATTEMPTS) {
                return guard;
            }
            eprintln!("decision: the space segment changed while an answer was prepared: preparing again");
            prepared = self.prepare_space(task).await;
        }
        self.lock()
    }

    /// The lock with `prepared` handed to the engine, if it fits the segment the engine
    /// holds (or `anyway`); else nothing, the lock released, the answer left to prepare
    /// again.
    fn lock_if_fits(&self, prepared: &mut Option<murmur_decide::PreparedSpace>, anyway: bool) -> Option<MutexGuard<'_, Core>> {
        let mut guard = self.lock();
        match prepared.take() {
            None => Some(guard),
            Some(p) if anyway || guard.engine.prepared_space_fits(&p) => {
                guard.engine.use_prepared_space(p);
                Some(guard)
            }
            Some(p) => {
                *prepared = Some(p);
                None
            }
        }
    }

    /// The track store: the injected one, else the process-wide one (`tracks::init`).
    pub(crate) fn tracks(&self) -> Option<Arc<Tracks>> {
        self.tracks.clone().or_else(crate::tracks::store)
    }

    /// The operators and who of them has engagement authority (for the console), how they
    /// are authenticated (`credentials` or `dev`), and the acts besides signatures that
    /// re-enter the credential in this run (`[approval] step_up_acts`; none in a dev run).
    pub fn operators_json(&self) -> Value {
        let acts: Vec<StepUpAct> = [StepUpAct::DeclareHostile, StepUpAct::AcceptUnknown, StepUpAct::ConfirmDeclaration]
            .into_iter()
            .filter(|a| self.steps_up(*a))
            .collect();
        json!({
            "operators": self.all_operators(),
            "engage": self.engage_operators,
            "auth": self.auth.as_str(),
            "step_up_acts": acts,
        })
    }

    /// Credentials run: whether `act` re-enters the operator's credential (the policy's
    /// `[approval] step_up_acts`).
    pub fn steps_up(&self, act: StepUpAct) -> bool {
        self.auth == AuthMode::Credentials && self.lock().engine.policy().steps_up(act)
    }

    /// Credentials run: a refused login for `op` (on the roster), logged as `auth.refused`
    /// with why and the lock it set. Nothing secret; a failure to log is reported, not fatal.
    pub fn record_login_refused(&self, op: &OperatorId, reason: &str, locked_s: Option<u64>) {
        if let Err(e) = self.lock().engine.record_login_refused(op, reason, locked_s) {
            eprintln!("decision: logging a refused login for {op}: {e}");
        }
    }

    /// Whether `op` is on the run's roster, and with engagement authority.
    pub fn roster_entry(&self, op: &OperatorId) -> Option<bool> {
        self.operators
            .contains(op)
            .then(|| self.engage_operators.contains(op))
    }

    /// Credentials run: open the engine session for a login whose password `crate::auth`
    /// just checked (`session.opened`, `auth: password`; `auth: scripted` when the credential
    /// is harness-held), with engagement authority if `engage` (the credential holds it now)
    /// and the roster gave it at start.
    pub fn open_login(&self, op: &OperatorId, engage: bool, scripted: bool) -> Result<SessionId, DecisionError> {
        if self.auth != AuthMode::Credentials {
            return Err(DecisionError::new(409, "this run asserts operator ids (MURMUR_AUTH=dev): there is no login"));
        }
        let grants = murmur_decide::Grants {
            engage: engage && self.engage_operators.contains(op),
        };
        let out = {
            let mut core = self.lock();
            let s = core
                .engine
                .open_authenticated_session(
                    op.clone(),
                    grants,
                    if scripted { AuthMethod::Scripted } else { AuthMethod::Password },
                )
                .map_err(engine_err)?;
            let id = s.authority().session();
            core.logins.insert(id, s);
            id
        };
        Ok(out)
    }

    /// Credentials run: end a login's engine session (`session.closed`, with why: logout,
    /// expiry, a credential removed or changed). Its authorities and picture tokens go with
    /// it. Nothing happens for a session already ended.
    pub fn close_login(&self, session: SessionId, reason: &str) {
        let mut core = self.lock();
        if let Some(s) = core.logins.remove(&session)
            && let Err(e) = core.engine.close_operator_session(s, reason)
        {
            eprintln!("decision: closing session {}: {e}", session.0);
        }
    }

    /// Credentials run: whether approving intent `id` re-enters the approver's credential
    /// (its decision says `step_up`: every engagement, any tier marked so).
    pub fn needs_step_up(&self, id: u64) -> bool {
        self.auth == AuthMode::Credentials
            && self
                .lock()
                .engine
                .intent(IntentId(id))
                .and_then(Intent::policy)
                .is_some_and(|p| p.step_up)
    }

    /// Rules 8: the step-up `crate::auth` checked for `by`'s login, logged under `session`
    /// (`operator.action step_up`) for the act about to quote it (rules 10: a passkey's with
    /// its assertion, which the engine verifies again). None when none was checked.
    fn mint_step(
        engine: &mut Engine,
        session: &OperatorSession,
        by: &Actor,
        step: Option<crate::auth::StepUpChecked>,
    ) -> Result<Option<murmur_decide::StepUp>, DecisionError> {
        match step {
            Some(c) if c.session() == by.login() && c.operator() == by.operator() => match c.into_factor() {
                crate::auth::StepFactor::Password => Ok(Some(engine.step_up(session).map_err(engine_err)?)),
                crate::auth::StepFactor::Passkey(proof) => {
                    Ok(Some(engine.step_up_passkey(session, *proof).map_err(engine_err)?))
                }
            },
            Some(_) => Err(DecisionError::new(401, "the credential re-entered is not this session's")),
            None => Ok(None),
        }
    }

    // ---- passkeys (rules 10) ----------------------------------------------------------------

    /// The run's relying party and the passkeys the engine knows now (its roster's and those
    /// registered since, not removed); None when the run takes no passkey.
    pub fn passkey_roster(&self) -> Option<murmur_decide::PasskeyRoster> {
        self.lock().engine.passkeys()
    }

    /// The study this run is, if it is one.
    pub fn study(&self) -> Option<murmur_decide::Study> {
        self.lock().engine.study().cloned()
    }

    /// What `by`'s step-up must be: a passkey where the policy asks people for one and `by` is
    /// a person (signed in by password or passkey); a password otherwise (a dev run has none).
    pub fn step_up_factor_for(&self, by: &Actor) -> murmur_decide::StepUpFactor {
        let core = self.lock();
        let person = by
            .login
            .and_then(|id| core.logins.get(&id))
            .and_then(OperatorSession::method)
            .is_some_and(AuthMethod::is_person);
        if self.auth == AuthMode::Credentials && person {
            core.engine.policy().step_up_factor()
        } else {
            murmur_decide::StepUpFactor::Password
        }
    }

    /// The policy's step-up factor and login factor (for the console).
    pub fn factors(&self) -> (murmur_decide::StepUpFactor, murmur_decide::LoginFactor) {
        let core = self.lock();
        (core.engine.policy().step_up_factor(), core.engine.policy().login_factor())
    }

    /// A passkey challenge for `purpose` by `op` (in `session`, a login of theirs; none for a
    /// login), with the bridge's random `nonce`.
    pub fn passkey_challenge(
        &self,
        op: &OperatorId,
        session: Option<SessionId>,
        purpose: murmur_decide::StepUpFor,
        nonce: String,
    ) -> Result<murmur_decide::passkey::Issued, DecisionError> {
        let mut guard = self.lock();
        let core = &mut *guard;
        let s = match session {
            Some(id) => Some(
                core.logins
                    .get(&id)
                    .ok_or_else(|| DecisionError::new(401, "your session has ended: sign in again"))?,
            ),
            None => None,
        };
        core.engine.passkey_challenge(op, s, purpose, nonce).map_err(engine_err)
    }

    /// What a passkey signature on intent `id` (quoting picture `token`, an engagement's) is for.
    pub fn sign_purpose(&self, id: u64, token: Option<u64>) -> Result<murmur_decide::StepUpFor, DecisionError> {
        self.lock().engine.sign_purpose(IntentId(id), token).map_err(engine_err)
    }

    /// What a passkey confirmation of the rule declaration on `track` is for.
    pub fn confirm_purpose(&self, track: &str) -> Result<murmur_decide::StepUpFor, DecisionError> {
        self.lock().engine.confirm_purpose(track).map_err(engine_err)
    }

    /// What a passkey acceptance of lost vehicles (rules 16: and lost contacts; rules 19: and
    /// live tracks as behaving now) is for (`intent` None: with a nomination).
    pub fn accept_purpose(
        &self,
        intent: Option<u64>,
        list: &[engage::AcceptUnknown],
        lost: &[engage::AcceptLost],
        behaving: &[engage::AcceptBehaving],
    ) -> murmur_decide::StepUpFor {
        let v: Vec<(DUid, Option<Time>)> = list.iter().map(engage::AcceptUnknown::engine).collect();
        let c: Vec<(String, Time)> = lost.iter().map(engage::AcceptLost::engine).collect();
        if behaving.is_empty() {
            return murmur_decide::StepUpFor::accepting_lost(intent.map(IntentId), &v, &c);
        }
        let t: Vec<String> = behaving.iter().map(|a| a.track.clone()).collect();
        murmur_decide::StepUpFor::accepting_all(intent.map(IntentId), &v, &c, &t)
    }

    /// Credentials run, rules 10: open the engine session for a login whose passkey
    /// `crate::auth` just checked (`session.opened`, `auth: passkey`, with the assertion, which
    /// the engine verifies again).
    pub fn open_passkey_login(
        &self,
        op: &OperatorId,
        engage: bool,
        proof: murmur_decide::PasskeyUse,
    ) -> Result<SessionId, DecisionError> {
        if self.auth != AuthMode::Credentials {
            return Err(DecisionError::new(409, "this run asserts operator ids (MURMUR_AUTH=dev): there is no login"));
        }
        let grants = murmur_decide::Grants {
            engage: engage && self.engage_operators.contains(op),
        };
        let mut core = self.lock();
        let s = core.engine.open_passkey_session(op.clone(), grants, proof).map_err(engine_err)?;
        let id = s.authority().session();
        core.logins.insert(id, s);
        Ok(id)
    }

    /// Rules 10: a passkey registered for `key.operator` (`passkey.registered`): through `by`'s
    /// session with the password they re-entered for it (`step`), or (None) an invitation.
    pub fn record_passkey_registered(
        &self,
        key: murmur_decide::PasskeyKey,
        by: Option<(&Actor, crate::auth::StepUpChecked)>,
    ) -> Result<(), DecisionError> {
        let mut guard = self.lock();
        let core = &mut *guard;
        match by {
            None => core.engine.record_passkey_registered(key, None).map_err(engine_err),
            Some((actor, step)) => {
                let session = Self::session(&mut core.engine, &mut core.sessions, &core.logins, actor, &self.engage_operators, self.auth)?;
                let step = Self::mint_step(&mut core.engine, session, actor, Some(step))?
                    .ok_or_else(|| DecisionError::new(401, "the password was not re-entered"))?;
                core.engine
                    .record_passkey_registered(key, Some((session, step)))
                    .map_err(engine_err)
            }
        }
    }

    /// Rules 10: a passkey removed from the credential file while the run is up
    /// (`passkey.removed`). A failure to log is reported, not fatal (nothing uses it: the
    /// engine and the bridge both refuse it from here on).
    pub fn record_passkey_removed(&self, op: &OperatorId, credential: &str, reason: &str) {
        if let Err(e) = self.lock().engine.record_passkey_removed(op, credential, reason) {
            eprintln!("decision: logging a removed passkey of {op}: {e}");
        }
    }


    fn all_operators(&self) -> Vec<OperatorId> {
        let mut v = self.operators.clone();
        for o in &self.engage_operators {
            if !v.contains(o) {
                v.push(o.clone());
            }
        }
        v
    }

    /// The policy's battery reserve, percent (`[rules] reserve_pct`): the swarms' low battery.
    pub fn reserve_pct(&self) -> f64 {
        self.rules.reserve_pct
    }

    fn fleet(&self) -> BTreeMap<Uid, Arc<VehicleCell>> {
        self.world
            .vehicles()
            .into_iter()
            .map(|v| (v.uid, v))
            .collect()
    }

    // ---- operators ------------------------------------------------------------------------

    /// Dev run: the operator a request names. `header` is `X-Murmur-Operator`; `legacy` lets
    /// a request without one (the console's `POST /api/tasks`, a track declaration) act as
    /// the first listed operator. A credentials run never names its operator this way
    /// (`crate::auth` resolves the login instead): 401.
    pub fn operator(
        &self,
        header: Option<&str>,
        legacy: bool,
    ) -> Result<OperatorId, DecisionError> {
        if self.auth == AuthMode::Credentials {
            return Err(DecisionError::new(
                401,
                "sign in: this bridge authenticates operators with their own password (MURMUR_AUTH=dev asserts ids by header instead)",
            ));
        }
        match header.map(str::trim).filter(|s| !s.is_empty()) {
            Some(h) => self
                .all_operators()
                .into_iter()
                .find(|o| o.as_str() == h)
                .ok_or_else(|| {
                    DecisionError::new(
                        403,
                        format!("operator {h:?} is not in MURMUR_OPERATORS or MURMUR_ENGAGE_OPERATORS"),
                    )
                }),
            None if legacy => self
                .operators
                .first()
                .cloned()
                .ok_or_else(|| DecisionError::new(500, "no operator configured")),
            None => Err(DecisionError::new(
                401,
                "set the X-Murmur-Operator header to an operator id (MURMUR_OPERATORS; a dev run: \
                 the id is asserted, not authenticated)",
            )),
        }
    }

    /// The session an actor acts in: their login's (credentials run; 401 once it has ended),
    /// or (dev run) the asserted operator's, opened (and logged) on first use with engagement
    /// authority if the operator is in `MURMUR_ENGAGE_OPERATORS`.
    fn session<'a>(
        engine: &mut Engine,
        sessions: &'a mut BTreeMap<OperatorId, OperatorSession>,
        logins: &'a BTreeMap<SessionId, OperatorSession>,
        by: &Actor,
        engage_operators: &[OperatorId],
        auth: AuthMode,
    ) -> Result<&'a OperatorSession, DecisionError> {
        if let Some(id) = by.login {
            return logins
                .get(&id)
                .filter(|s| s.operator() == &by.operator)
                .ok_or_else(|| DecisionError::new(401, "your session has ended: sign in again"));
        }
        if auth == AuthMode::Credentials {
            return Err(DecisionError::new(
                401,
                "sign in: this bridge authenticates operators with their own password",
            ));
        }
        let op = &by.operator;
        if !sessions.contains_key(op) {
            let grants = murmur_decide::Grants {
                engage: engage_operators.contains(op),
            };
            let s = engine
                .open_operator_session_with(op.clone(), grants)
                .map_err(engine_err)?;
            sessions.insert(op.clone(), s);
        }
        sessions
            .get(op)
            .ok_or_else(|| DecisionError::new(500, "operator session missing"))
    }

    // ---- requests -------------------------------------------------------------------------

    /// A human's intent: `POST /api/intents`, and the legacy `POST /api/tasks`. Malformed
    /// requests (unknown task or vehicle, missing parameters) are refused before an intent
    /// exists, as before. Auto-approved intents are dispatched at once.
    pub async fn submit(
        &self,
        by: &Actor,
        req: IntentRequest,
    ) -> Result<Outcome, DecisionError> {
        self.submit_stepped(by, req, None).await
    }

    /// [`Decision::submit`] with the step-up `crate::auth` checked for it: a nomination that
    /// accepts lost vehicles quotes it when the policy lists `accept_unknown`.
    pub async fn submit_stepped(
        &self,
        by: &Actor,
        req: IntentRequest,
        step: Option<crate::auth::StepUpChecked>,
    ) -> Result<Outcome, DecisionError> {
        if matches!(req.task.as_str(), "collect" | "cover") {
            return self.submit_space(by, &req).await;
        }
        if req.task == "engage" {
            return self.submit_engage(by, &req, step).await;
        }
        self.check_vehicle_task(&req)?;
        let proposal = proposal(&req)?;
        self.prefetch_grouped(&proposal.task, &proposal.uids, proposal.group.as_ref()).await;
        let out = {
            let mut guard = self.lock();
            let core = &mut *guard;
            let world = self.snapshot();
            let session = Self::session(&mut core.engine, &mut core.sessions, &core.logins, by, &self.engage_operators, self.auth)?;
            let id = core
                .engine
                .submit(
                    session.authority(),
                    proposal,
                    &world,
                    &self.terrain.oracle(),
                )
                .map_err(engine_err)?
                .id();
            self.after_decision(core, id)
        };
        self.publish();
        out
    }

    /// `POST /api/intents/preview`: an operator's dry run of a vehicle task, the checks and the
    /// policy decision it would get now; nothing is created and nothing is logged
    /// ([`murmur_decide::Engine::dry_run_for_operator`]). `would_reach` is `approved` (and
    /// `submission_authorizes` true) where the operator's own submission would be the approval:
    /// a situation's runner asks before a scripted id submits an opening order, and sends such
    /// an order to a person instead.
    pub async fn operator_dry_run(&self, by: &Actor, req: IntentRequest) -> Result<Value, DecisionError> {
        if !matches!(req.task.as_str(), "orbit" | "patrol" | "hold" | "rtl" | "track" | "identify" | "transit" | "lay") {
            return Err(DecisionError::new(
                422,
                "an operator's dry run takes a vehicle task (orbit, patrol, hold, rtl, track, identify, transit, lay)",
            ));
        }
        self.check_vehicle_task(&req)?;
        let proposal = proposal(&req)?;
        self.prefetch_grouped(&proposal.task, &proposal.uids, proposal.group.as_ref()).await;
        let (task, uids) = (proposal.task.clone(), proposal.uids.clone());
        let preview = {
            let guard = self.lock();
            let world = self.snapshot();
            guard
                .engine
                .dry_run_for_operator(by.operator(), proposal, &world, &self.terrain.oracle())
                .map_err(engine_err)?
        };
        let mut v = serde_json::to_value(&preview).unwrap_or(Value::Null);
        add_mine_preview(&mut v, &task);
        v["operator"] = json!(by.operator().as_str());
        v["submission_authorizes"] = json!(preview.would_reach == State::Approved);
        v["note"] = json!("a dry run: nothing was created or logged");
        // rules 22: the legs the planner routed (or could not), for the map
        v["routes"] = routes_json(&self.planned_routes(&task, &uids));
        // information only, after the decision and outside the lock (docs/LINK-COVERAGE.md)
        if !uids.is_empty() {
            v["link_coverage"] = self.link_coverage(&task, &uids).await;
        }
        Ok(v)
    }

    /// The predicted link along each vehicle's route for an order (docs/LINK-COVERAGE.md,
    /// `crate::coverage`): the transit, task path and return the engine's route geometry lays
    /// out (`murmur_decide::route::route_for`), each predicted by the link emulator's own
    /// geometry. Information only: read outside the decision lock, never logged, never a check.
    pub async fn link_coverage(&self, task: &Task, uids: &[DUid]) -> Value {
        let spec = Self::prefetch_spec(self.clock.now(), task, uids);
        let mut world = self.snapshot().subset_for(&spec);
        // rules 22: along the legs as the planner routes them
        world.route_plans = self.planned_routes(task, uids);
        let routes = uids
            .iter()
            .map(|u| crate::coverage::VehicleRoute {
                uid: bridge_uid(u),
                route: match world.vehicles.get(u) {
                    Some(v) => murmur_decide::route::route_for(&spec, v, &world, &self.rules),
                    None => Err(format!("no vehicle with uid {u}")),
                },
            })
            .collect();
        // the failsafe's chance over the order's own time on station: an identify order's is the
        // scenario's (`murmur_decide::identify::on_station_s`, its deadline's); every other kind
        // keeps the predictor's
        let on_station_s = match task {
            Task::Identify { .. } => murmur_decide::identify::on_station_s(&self.rules),
            _ => murmur_linkemu::coverage::ON_STATION_S,
        };
        self.world.coverage().order_answer(&self.world, routes, on_station_s).await
    }

    /// [`Self::link_coverage`] for a request as the dry run takes it (a vehicle task or an
    /// engagement nomination).
    pub async fn link_coverage_for(&self, req: &IntentRequest) -> Result<Value, DecisionError> {
        let p = match req.task.as_str() {
            "engage" => engage::proposal(req, self.clock.now())?,
            "collect" | "cover" => {
                return Err(DecisionError::new(422, "a space task has no vehicle route"));
            }
            _ => proposal(req)?,
        };
        if p.uids.is_empty() {
            return Err(DecisionError::new(422, "name the vehicles (uids, or uid)"));
        }
        Ok(self.link_coverage(&p.task, &p.uids).await)
    }

    /// A human's engagement nomination: never approved at submission (the engine's floor);
    /// it waits in the inbox for operators with engagement authority.
    async fn submit_engage(
        &self,
        by: &Actor,
        req: &IntentRequest,
        step: Option<crate::auth::StepUpChecked>,
    ) -> Result<Outcome, DecisionError> {
        self.check_vehicles(&req.uids)?;
        let proposal = engage::proposal(req, self.clock.now())?;
        self.prefetch(&proposal.task, &proposal.uids).await;
        let out = {
            let mut guard = self.lock();
            let core = &mut *guard;
            let world = self.snapshot();
            let session =
                Self::session(&mut core.engine, &mut core.sessions, &core.logins, by, &self.engage_operators, self.auth)?;
            // rules 6: the operator's acceptances of lost vehicles, as the check showed them
            // (only with engagement authority: 403 otherwise); rules 16: and of lost contacts
            let accept: Vec<(DUid, Option<Time>)> =
                req.engage.accept_unknown.iter().map(engage::AcceptUnknown::engine).collect();
            let contacts: Vec<(String, Time)> = req.engage.accept_lost.iter().map(engage::AcceptLost::engine).collect();
            // rules 19: and of live tracks as behaving now (their facts now)
            let behaving: Vec<String> = req.engage.accept_behaving.iter().map(|a| a.track.clone()).collect();
            let submitted = if accept.is_empty() && contacts.is_empty() && behaving.is_empty() {
                core.engine
                    .submit(session.authority(), proposal, &world, &self.terrain.oracle())
            } else {
                let Some(auth) = session.engagement_authority() else {
                    return Err(DecisionError::new(
                        403,
                        format!(
                            "{by} has no engagement authority: only an operator with it accepts a {}",
                            if !behaving.is_empty() {
                                "live track as behaving now"
                            } else if contacts.is_empty() {
                                "lost vehicle"
                            } else {
                                "lost vehicle or contact"
                            }
                        ),
                    ));
                };
                let step = Self::mint_step(&mut core.engine, session, by, step)?;
                core.engine.submit_accepting_all(
                    auth,
                    step,
                    proposal,
                    &accept,
                    &contacts,
                    &behaving,
                    &world,
                    &self.terrain.oracle(),
                )
            };
            let id = submitted.map_err(engine_err)?.id();
            self.after_decision(core, id)
        };
        self.publish();
        out
    }

    /// Every named vehicle is in the fleet (404 otherwise).
    /// A vehicle task's request, as the task layer would take it (known vehicles, a known
    /// task, its parameters); rules 21: an identify order's vehicles (its orbit is the
    /// engine's).
    fn check_vehicle_task(&self, req: &IntentRequest) -> Result<(), DecisionError> {
        if req.task == "identify" {
            return self.check_vehicles(&req.uids);
        }
        let order = TaskRequest {
            task: req.task.clone(),
            uids: req.uids.clone(),
            params: req.params.clone(),
        };
        match TaskOrder::new(order, &self.fleet()) {
            Ok(_) => Ok(()),
            Err(e @ OrderError::UnknownVehicles(_)) => Err(DecisionError::new(404, e.to_string())),
            Err(e) => Err(DecisionError::new(400, e.to_string())),
        }
    }

    fn check_vehicles(&self, uids: &[Uid]) -> Result<(), DecisionError> {
        let fleet = self.fleet();
        let missing: Vec<String> = uids
            .iter()
            .filter(|u| !fleet.contains_key(u))
            .map(ToString::to_string)
            .collect();
        if missing.is_empty() {
            Ok(())
        } else {
            Err(DecisionError::new(
                404,
                format!("unknown vehicles [{}]", missing.join(", ")),
            ))
        }
    }

    /// A human's collect or cover. The space query runs before the decision lock is taken
    /// ([`Self::lock_with_space`]; SGP4 over the cached elements: milliseconds for a
    /// collect at the scenario area, seconds for a week of Starlink coverage over the area's
    /// nine points), and the engine decides on that answer under the lock; a cover is never
    /// computed under it.
    async fn submit_space(&self, by: &Actor, req: &IntentRequest) -> Result<Outcome, DecisionError> {
        let proposal = space::proposal(
            &req.task,
            !req.uids.is_empty(),
            &req.space,
            req.rationale.as_deref(),
        )?;
        let out = {
            let mut guard = self.lock_with_space(&proposal.task).await;
            let core = &mut *guard;
            let world = self.snapshot();
            let session = Self::session(&mut core.engine, &mut core.sessions, &core.logins, by, &self.engage_operators, self.auth)?;
            let id = core
                .engine
                .submit(
                    session.authority(),
                    proposal,
                    &world,
                    &self.terrain.oracle(),
                )
                .map_err(engine_err)?
                .id();
            self.after_decision(core, id)
        };
        self.publish();
        out
    }

    /// Approve a pending intent (re-checked against the current world; voided if the
    /// picture no longer holds), then dispatch it. Tests' shorthand for
    /// [`Self::approve_seen`] without a preview (which an engagement needs).
    #[cfg(test)]
    pub async fn approve(
        &self,
        by: &Actor,
        id: u64,
        note: Option<String>,
    ) -> Result<Outcome, DecisionError> {
        self.approve_with(by, id, note, None, false).await
    }

    /// `POST /api/intents/{id}/picture`: what an operator with engagement authority would
    /// sign (the engine's picture token: the plan, the track's identity, valid
    /// `token_ttl_s`, bound to their session). The console shows it and the signature quotes
    /// its `id`.
    pub fn issue_picture(&self, by: &Actor, id: u64) -> Result<Value, DecisionError> {
        let id = IntentId(id);
        let mut guard = self.lock();
        let core = &mut *guard;
        let world = self.snapshot();
        let session = Self::session(&mut core.engine, &mut core.sessions, &core.logins, by, &self.engage_operators, self.auth)?;
        let Some(auth) = session.engagement_authority() else {
            return Err(DecisionError::new(
                403,
                match self.auth {
                    AuthMode::Credentials => format!("{by} has no engagement authority (their credential does not hold it): nothing to sign"),
                    AuthMode::Dev => format!("{by} has no engagement authority (MURMUR_ENGAGE_OPERATORS): nothing to sign"),
                },
            ));
        };
        let token = core
            .engine
            .issue_picture(id, auth, &world)
            .map_err(|e| self.with_intent(core, id, engine_err(e)))?;
        Ok(serde_json::to_value(&token).unwrap_or(Value::Null))
    }

    /// [`Self::approve`] with what the signature needs: an engagement's quotes the picture
    /// token its signer was shown (`token`, from [`Self::issue_picture`]); the engine refuses
    /// it when the token expired, is another session's, or its plan or track facts no longer
    /// hold. Any other intent whose dispatch would stop an engagement in play on its vehicles
    /// needs `acknowledge` (the engine refuses it otherwise, and logs what was acknowledged).
    #[cfg(test)]
    pub async fn approve_with(
        &self,
        by: &Actor,
        id: u64,
        note: Option<String>,
        token: Option<u64>,
        acknowledge: bool,
    ) -> Result<Outcome, DecisionError> {
        self.approve_stepped(by, id, note, token, acknowledge, None).await
    }

    /// [`Self::approve_with`] after a step-up: `step` says `crate::auth` just checked the
    /// approver's password again, for this login. The engine logs the step-up under the
    /// session (`operator.action step_up`) and the signature quotes it; a consequential
    /// signature (every engagement's, any tier with `step_up`) is refused without one in a
    /// credentials run (401).
    pub async fn approve_stepped(
        &self,
        by: &Actor,
        id: u64,
        note: Option<String>,
        token: Option<u64>,
        acknowledge: bool,
        step: Option<crate::auth::StepUpChecked>,
    ) -> Result<Outcome, DecisionError> {
        let id = IntentId(id);
        let (task, uids, group) = {
            let core = self.lock();
            let i = core
                .engine
                .intent(id)
                .ok_or_else(|| DecisionError::new(404, format!("unknown intent {id}")))?;
            (i.spec().task.clone(), i.spec().uids.clone(), i.spec().group().cloned())
        };
        if matches!(task, Task::Engage { .. }) {
            // the plan this signature would be on: the frozen one, or the token's
            let plan = {
                let core = self.lock();
                core.engine
                    .intent(id)
                    .and_then(|i| i.engagement())
                    .and_then(|e| e.plan.as_ref())
                    .map(|p| p.preview.goal())
                    .or_else(|| {
                        token
                            .and_then(|t| core.engine.picture_token(t))
                            .map(|t| t.plan.goal())
                    })
            };
            self.prefetch_engage(&task, &uids, plan).await;
        } else {
            self.prefetch_grouped(&task, &uids, group.as_ref()).await;
        }
        let out = {
            let mut guard = self.lock_with_space(&task).await;
            let core = &mut *guard;
            let world = self.snapshot();
            let session = Self::session(&mut core.engine, &mut core.sessions, &core.logins, by, &self.engage_operators, self.auth)?;
            // rules 8: the password was just checked again for this login: log the step-up
            // under its session, for this signature to quote
            let step = Self::mint_step(&mut core.engine, session, by, step)?;
            let oracle = self.terrain.oracle();
            let r = if matches!(task, Task::Lay { .. }) {
                // rules 27: a lay order is signed as an engagement is, by an operator with
                // engagement authority (the engine refuses anyone else, logged)
                match session.engagement_authority() {
                    Some(auth) => core.engine.approve_lay(id, auth, note, step, &world, &oracle).map(|_| ()),
                    None => core.engine.approve(id, session.authority(), note, &world, &oracle).map(|_| ()),
                }
            } else if matches!(task, Task::Engage { .. }) {
                match (session.engagement_authority(), token, step) {
                    (Some(auth), Some(token), Some(s)) => core
                        .engine
                        .approve_engagement_stepped(id, auth, s, note, token, &world, &oracle)
                        .map(|_| ()),
                    (Some(auth), Some(token), None) => core
                        .engine
                        .approve_engagement(id, auth, note, token, &world, &oracle)
                        .map(|_| ()),
                    (Some(_), None, _) => {
                        return Err(DecisionError::new(
                            400,
                            "an engagement signature quotes the picture you were shown: ask for it first (POST /api/intents/{id}/picture) and send its token",
                        ));
                    }
                    (None, _, _) => core
                        .engine
                        .approve(id, session.authority(), note, &world, &oracle)
                        .map(|_| ()),
                }
            } else if let Some(s) = step {
                core.engine
                    .approve_stepped(id, session.authority(), s, note, acknowledge, &world, &oracle)
                    .map(|_| ())
            } else if acknowledge {
                core.engine
                    .approve_acknowledging(id, session.authority(), note, &world, &oracle)
                    .map(|_| ())
            } else {
                core.engine
                    .approve(id, session.authority(), note, &world, &oracle)
                    .map(|_| ())
            };
            match r {
                Ok(()) => self.after_decision(core, id),
                Err(e) => Err(self.with_intent(core, id, engine_err(e))),
            }
        };
        self.publish();
        out
    }

    pub fn reject(
        &self,
        by: &Actor,
        id: u64,
        note: Option<String>,
    ) -> Result<Outcome, DecisionError> {
        let id = IntentId(id);
        let out = {
            let mut guard = self.lock();
            let core = &mut *guard;
            let session = Self::session(&mut core.engine, &mut core.sessions, &core.logins, by, &self.engage_operators, self.auth)?;
            let kept = note.clone();
            match core.engine.reject(id, session.authority(), note) {
                Ok(_) => {
                    // display only, for agents: the engine keeps no note on the intent
                    self.remember_rejection(id.0, by.operator(), kept.as_deref());
                    Ok(self.outcome(core, id))
                }
                Err(e) => Err(self.with_intent(core, id, engine_err(e))),
            }
        };
        self.publish();
        out
    }

    /// Withdraw an intent before dispatch, or (rules 11) a dispatched collect or cover:
    /// the engine reports what the cancel means for the order and aborts it; the space
    /// executor stops following it.
    pub fn cancel(
        &self,
        by: &Actor,
        id: u64,
        note: Option<String>,
    ) -> Result<Outcome, DecisionError> {
        let out = self.withdraw_locked(&mut self.lock(), by, IntentId(id), note);
        self.publish();
        out
    }

    fn withdraw_locked(
        &self,
        core: &mut Core,
        by: &Actor,
        id: IntentId,
        note: Option<String>,
    ) -> Result<Outcome, DecisionError> {
        let session = Self::session(&mut core.engine, &mut core.sessions, &core.logins, by, &self.engage_operators, self.auth)?;
        let note = note.unwrap_or_else(|| "cancelled".into());
        match core.engine.cancel(id, session.authority(), &note) {
            Ok(i) => {
                // rules 11: a dispatched space task: the engine's report, for the run's card
                let report = (i.state() == State::Aborted)
                    .then(|| i.space_order().map(|o| o.resource().clone()))
                    .flatten()
                    .and_then(|res| i.op_details().get(&res).cloned());
                if let Some(detail) = report
                    && let Some(run) = core.space_runs.get_mut(&id)
                {
                    let now = self.clock.now();
                    let scen = core.engine.scenario_map().scenario(now);
                    run.cancel(now, scen, detail);
                }
                Ok(self.outcome(core, id))
            }
            Err(e) => Err(self.with_intent(core, id, engine_err(e))),
        }
    }

    /// Log something an operator did outside the intent flow (a track declaration, an
    /// acknowledgement) as `operator.action`, under their session.
    pub fn record_action(
        &self,
        by: &Actor,
        action: &str,
        detail: &str,
    ) -> Result<(), DecisionError> {
        let mut guard = self.lock();
        let core = &mut *guard;
        let session = Self::session(&mut core.engine, &mut core.sessions, &core.logins, by, &self.engage_operators, self.auth)?;
        core.engine
            .record_operator_action(session.authority(), action, detail)
            .map_err(engine_err)
    }

    /// Log what an operator's console showed for a pending intent (`operator.view`, Phase
    /// G): `POST /api/operator/view`. Unknown intent 404, malformed view 422, an `open` or
    /// `decide` view of an intent no longer waiting for a decision 409, more than
    /// [`VIEW_BURST`] views at once (refilled at [`VIEW_RATE_PER_S`] a second) 429.
    pub fn record_view(
        &self,
        by: &Actor,
        id: u64,
        view: OperatorView,
    ) -> Result<(), DecisionError> {
        let mut guard = self.lock();
        let core = &mut *guard;
        let mono = clock::mono();
        let budget = core.view_budget.entry(by.operator().clone()).or_insert((VIEW_BURST, mono));
        budget.0 = (budget.0 + (mono - budget.1).max(0.0) * VIEW_RATE_PER_S).min(VIEW_BURST);
        budget.1 = mono;
        if budget.0 < 1.0 {
            return Err(DecisionError::new(
                429,
                "too many view events: this is instrumentation, a few per card",
            ));
        }
        budget.0 -= 1.0;
        let session = Self::session(&mut core.engine, &mut core.sessions, &core.logins, by, &self.engage_operators, self.auth)?;
        core.engine
            .record_operator_view(session.authority(), IntentId(id), view)
            .map_err(|e| match e {
                EngineError::Proposal(p) => DecisionError::new(422, p.to_string()),
                e => engine_err(e),
            })
    }

    fn with_intent(&self, core: &Core, id: IntentId, mut e: DecisionError) -> DecisionError {
        if let Some(i) = core.engine.intent(id) {
            if let Some(last) = i.history().last()
                && !e.detail.contains(&last.reason)
            {
                e.detail = format!("{}: {}", e.detail, last.reason);
            }
            e.intent = serde_json::to_value(i).ok();
        }
        e
    }

    fn outcome(&self, core: &Core, id: IntentId) -> Outcome {
        let intent = core.engine.intent(id);
        Outcome {
            id,
            state: intent.map_or(State::Proposed, Intent::state),
            intent: intent.map_or(Value::Null, |i| intent_json(i, None, self.tol())),
            tasking: core.taskings.get(&id).map(|t| t.snapshot()),
            authorization: intent.and_then(authorization_json),
            space: core.space_runs.get(&id).map(space::SpaceRun::json),
        }
    }

    /// After submit or approve: dispatch what may run, report the rest as it stands.
    fn after_decision(&self, core: &mut Core, id: IntentId) -> Result<Outcome, DecisionError> {
        let state = core.engine.intent(id).map(Intent::state);
        if matches!(state, Some(State::AutoApproved | State::Approved)) {
            self.dispatch(core, id)?;
        }
        Ok(self.outcome(core, id))
    }

    /// The one place an [`AuthorizedOrder`] is made: from the engine's `DispatchOrder`.
    fn dispatch(&self, core: &mut Core, id: IntentId) -> Result<(), DecisionError> {
        let fleet = self.fleet();
        let spec = core
            .engine
            .intent(id)
            .ok_or_else(|| DecisionError::new(404, format!("unknown intent {id}")))?
            .spec()
            .clone();
        if spec.task.is_space() {
            return self.dispatch_space(core, id);
        }
        if matches!(spec.task, Task::Engage { .. }) {
            return self.dispatch_engage(core, id);
        }
        // rules 34: a group order goes out as its member orders, each on its own
        if murmur_decide::group::is_group(&spec, &self.rules) {
            return self.dispatch_group(core, id);
        }
        // the task layer must accept it before the engine marks it dispatched (rules 21: an
        // identify order as the orbit its last passing check laid out)
        let task = match (&spec.task, core.engine.intent(id).and_then(|i| i.identify_plan())) {
            (Task::Identify { .. }, Some(p)) => Task::Orbit {
                center: p.center,
                radius_m: p.radius_m,
            },
            _ => spec.task.clone(),
        };
        if let Err(e) = task_request(&task, &spec.uids)
            .and_then(|r| TaskOrder::new(r, &fleet).map_err(|e| e.to_string()))
        {
            core.engine
                .void(id, &format!("the task layer can't take it: {e}"))
                .map_err(engine_err)?;
            return Ok(());
        }
        // rules 5: dispatched when the link can carry it to every vehicle, else queued
        self.dispatch_vehicles(core, id)
    }

    /// Older orders still waiting for these vehicles are superseded (voided), and an
    /// engagement in play on one of them (pending, approved or under way) is stopped with
    /// that cause: the newest order stands. A newer order is never voided by an older one's
    /// dispatch (rules 5: an older queued order that comes out of the queue after it).
    fn supersede(&self, core: &mut Core, id: IntentId, uids: &[DUid]) {
        // rules 7: the engagements first, right after the dispatch (the engine and replay take
        // a superseding order only in the step that dispatched it, nothing logged between)
        let rules7 = self.rules.rules_version >= rules::QUEUE_FOLLOWUPS_SINCE;
        if rules7 {
            self.stop_superseded_engagements(core, id, uids);
        }
        let took: BTreeSet<&DUid> = uids.iter().collect();
        let stale: Vec<(IntentId, DUid)> = core
            .engine
            .intents()
            .filter(|i| {
                i.id() < id
                    && !matches!(i.spec().task, Task::Engage { .. })
                    && matches!(
                        i.state(),
                        State::PendingApproval | State::Approved | State::Queued
                    )
            })
            .filter_map(|i| {
                let u = i.spec().uids.iter().find(|u| took.contains(u))?;
                Some((i.id(), u.clone()))
            })
            .collect();
        for (other, uid) in stale {
            let why = format!("superseded: {id} was dispatched to vehicle {uid}");
            if let Err(e) = core.engine.void(other, &why) {
                eprintln!("decision: void {other}: {e}");
            }
        }
        if !rules7 {
            self.stop_superseded_engagements(core, id, uids);
        }
    }

    /// A collect or cover: the engine releases its order (`intent.dispatched`), the space
    /// executor reports its first state (`tasked` or `watching`) at once.
    fn dispatch_space(&self, core: &mut Core, id: IntentId) -> Result<(), DecisionError> {
        let answer = core
            .engine
            .intent(id)
            .and_then(|i| i.space_answer().cloned());
        let run = match core.engine.dispatch_order(id).map_err(engine_err)? {
            Order::Collect(o) => space::SpaceRun::collect(o),
            Order::Cover(o) => space::SpaceRun::cover(o, answer.as_ref()),
            Order::Vehicles(_) | Order::Engage(_) => {
                return Err(DecisionError::new(500, SPACE_NOT_VEHICLES));
            }
        };
        core.space_runs.insert(id, run);
        self.step_space(core, &[id]);
        Ok(())
    }

    /// Advance space runs to the current scenario time: log what they report as op
    /// states, finish the intents whose run ended, and keep the last finished ones.
    fn step_space(&self, core: &mut Core, ids: &[IntentId]) {
        let now = self.clock.now();
        let map = core.engine.scenario_map();
        let Core {
            engine, space_runs, ..
        } = core;
        for id in ids {
            let Some(run) = space_runs.get_mut(id) else {
                continue;
            };
            if run.finished() {
                continue;
            }
            let resource = run.resource().clone();
            for r in run.step(now, &map) {
                if let Err(e) = engine.record_op_state(*id, &resource, r.state, &r.detail) {
                    eprintln!("decision: op state: {e}");
                }
            }
            if let Some(outcome) = run.outcome().cloned()
                && let Err(e) = engine.finish(*id, outcome)
            {
                eprintln!("decision: finish {id}: {e}");
            }
        }
        let finished: Vec<IntentId> = space_runs
            .iter()
            .filter(|(_, r)| r.finished())
            .map(|(id, _)| *id)
            .collect();
        for id in finished
            .iter()
            .take(finished.len().saturating_sub(space::KEEP_FINISHED))
        {
            space_runs.remove(id);
        }
    }

    fn follow_space(&self, core: &mut Core) {
        let ids: Vec<IntentId> = core
            .space_runs
            .iter()
            .filter(|(_, r)| !r.finished())
            .map(|(id, _)| *id)
            .collect();
        if !ids.is_empty() {
            self.step_space(core, &ids);
        }
    }

    /// The space part of the console's state: the scenario clock as a map from the
    /// bridge clock, and every collect and cover run (newest first).
    fn space_json(&self, core: &Core) -> Value {
        json!({
            "clock": core.engine.scenario_map(),
            "loaded": core.engine.space_segment().is_some(),
            // rules 11: a running collect or cover may be cancelled
            "cancellable": self.rules.rules_version >= rules::SPACE_FOLLOWUPS_SINCE,
            "runs": core.space_runs.values().rev().map(space::SpaceRun::json).collect::<Vec<_>>(),
        })
    }

    /// Rules 11: what the space executor asks of the operator: a collect or cover found no
    /// longer feasible by a re-check (missed; a collect's report lists the fresh options),
    /// and a re-check whose later answer could not be computed (the task runs on unknown).
    fn space_alerts(&self, core: &Core, now_wall: f64) -> Vec<alerts::Alert> {
        core.space_runs
            .values()
            .filter_map(|run| run.alert(now_wall))
            .collect()
    }

    /// `GET /api/space/runs`.
    pub fn space_runs_json(&self) -> Value {
        let core = self.lock();
        self.space_json(&core)
    }

    // ---- world --------------------------------------------------------------------------

    /// The catalog the decision facts come from now: with our sensors' reaches under the
    /// sensing model in force (`Tracks::sensing_model`), which the engine reads for an
    /// engagement's assessment and every decision logs with its facts. On the legacy model
    /// (the v1 and v2 worlds, the Phase G stacks) and without a track store, `range_m` alone,
    /// as before the physical reaches existed (bd murmur-1u4, docs/SENSING.md).
    fn facts_catalog(&self) -> &Catalog {
        match self.tracks().map(|t| t.sensing_model()) {
            Some(crate::tracks::truth::SensingModel::Physical) => &self.catalog_physical,
            Some(crate::tracks::truth::SensingModel::Legacy) | None => &self.catalog,
        }
    }

    fn snapshot(&self) -> murmur_decide::WorldSnapshot {
        let tracks = self.tracks();
        let mut w = snapshot::build(
            &self.world,
            self.facts_catalog(),
            &self.areas,
            self.clock.now(),
            tracks.as_deref(),
            // rules 30: each vehicle's own lost-link failsafe
            self.rules.node_loss(),
            // rules 33: each vehicle's own look at a track, how sure and by which sensor
            self.rules.identify_criteria(),
        );
        // rules 32: each vehicle's sensors' reach now, as the tick last prepared it
        if self.rules.reach_now()
            && let Some(t) = tracks.as_deref()
        {
            snapshot::fill_reach(&mut w, t);
        }
        w
    }

    /// Rules 32 (bd murmur-ahss): each vehicle's sensors' reach under the conditions where it is
    /// now, computed outside the decision lock before each tick takes it (`Tracks::prepare_reach`),
    /// for the snapshots until the next ([`Self::snapshot`]). Nothing under older rules.
    fn prepare_reach(&self) {
        if self.rules.reach_now()
            && let Some(t) = self.tracks()
        {
            t.prepare_reach(&self.world);
        }
    }

    /// Rules 30 (docs/NODE-LOSS.md section 3): where each of our silent vehicles can be now, as
    /// an engagement's friendly keep-out would count it (`Engine::silent_regions`), on the world
    /// a decision reads, changed first by `adjust` (the headless check of the regions against the
    /// truth fills in each vehicle's own lost-link failsafe there, which this bridge does not read
    /// yet). Read-only and never logged; empty under older rules. Only the headless check reads it
    /// so far (the console's SILENT region, docs/NODE-LOSS.md stage 5, is to).
    #[cfg_attr(not(murmur_headless), allow(dead_code))]
    pub fn silent_regions(
        &self,
        adjust: impl FnOnce(&mut murmur_decide::WorldSnapshot),
    ) -> BTreeMap<DUid, murmur_decide::silent::Region> {
        let mut w = self.snapshot();
        adjust(&mut w);
        let at = w.t;
        self.lock().engine.silent_regions(&w, at)
    }

    /// The track picture alone, as [`Self::snapshot`] has it (`t`, `tracks`, `track_ais`; no
    /// vehicles, areas or identity levels): for the engine steps that read nothing else
    /// (`Engine::step_lost`, `Engine::lost_claims`, `Engine::step_identification`). Saturation's
    /// fleet of 3,602 made the whole snapshot a large share of each tick (bd murmur-jvdc).
    fn track_picture(&self) -> murmur_decide::WorldSnapshot {
        snapshot::tracks_only(self.clock.now(), self.tracks().as_deref())
    }

    /// Rules 17: while a safety command the domain rule let go with a warning (an rtl whose way
    /// home crosses land, `CheckResult::warning`) runs, an inbox alert says where, so a person
    /// can send a safer order. It clears when the vehicle's op ends or another order replaces it.
    fn route_alerts(
        &self,
        core: &Core,
        ops: &[crate::tasks::OpSnapshot],
        fleet: &BTreeMap<Uid, Arc<VehicleCell>>,
        now_wall: f64,
    ) -> Vec<alerts::Alert> {
        if !self.rules.route_surface() {
            return Vec::new();
        }
        // each intent's domain and geofence checks that carry a warning, by vehicle, its first
        // for each: looked up for each op, not searched for among every check of a hundred
        // vehicles' order (bd murmur-jvdc)
        let mut warned: BTreeMap<u64, BTreeMap<DUid, (rules::RuleId, String)>> = BTreeMap::new();
        ops.iter()
            .filter(|op| !op.state.is_terminal())
            .filter_map(|op| {
                let by_uid = warned.entry(op.intent_id).or_insert_with(|| {
                    let mut by_uid = BTreeMap::new();
                    if let Some(i) = core.engine.intent(IntentId(op.intent_id)) {
                        for c in i.checks() {
                            if matches!(c.rule, rules::RuleId::Domain | rules::RuleId::Geofence)
                                && let (Some(u), Some(w)) = (&c.uid, &c.warning)
                            {
                                by_uid.entry(u.clone()).or_insert((c.rule, w.clone()));
                            }
                        }
                    }
                    by_uid
                });
                if by_uid.is_empty() {
                    return None;
                }
                // rules 27: an rtl across one of our minefields (the geofence's warning) too
                let (rule, warning) = by_uid.get(&duid(op.uid)).cloned()?;
                Some(alerts::Alert {
                    id: if rule == rules::RuleId::Geofence { format!("route:{}:minefield", op.id) } else { format!("route:{}", op.id) },
                    kind: if rule == rules::RuleId::Geofence { "path_crosses_minefield" } else { "path_crosses_land" },
                    severity: alerts::Severity::High,
                    uid: op.uid,
                    callsign: fleet.get(&op.uid).and_then(|c| alerts::callsign(c)),
                    detail: warning,
                    since_t: op.history.first().map_or(now_wall, |h| h.t),
                    op_id: Some(op.id),
                    intent_id: Some(op.intent_id),
                })
            })
            .collect()
    }

    /// Ask tidewater for the task's waypoints first, if some target must stay on water or
    /// land (the engine's oracle then answers from the cache); rules 17: and the points along
    /// each leg of their routes, from where they are now.
    async fn prefetch(&self, task: &Task, uids: &[DUid]) {
        self.prefetch_grouped(task, uids, None).await
    }

    /// [`Self::prefetch`] of an order with its group spec (rules 34: its spread, layer base and
    /// lanes lay its members out; none: the kind's defaults).
    async fn prefetch_grouped(&self, task: &Task, uids: &[DUid], group: Option<&murmur_decide::group::GroupSpec>) {
        // nothing to fetch with no tidewater (the baked grid answers under the lock as it is)
        if !self.terrain.fetches() {
            return;
        }
        if matches!(task, Task::Engage { .. }) {
            return self.prefetch_engage(task, uids, None).await;
        }
        // only when some target must keep to water or land (no world snapshot otherwise)
        if !self.needs_surface(uids) {
            return;
        }
        let world = self.snapshot();
        // rules 34: a group order's terrain is its members' shares' (each member's own way to its
        // slot, ring or lane), laid out on the world now as its check will lay it out
        if let Some(specs) = self.group_member_specs(task, uids, &world, group) {
            for ms in specs {
                self.prefetch_in(&world, &ms.task, &ms.uids).await;
            }
            return;
        }
        self.prefetch_in(&world, task, uids).await;
    }

    /// [`Self::prefetch`] of a vehicle task on a world snapshot already taken (the queued
    /// intents' prefetch takes one for all of them).
    async fn prefetch_in(&self, world: &murmur_decide::WorldSnapshot, task: &Task, uids: &[DUid]) {
        if !self.needs_surface(uids) {
            return;
        }
        let spec = Self::prefetch_spec(self.clock.now(), task, uids);
        let mut world = world.subset_for(&spec);
        // rules 27: our live fields, which the planner routes round as the decision will
        world.minefields = self.lock().engine.minefields_for(&spec, &world);
        // rules 21: an identify order's waypoints are its orbit's, laid out round its track
        let view = murmur_decide::identify::orbit_view(&spec, &world, &self.rules).into_owned();
        if let Some(path) = view.task.path() {
            self.terrain.prefetch(&path.points).await;
        }
        // rules 17: the points along each leg the domain rule judges, from where they are now
        // (a vehicle that moves before the decision finds each answered from a sample near it)
        if self.rules.route_surface() {
            let points = murmur_decide::route::along_points(&view, &world, &self.rules);
            if !points.is_empty() {
                self.terrain.prefetch(&points).await;
            }
        }
        // rules 22: the cells of the planner's grid for each leg it will route, then the points
        // along the routed legs, so the engine plans and judges them from the cache under its lock
        if self.rules.route_plan() {
            let grid = murmur_decide::plan::grid_points(&view, &world, &self.terrain.oracle(), &self.rules);
            if !grid.is_empty() {
                self.terrain.prefetch(&grid).await;
            }
            let mut routed = world.clone();
            routed.route_plans = murmur_decide::plan::plans_for(&view, &world, &self.terrain.oracle(), &self.rules);
            if !routed.route_plans.is_empty() {
                let points = murmur_decide::route::along_points(&view, &routed, &self.rules);
                if !points.is_empty() {
                    self.terrain.prefetch(&points).await;
                }
            }
        }
    }

    /// Rules 22: the routes the planner lays out for an order on the world now (read-only, from
    /// the terrain cache a prefetch filled): what the dry run and the map show.
    pub(super) fn planned_routes(&self, task: &Task, uids: &[DUid]) -> std::collections::BTreeMap<DUid, Vec<murmur_decide::plan::PlannedLeg>> {
        if !self.rules.route_plan() {
            return Default::default();
        }
        let spec = Self::prefetch_spec(self.clock.now(), task, uids);
        let mut world = self.snapshot().subset_for(&spec);
        // rules 27: round our live fields, as the decision plans
        world.minefields = self.lock().engine.minefields_for(&spec, &world);
        let view = murmur_decide::identify::orbit_view(&spec, &world, &self.rules).into_owned();
        murmur_decide::plan::plans_for(&view, &world, &self.terrain.oracle(), &self.rules)
    }

    /// Whether some of these vehicles must keep to water or land (the catalog's domain).
    fn needs_surface(&self, uids: &[DUid]) -> bool {
        let fleet = self.fleet();
        uids.iter().filter_map(bridge_uid).any(|u| {
            fleet
                .get(&u)
                .and_then(|c| {
                    c.read(|v| {
                        v.identity
                            .as_ref()
                            .and_then(|i| i.str("platform"))
                            .map(str::to_string)
                    })
                })
                .and_then(|p| self.catalog.get(&p).cloned())
                .is_some_and(|p| rules::required_surface(p.domain, p.autopilot).is_some())
        })
    }

    /// The spec a prefetch reads the world for (no intent is made).
    fn prefetch_spec(now: murmur_decide::Time, task: &Task, uids: &[DUid]) -> murmur_decide::IntentSpec {
        murmur_decide::IntentSpec {
            id: IntentId(0),
            created_t: now,
            source: murmur_decide::Source::Human {
                id: OperatorId::new("prefetch"),
            },
            task: task.clone(),
            uids: uids.to_vec(),
            constraints: Constraints::default(),
            rationale: None,
            grouping: Default::default(),
        }
    }

    /// An engagement's effect point, for a boat or ground platform: `plan` (a frozen or
    /// token plan's point), or the preview on the world now; rules 17: and the points along its
    /// way there and home.
    async fn prefetch_engage(&self, task: &Task, uids: &[DUid], plan: Option<LonLat>) {
        if !self.terrain.configured() {
            return;
        }
        let spec = Self::prefetch_spec(self.clock.now(), task, uids);
        let world = self.snapshot().subset_for(&spec);
        if !murmur_decide::engage::surface_needed(&spec, &world) {
            return;
        }
        let point = plan.or_else(|| murmur_decide::engage::terrain_point(&spec, &world, &self.rules));
        if let Some(p) = point {
            self.terrain.prefetch_near(&[p]).await;
        }
        let along = murmur_decide::route::along_points(&spec, &world, &self.rules);
        if !along.is_empty() {
            self.terrain.prefetch(&along).await;
        }
    }

    // ---- the loop -----------------------------------------------------------------------

    /// The loop: once a second, [`Self::tick`] (which holds every engagement's picture);
    /// beside it, its own task fetches terrain for pending engagements, so a slow or
    /// failing terrain service never delays the tick (a gap in holding the picture aborts an
    /// engagement: `picture_gap`).
    pub async fn run(self: Arc<Self>) {
        let prefetcher = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                prefetcher.prefetch_engagements().await;
                // rules 34: the shares a re-form due would move members to, laid out outside the
                // lock, so the tick's step judges them from the cache
                if prefetcher.rules.group_orders() {
                    prefetcher.prefetch_groups().await;
                }
                // queued intents' waypoints: their dequeue re-check reads them from the cache (one
                // world snapshot for all of them: rules 29 queues a fleet's thousands at the start)
                if prefetcher.terrain.fetches() && !prefetcher.terrain.backing_off() {
                    let queued = prefetcher.queued_paths();
                    if !queued.is_empty() {
                        let world = prefetcher.snapshot();
                        for (task, uids) in queued {
                            prefetcher.prefetch_in(&world, &task, &uids).await;
                        }
                    }
                }
            }
        });
        // the console's decisions message, built after each tick but beside it: at Saturation's
        // size it took longer than the tick's own work (bd murmur-jvdc)
        let publisher = self.clone();
        tokio::spawn(async move {
            loop {
                publisher.publish_due.notified().await;
                publisher.publish();
            }
        });
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            crate::perf::time("decision_tick", || self.step());
            self.publish_due.notify_one();
        }
    }

    /// Pending engagements' predicted effect points (they move with their tracks), for the
    /// console's live checks and the signatures (the reach check asks a boat's or UGV's
    /// effect point for land or water). Approved and dispatched engagements are held on
    /// their approval snapshot, which needs no terrain. Skipped for a few seconds after
    /// tidewater fails.
    async fn prefetch_engagements(&self) {
        if !self.terrain.configured() || self.terrain.backing_off() {
            return;
        }
        // each pending engagement with its frozen plan's point, if it has one
        let specs: Vec<(murmur_decide::IntentSpec, Option<LonLat>)> = self
            .lock()
            .engine
            .intents()
            .filter(|i| {
                matches!(i.spec().task, Task::Engage { .. }) && i.state() == State::PendingApproval
            })
            .map(|i| {
                let plan = i
                    .engagement()
                    .and_then(|e| e.plan.as_ref())
                    .map(|p| p.preview.goal());
                (i.spec().clone(), plan)
            })
            .collect();
        if specs.is_empty() {
            return;
        }
        let world = self.snapshot();
        let points: Vec<LonLat> = specs
            .iter()
            .filter_map(|(s, plan)| {
                let w = world.subset_for(s);
                if !murmur_decide::engage::surface_needed(s, &w) {
                    return None;
                }
                plan.or_else(|| murmur_decide::engage::terrain_point(s, &w, &self.rules))
            })
            .collect();
        if !points.is_empty() {
            self.terrain.prefetch_near(&points).await;
        }
        // rules 17: and the points along each one's way there and home, from where it is now
        let along: Vec<LonLat> = specs
            .iter()
            .flat_map(|(s, _)| murmur_decide::route::along_points(s, &world.subset_for(s), &self.rules))
            .collect();
        if !along.is_empty() {
            self.terrain.prefetch(&along).await;
        }
    }

    /// The decision loop's step ([`Self::step`]), then the decisions message for the console
    /// ([`Self::publish`]), for the tests; the loop itself ([`Self::run`]) publishes beside its
    /// steps.
    #[cfg(test)]
    pub fn tick(&self) {
        self.step();
        self.publish();
    }

    /// The decision loop's step, once a second, under the decision lock; it ends with the
    /// batch's anchor ([`Self::commit_anchors`]: every decision logged since the last tick).
    fn step(&self) {
        // rules 32: the sensors' reach now, before the lock is taken (timed only then: an older
        // run's /api/stats reads as before)
        if self.rules.reach_now() {
            crate::perf::time("decision.prepare_reach", || self.prepare_reach());
        }
        {
            let mut guard = self.lock();
            let core = &mut *guard;
            // rules 16: the tracker's drops first: no decision of this tick reads a picture
            // without them
            crate::perf::time("decision.step_lost", || self.step_lost(core));
            if let Err(e) = core.engine.expire_due() {
                eprintln!("decision: expire: {e}");
            }
            crate::perf::time("decision.log_reboots", || self.log_reboots(core));
            crate::perf::time("decision.log_vehicle_events", || self.log_vehicle_events(core));
            // rules 30: our vehicles' standing (a loss a report revoked, a presumption raised or
            // cleared) before this tick's decisions, its struck reports among the evidence (timed
            // only then: an older run's /api/stats reads as before)
            if self.rules.node_loss() {
                crate::perf::time("decision.step_nodes", || self.step_nodes(core));
            }
            crate::perf::time("decision.void_lost", || self.void_lost(core));
            crate::perf::time("decision.follow_queue", || self.follow_queue(core));
            crate::perf::time("decision.follow_resumed", || self.follow_resumed(core));
            // rules 27: the mines the layers reached are laid before their ops' ends finish them
            crate::perf::time("decision.step_lays", || self.step_lays(core));
            crate::perf::time("decision.follow_ops", || self.follow_ops(core));
            // rules 34: the groups in force (drops, re-forms, suspensions), once their members'
            // ends are logged (timed only then: an older run's /api/stats reads as before)
            if self.rules.group_orders() {
                crate::perf::time("decision.step_groups", || self.step_groups(core));
            }
            crate::perf::time("decision.follow_space", || self.follow_space(core));
            // rules 9: observed acts to the engine, the weak-evidence rule, before the
            // pictures are held (they read the ledger it changes)
            crate::perf::time("decision.step_identification", || self.step_identification(core));
            crate::perf::time("decision.step_engagements", || self.step_engagements(core));
            // rules 21: the identify orders' orbits follow their tracks, and their looks end
            crate::perf::time("decision.step_identify", || self.step_identify(core));
            crate::perf::time("decision.write_pointer", || self.write_pointer(core));
            crate::perf::time("decision.write_fleet", || self.write_fleet(core));
            // the batch's anchor: this tick's decisions and those logged since the last tick
            crate::perf::time("decision.commit_anchors", || self.commit_anchors());
        }
        // rules 30: each vehicle's own lost-link failsafe read from it (outside the lock: it
        // only asks the vehicles)
        if self.rules.node_loss() {
            crate::perf::time("decision.read_lost_link", || preload::read_lost_link(&self.world));
        }
    }

    fn log_vehicle_events(&self, core: &mut Core) {
        let mut failsafes: Vec<(DUid, String)> = Vec::new();
        let mut left: Vec<(DUid, String)> = Vec::new();
        for cell in self.world.vehicles() {
            let (events, mission_mode) = cell.write(|v| {
                let events: Vec<_> = v.events.drain(..).collect();
                (events, v.kind.and_then(crate::tasks::caps).map(|c| c.auto))
            });
            for e in &events {
                if let Err(err) = core
                    .engine
                    .record_vehicle_event(&duid(cell.uid), e.kind, &e.text)
                {
                    eprintln!("decision: vehicle event: {err}");
                }
                // a failsafe that took control from the mission (a mode switch, a disarm, a
                // landing: failsafe.rs); one that says nothing of what it did is left to
                // the mode change below
                if e.kind == "failsafe" && failsafe::failsafe_took_over(&e.text) {
                    failsafes.push((duid(cell.uid), e.text.clone()));
                }
                // the platform left the mission mode an intercept flies in: its failsafe's
                // own message may have been lost on the link that failed, and the task layer
                // stops watching the mode once the platform is on station (an orbit keeps
                // orbiting)
                if e.kind == "mode"
                    && let Some(auto) = mission_mode
                    && let Some((from, to)) = e.text.split_once(" -> ")
                    && from.trim() == auto
                    && to.trim() != auto
                {
                    left.push((duid(cell.uid), e.text.clone()));
                }
            }
            self.remember_events(&cell, &events);
        }
        for (uid, text) in left {
            let hit: Vec<IntentId> = core
                .engine
                .intents()
                .filter(|i| {
                    matches!(i.spec().task, Task::Engage { .. })
                        && i.play_state() == State::Dispatched
                        && i.spec().uids.contains(&uid)
                })
                .map(Intent::id)
                .collect();
            for id in hit {
                let why = format!("the platform left its intercept (mode {text})");
                match core.engine.stop_engagement_system(id, &why) {
                    Ok(Some(f)) => self.command_fallback(core, f),
                    Ok(None) => {}
                    Err(e) => eprintln!("decision: stop {id}: {e}"),
                }
            }
        }
        // an engagement whose platform's own failsafe took over is stopped: the platform is
        // no longer flying the intercept, so nothing must be released on it
        for (uid, text) in failsafes {
            let hit: Vec<IntentId> = core
                .engine
                .intents()
                .filter(|i| {
                    matches!(i.spec().task, Task::Engage { .. })
                        && matches!(i.play_state(), State::Approved | State::Dispatched)
                        && i.spec().uids.contains(&uid)
                })
                .map(Intent::id)
                .collect();
            for id in hit {
                match core
                    .engine
                    .stop_engagement_system(id, &format!("the platform's failsafe took over ({text})"))
                {
                    Ok(Some(f)) => self.command_fallback(core, f),
                    Ok(None) => {}
                    Err(e) => eprintln!("decision: stop {id}: {e}"),
                }
            }
        }
    }

    /// Void waiting intents whose vehicle has gone silent (its facts are past the policy's
    /// freshness limit, link-aware: `max_fact_age_s` or `fact_age_intervals` report intervals,
    /// so the picture the decision rests on is gone).
    fn void_lost(&self, core: &mut Core) {
        let fleet = self.fleet();
        let now = clock::wall();
        let mono = clock::mono();
        let lost: Vec<(IntentId, String)> = core
            .engine
            .intents()
            .filter(|i| matches!(i.state(), State::PendingApproval | State::Approved))
            .filter_map(|i| {
                i.spec().uids.iter().find_map(|u| {
                    let cell = fleet.get(&bridge_uid(u)?)?;
                    let seen = cell.read(|v| v.seen.heartbeat);
                    let interval = cell.link_snapshot(mono).expected_interval_ms;
                    let (limit_ms, _) = self.rules.fact_age_limit_ms(Some(interval));
                    match seen {
                        Some(t) if now - t <= limit_ms as f64 / 1000.0 => None,
                        Some(t) => Some((
                            i.id(),
                            format!("vehicle {u} lost: no heartbeat for {:.0} s", now - t),
                        )),
                        None => Some((i.id(), format!("vehicle {u} lost: no heartbeat"))),
                    }
                })
            })
            .collect();
        for (id, why) in lost {
            if let Err(e) = core.engine.void(id, &why) {
                eprintln!("decision: void {id}: {e}");
            }
        }
    }

    /// Log each op's state changes (and NOT MOVING) as `op.state`; when all its ops have
    /// ended, finish the intent: done if every vehicle got there, else failed with why; or
    /// (rules 5), when every op ended `requeued` (the link lost before any vehicle started
    /// it), send it back to the queue.
    fn follow_ops(&self, core: &mut Core) {
        let ahead = self.writes_ahead();
        let Core {
            engine, running, ..
        } = core;
        let mut ended = Vec::new();
        let mut requeued = Vec::new();
        for (id, run) in running.iter_mut() {
            // An established orbit can still have an outstanding look when replaced.
            if run.look && run.tasking.ops.iter().any(|op| op.state() == OpState::Done && engine.last_dispatch_on(&duid(op.uid)) != Some(*id)) {
                self.world.tasks.retire(&run.tasking, "look ended by a replacement order");
            }
            let snap = run.tasking.snapshot();
            for op in &snap.ops {
                let key = (op.state, op.detail.starts_with("NOT MOVING"));
                // rules 30: an op on a vehicle confirmed lost was ended by the engine
                if run.reported.get(&op.id) == Some(&key) || run.lost.contains(&op.id) {
                    continue;
                }
                // rules 7: a start is logged by the op itself, ahead of sending it
                // (`write_ahead`), never after it here
                if ahead && op.state == OpState::Starting {
                    continue;
                }
                let state = serde_json::to_value(op.state)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default();
                if let Err(e) = engine.record_op_state(*id, &duid(op.uid), &state, &op.detail) {
                    eprintln!("decision: op state: {e}");
                    continue;
                }
                run.reported.insert(op.id, key);
            }
            // rules 21: an identify order's orbit established is no end of its look
            if run.look && !snap.ops.is_empty() && snap.ops.iter().all(|o| o.state == OpState::Done) {
                continue;
            }
            if snap.ops.iter().all(|o| o.state.is_terminal()) {
                if !snap.ops.is_empty()
                    && snap
                        .ops
                        .iter()
                        .all(|o| matches!(o.state, OpState::Requeued | OpState::Unconfirmed))
                {
                    requeued.push(*id);
                    continue;
                }
                let bad: Vec<String> = snap
                    .ops
                    .iter()
                    .filter(|o| o.state != OpState::Done && !run.lost.contains(&o.id))
                    .map(|o| {
                        let s = serde_json::to_value(o.state).unwrap_or(Value::Null);
                        format!(
                            "vehicle {}: {} ({})",
                            o.uid,
                            s.as_str().unwrap_or("?"),
                            o.detail
                        )
                    })
                    .collect();
                let outcome = if bad.is_empty() {
                    TaskOutcome::Done
                } else {
                    TaskOutcome::Failed {
                        detail: bad.join("; "),
                    }
                };
                ended.push((*id, outcome));
            }
        }
        // back to the queue: re-checked on the world when the link is back, then delivered
        // asking the vehicle what it holds first; if the engine refuses (a vehicle had
        // started it), the order failed
        for id in requeued {
            match engine.requeue(id) {
                Ok(_) => {
                    running.remove(&id);
                }
                Err(e) => {
                    eprintln!("decision: requeue {id}: {e}");
                    let detail = format!("the link was lost before the order started: {e}");
                    match engine.finish(id, TaskOutcome::Failed { detail }) {
                        Ok(_) => {
                            running.remove(&id);
                        }
                        Err(e) => eprintln!("decision: finish {id}: {e}"),
                    }
                }
            }
        }
        for (id, outcome) in ended {
            match engine.finish(id, outcome) {
                Ok(_) => {
                    running.remove(&id);
                }
                Err(e) => eprintln!("decision: finish {id}: {e}"),
            }
        }
    }

    /// Rules 7: whether vehicle starts are logged ahead of sending them.
    fn writes_ahead(&self) -> bool {
        self.rules.rules_version >= rules::QUEUE_FOLLOWUPS_SINCE
    }

    /// Rules 7: the task layer's write-ahead of a vehicle start, for an order to the vehicles
    /// (none under earlier rules): an op logs its start through it, and the start goes out
    /// only once it is in the audit log.
    pub(super) fn write_ahead_hook(&self) -> Option<crate::tasks::WriteAhead> {
        if !self.writes_ahead() {
            return None;
        }
        let me = self.me.clone();
        Some(Arc::new(move |op: &crate::tasks::OpCell, detail: &str| {
            match me.upgrade() {
                Some(d) => d.write_ahead(op.intent_id, op.id, op.uid, detail),
                None => Err("the decision layer is gone".into()),
            }
        }))
    }

    /// Rules 7: `op.state` starting for op `op` (intent `intent`, vehicle `uid`), logged ahead
    /// of the start it records (`Engine::record_op_state_ahead`), under the decision lock: it
    /// waits for any decision in progress, so it comes after the dispatch that sent the order.
    /// `Err`: not logged (the order ended or a newer one took the vehicle meanwhile, or the
    /// log refused it), and the op sends nothing.
    fn write_ahead(&self, intent: u64, op: u64, uid: Uid, detail: &str) -> Result<(), String> {
        let mut guard = self.lock();
        let Core {
            engine, running, ..
        } = &mut *guard;
        let id = IntentId(intent);
        let Some(run) = running.get_mut(&id) else {
            return Err(format!("{id} is no longer followed"));
        };
        if run.reported.get(&op).is_some_and(|(s, _)| *s == OpState::Starting) {
            return Ok(());
        }
        engine
            .record_op_state_ahead(id, &duid(uid), detail)
            .map_err(|e| e.to_string())?;
        run.reported.insert(op, (OpState::Starting, false));
        Ok(())
    }

    // ---- reading ------------------------------------------------------------------------

    /// `GET /api/intents`: newest first.
    pub fn intents_json(&self) -> Value {
        let core = self.lock();
        let all: Vec<&Intent> = core.engine.intents().collect();
        let intents: Vec<Value> = all
            .into_iter()
            .rev()
            .map(|i| {
                let mut v = intent_json(i, core.taskings.get(&i.id()).map(|t| t.id), self.tol());
                if core.follow.contains_key(&i.id()) {
                    v["follow_pending"] = json!(true);
                }
                v
            })
            .collect();
        json!({
            "intents": intents,
            "audit": {
                "path": self.audit_path,
                "head": core.engine.head_hash(),
                "anchors": self.anchor_path(),
            },
        })
    }

    /// `GET /api/intents/{id}`: the intent (with a collect's or cover's whole space answer)
    /// and, once dispatched, its tasking with every op or its space run.
    pub fn intent_json(&self, id: u64) -> Option<Value> {
        let core = self.lock();
        let id = IntentId(id);
        let i = core.engine.intent(id)?;
        let tasking = core.taskings.get(&id).map(|t| t.snapshot());
        let run = core.space_runs.get(&id).map(space::SpaceRun::json);
        Some(json!({ "intent": intent_json(i, None, None), "tasking": tasking, "space": run }))
    }

    /// The collect match tolerance, for compact space answers.
    fn tol(&self) -> Option<u32> {
        Some(self.rules.space_rules().collect_match_tolerance_s)
    }

    /// The inbox's alerts now, most severe first, then oldest first (the inbox and the
    /// agents' change feed read the same list).
    pub fn current_alerts(&self) -> Vec<alerts::Alert> {
        // each vehicle's latest op and the fleet, read once for every kind of alert below (bd
        // murmur-jvdc: Saturation's 3,600 ops were copied three times a message)
        let ops = self.world.tasks.current_ops();
        let cells = self.world.vehicles();
        let fleet: BTreeMap<Uid, Arc<VehicleCell>> = cells.iter().map(|c| (c.uid, c.clone())).collect();
        let mut alerts = alerts::alerts(&cells, &ops, clock::wall());
        // rules 6: platforms whose own lost-link failsafe has not been confirmed back;
        // rules 11: space tasks a re-check lost or could not judge; rules 12: earlier logs
        // whose carry failed, still owed
        {
            let core = self.lock();
            alerts.extend(self.restore_alerts(&core, clock::wall()));
            alerts.extend(self.carry_alert(&core, clock::wall()));
            alerts.extend(self.pending_carry_alerts(&core, clock::wall()));
            alerts.extend(self.spent_alerts(&core, clock::wall()));
            // rules 35: a salvo that released fewer rounds than the one plan was signed for
            alerts.extend(self.salvo_alerts(&core, clock::wall()));
            alerts.extend(self.space_alerts(&core, clock::wall()));
            // rules 17: an rtl that went as ordered though its way home crosses land
            alerts.extend(self.route_alerts(&core, &ops, &fleet, clock::wall()));
            // rules 21: an identify order lost its track, ran out of time, holds, or can't follow
            alerts.extend(self.identify_alerts(&core, &ops, &fleet, clock::wall()));
            // rules 30: a vehicle confirmed lost has its lost link, its owed values and an order
            // that may be running closed behind a notice of the loss; one that reported again
            // after it, an alert
            let lost = self.lost_uids(&core);
            if !lost.is_empty() {
                alerts.retain(|a| {
                    !(lost.contains(&a.uid) && matches!(a.kind, "lost_link" | "may_be_running" | "restore_pending"))
                });
            }
            alerts.extend(self.node_alerts(&core, clock::wall()));
        }
        // opponent weapons: a strike one of ours reported (high when no sensor saw the launch)
        if let Some(t) = self.tracks() {
            alerts.extend(t.strike_alerts(&|uid| fleet.get(&uid).and_then(|c| alerts::callsign(c))));
        }
        alerts.sort_by(|a, b| a.severity.cmp(&b.severity).then(a.since_t.total_cmp(&b.since_t)));
        alerts
    }

    /// `GET /api/inbox`: pending approvals (soonest expiry first, with why each needs a
    /// human) and alerts (most severe first).
    pub fn inbox_json(&self) -> Value {
        // the world only when an engagement waits (its live picture); a snapshot of a large
        // fleet is not free
        let world = self.engagements_in_view().then(|| self.snapshot());
        self.inbox_json_on(world.as_ref())
    }

    /// [`Self::inbox_json`] on `world`, the snapshot taken when an engagement is in view (the
    /// decisions message takes one for both: bd murmur-jvdc).
    fn inbox_json_on(&self, world: Option<&murmur_decide::WorldSnapshot>) -> Value {
        let pending: Vec<Value> = {
            let core = self.lock();
            core.engine
                .inbox()
                .into_iter()
                .map(|i| {
                    let mut v = intent_json(i, None, self.tol());
                    add_mine_preview(&mut v, &i.spec().task);
                    v["why"] = json!(why_human(i));
                    if let Some(w) = &world
                        && let Some(e) = self.engage_view(&core, i, w)
                    {
                        v["engage"] = e;
                    }
                    v
                })
                .collect()
        };
        let alerts = self.current_alerts();
        // rules 5: orders held for vehicles the link can't carry them to now
        let queued = {
            let core = self.lock();
            self.queued_json(&core)
        };
        // rules 9: identification review items (non-blocking: a rule declaration to confirm or
        // revoke, a flag to confirm or dismiss), and the acts the rule only recorded (rule
        // declaration off: an operator declares)
        let (review, acts, blocking) = {
            let core = self.lock();
            let mut review = ident::review_of(core.engine.identification());
            // rules 16: claims on lost contacts, and those confirmed
            let (claims, confirmed) = self.lost_review(&core);
            review["counts"]["lost_claims"] = json!(claims.len());
            review["lost_claims"] = json!(claims);
            review["lost_confirmed"] = json!(confirmed);
            // rules 30: our vehicles presumed lost or flagged by hand (confirm), and those lost
            self.add_node_review(&core, &mut review);
            // what a person alone is holding up (display only; `blocking`)
            let blocking = self.blocking_now(&core);
            blocking::add_to(&mut review, &blocking);
            (review, self.recorded_acts(&core), blocking)
        };
        let n_review = review["counts"]["declarations"].as_u64().unwrap_or(0)
            + review["counts"]["flags"].as_u64().unwrap_or(0)
            + review["counts"]["lost_claims"].as_u64().unwrap_or(0)
            + review["counts"]["node_losses"].as_u64().unwrap_or(0);
        let n_alerts = alerts.len();
        // swarms (murmur-z07i): many members' alerts of one kind fold into one card, a view
        // only (each member's alert stays, marked `folded_into`); a manifest without swarms
        // leaves the inbox as it was
        let groups = self.group_views();
        let (alerts, swarm_alerts) = match crate::swarms::inbox_view(&self.world, &alerts, &groups, self.rules.group_orders()) {
            Some((list, folds)) => (json!(list), Some(folds)),
            None => (json!(alerts), None),
        };
        let mut v = json!({
            "pending": pending,
            "alerts": alerts,
            "queued": queued,
            "review": review,
            "acts": acts,
            "counts": {
                "pending": pending.len(),
                "alerts": n_alerts,
                "queued": queued.len(),
                "review": n_review,
            },
        });
        if let Some(folds) = swarm_alerts {
            v["counts"]["swarm_alerts"] = json!(folds.len());
            v["swarm_alerts"] = json!(folds);
        }
        // the review items that alone hold up a nomination, beside the review they are in
        blocking::add_to(&mut v, &blocking);
        v
    }

    /// The WebSocket message (`type: "decisions"`): the inbox and the latest intents.
    /// Whether any engagement is among the intents the console sees.
    fn engagements_in_view(&self) -> bool {
        let core = self.lock();
        let all: Vec<&Intent> = core.engine.intents().collect();
        all.into_iter()
            .rev()
            .take(PUSH_INTENTS)
            .any(|i| matches!(i.spec().task, Task::Engage { .. }))
            || core
                .engine
                .inbox()
                .iter()
                .any(|i| matches!(i.spec().task, Task::Engage { .. }))
    }

    fn message(&self) -> String {
        // one snapshot for the inbox's engagements and the intents', when one is in view
        let world = self.engagements_in_view().then(|| self.snapshot());
        // its parts timed in /api/stats `loops` (bd murmur-jvdc)
        let inbox = crate::perf::time("decisions_message.inbox", || self.inbox_json_on(world.as_ref()));
        let fleet = self.fleet();
        let spent: Vec<Uid> = self.lock().engine.spent_platforms().into_iter().filter_map(|mark| {
            let uid = bridge_uid(&mark.uid)?;
            let cell = fleet.get(&uid)?;
            if mark.vehicle.as_ref().is_some_and(|was| was.differs(&engage::identity_of(cell)).is_some()) {
                return None;
            }
            Some(uid)
        }).collect();
        let intents_start = std::time::Instant::now();
        let intents: Vec<Arc<str>> = {
            let core = self.lock();
            let mut texts = self.intent_texts.lock().unwrap_or_else(|e| e.into_inner());
            let all: Vec<&Intent> = core.engine.intents().collect();
            let shown: Vec<&Intent> = all.into_iter().rev().take(PUSH_INTENTS).collect();
            let out = shown
                .iter()
                .map(|i| {
                    let tasking = core.taskings.get(&i.id()).map(|t| t.id);
                    // resumed under way, waiting for its vehicles to connect to be followed
                    let follow = core.follow.contains_key(&i.id());
                    // an engagement under way shows the world now: never kept
                    let live = i.state() != State::PendingApproval && world.is_some() && matches!(i.spec().task, Task::Engage { .. });
                    if !live && let Some(text) = texts.get(i, tasking, follow) {
                        // a test build writes it afresh
                        #[cfg(debug_assertions)]
                        {
                            let mut v = intent_json(i, tasking, self.tol());
                            if follow {
                                v["follow_pending"] = json!(true);
                            }
                            assert_eq!(*text, v.to_string(), "{}: the decisions message kept a stale intent", i.id());
                        }
                        return text;
                    }
                    let mut v = intent_json(i, tasking, self.tol());
                    if follow {
                        v["follow_pending"] = json!(true);
                    }
                    if live
                        && let Some(w) = &world
                        && let Some(e) = self.engage_view(&core, i, w)
                    {
                        v["engage"] = e;
                    }
                    let text: Arc<str> = Arc::from(v.to_string());
                    if !live {
                        texts.put(i, tasking, follow, text.clone());
                    }
                    text
                })
                .collect();
            texts.keep_only(&shown.iter().map(|i| i.id()).collect());
            out
        };
        crate::perf::record("decisions_message.intents", intents_start, intents_start.elapsed());
        let space = self.space_runs_json();
        // as `json!({"type": "decisions", "inbox", "intents", "space", "operators", "spent"})`
        // writes it, around the intents' kept texts
        message::text(&inbox, &intents, &space, &self.operators_json(), &json!(spent))
    }

    /// Push the inbox to WebSocket clients if it changed. Built only while anyone watches, as
    /// `push::pusher`'s frames are, and for a newcomer at [`Self::subscribe`] (murmur-4yj: the
    /// headless simulator never has a console).
    pub fn publish(&self) {
        if self.updates.receiver_count() == 0 {
            return;
        }
        let msg = crate::perf::time("decisions_message", || self.message());
        self.updates.send_if_modified(|cur| {
            if **cur == msg {
                false
            } else {
                *cur = Arc::new(msg);
                true
            }
        });
    }

    /// A WebSocket client's view of the decisions: the message as of now first (none is built
    /// while no one watches), then every change.
    pub fn subscribe(&self) -> watch::Receiver<Arc<String>> {
        let rx = self.updates.subscribe();
        self.publish();
        rx
    }
}

/// An intent for lists, the inbox and the WebSocket: a collect's or cover's space answer
/// (thousands of exclusions, possibly) is cut down to [`space::compact`] when
/// `compact_space` gives the match tolerance.
fn intent_json(i: &Intent, tasking_id: Option<u64>, compact_space: Option<u32>) -> Value {
    let mut v = serde_json::to_value(i).unwrap_or(Value::Null);
    if let Some(t) = tasking_id {
        v["tasking_id"] = json!(t);
    }
    if let Some(tol) = compact_space
        && let Some(s) = space::compact(i, tol)
    {
        v["space"] = s;
    }
    v
}

/// Use the same positions as the engine for both a draft and a pending signature.
/// These points are planned, never part of the live minefield feed.
fn add_mine_preview(v: &mut Value, task: &Task) {
    if let Task::Lay { points, count, .. } = task {
        v["planned_mines"] = json!(murmur_decide::mines::mine_points(points, *count));
    }
}

/// For an intent its submitter authorized at submission: who, which policy tier asked for
/// a human, and why (the inbox's reasons). The console notes it in the command log
/// ("authorized by you (armed platform)").
pub fn authorization_json(i: &Intent) -> Option<Value> {
    let a = i.approval().filter(|a| a.at_submission)?;
    let p = i.policy()?;
    Some(json!({
        "by": a.by,
        "at_submission": true,
        "self_approved": a.self_approved,
        "tier": p.rule,
        "reason": p.reason,
        "why": why_human(i),
    }))
}

/// Why an intent needs a human, for the inbox (and an at-submission authorization).
fn why_human(i: &Intent) -> Vec<String> {
    let mut why = Vec::new();
    if let Some(p) = i.policy() {
        why.push(format!("policy {}: {}", p.rule, p.reason));
        if matches!(i.spec().task, Task::Engage { .. }) {
            let who = match &i.spec().source {
                murmur_decide::Source::Human { id } => format!("not the proposer ({id})"),
                murmur_decide::Source::Agent { id } => format!("proposed by agent {id}"),
                // never an engagement (rules 29: a starting task is an orbit, a patrol or a hold)
                murmur_decide::Source::Handover { id } => format!("handed over by the fleet file {id}"),
            };
            why.push(format!(
                "engagement: {} distinct approver(s) with engagement authority, {who}",
                p.approvers
            ));
        } else if p.approvers > 1 {
            why.push(format!("{} distinct approvers", p.approvers));
        }
        if !p.facts.armed.is_empty() {
            let armed: Vec<&str> = p.facts.armed.iter().map(DUid::as_str).collect();
            why.push(format!("armed platform: vehicle {}", armed.join(", ")));
        }
        if p.facts.leaves_approved_area {
            why.push(p.facts.area_detail.clone());
        }
        why.extend(p.facts.unverified.iter().cloned());
    }
    why
}

/// The engine's proposal for a request.
fn proposal(req: &IntentRequest) -> Result<Proposal, DecisionError> {
    let bad = |m: String| DecisionError::new(400, m);
    let p = &req.params;
    let ll = |a: [f64; 2]| LonLat::new(a[0], a[1]);
    // rules 21: one vehicle to identify one track (the engine lays out its orbit)
    let kind: Option<TaskKind> = if req.task == "identify" { None } else { Some(req.task.parse().map_err(bad)?) };
    let task = match kind {
        None => Task::Identify {
            track: req
                .engage
                .track
                .clone()
                .filter(|t| !t.trim().is_empty())
                .ok_or_else(|| bad("identify needs a track (a perception track id)".into()))?,
            standoff_m: req.standoff_m,
        },
        Some(kind) => match kind {
        TaskKind::Orbit => Task::Orbit {
            center: ll(p
                .center
                .ok_or_else(|| bad("orbit needs center [lon, lat]".into()))?),
            radius_m: p.radius.unwrap_or(DEFAULT_ORBIT_RADIUS_M),
        },
        TaskKind::Patrol => Task::Patrol {
            route: p.route.iter().flatten().copied().map(ll).collect(),
        },
        // rules 34: along a route once, held at its end (the engine refuses it under older rules)
        TaskKind::Transit => Task::Transit {
            route: p.route.iter().flatten().copied().map(ll).collect(),
        },
        TaskKind::Hold => Task::Hold {},
        TaskKind::Rtl => Task::Rtl {},
        TaskKind::Track => Task::Track {
            target: duid(
                p.target
                    .ok_or_else(|| bad("track needs a target vehicle".into()))?,
            ),
        },
        // rules 27: a lay order: its line (`route`), the mines' count and live hours (both
        // mandatory) and the mine by name (`weapon`; absent: the platform's first)
        TaskKind::Lay => Task::Lay {
            points: p.route.iter().flatten().copied().map(ll).collect(),
            count: req.count.ok_or_else(|| bad("lay needs count, the number of mines".into()))?,
            live_h: req
                .live_h
                .ok_or_else(|| bad("lay needs live_h, the hours its mines stay live before they go inert (the record the law asks for)".into()))?,
            weapon: req.engage.weapon.clone().filter(|w| !w.trim().is_empty()),
        },
        },
    };
    let mut proposal = Proposal::new(task, req.uids.iter().map(|u| duid(*u)).collect());
    proposal.constraints = req.constraints.clone();
    proposal.group = req.group.clone();
    proposal.rationale = req
        .rationale
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(Rationale::new)
        .transpose()
        .map_err(|e| bad(e.to_string()))?;
    proposal.validate().map_err(|e| bad(e.to_string()))?;
    Ok(proposal)
}

/// The task layer's request for an engine task (the inverse of [`proposal`]).
fn task_request(task: &Task, uids: &[DUid]) -> Result<TaskRequest, String> {
    let uid = |u: &DUid| bridge_uid(u).ok_or_else(|| format!("vehicle {u} has no bridge uid"));
    let uids = uids.iter().map(uid).collect::<Result<Vec<_>, _>>()?;
    let mut params = TaskParams::default();
    let name = match task {
        Task::Orbit { center, radius_m } => {
            params.center = Some([center.lon, center.lat]);
            params.radius = Some(*radius_m);
            "orbit"
        }
        Task::Patrol { route } => {
            params.route = Some(route.iter().map(|p| [p.lon, p.lat]).collect());
            "patrol"
        }
        // rules 34: flown once, held at its end
        Task::Transit { route } => {
            params.route = Some(route.iter().map(|p| [p.lon, p.lat]).collect());
            "transit"
        }
        Task::Hold {} => "hold",
        Task::Rtl {} => "rtl",
        Task::Track { target } => {
            params.target = Some(uid(target)?);
            "track"
        }
        // rules 27: the line, driven once (the engine lays its mines)
        Task::Lay { points, .. } => {
            params.route = Some(points.iter().map(|p| [p.lon, p.lat]).collect());
            "lay"
        }
        Task::Collect { .. } | Task::Cover { .. } => return Err(SPACE_NOT_VEHICLES.into()),
        Task::Engage { .. } => {
            return Err("an engagement runs through its executor (decision::engage)".into());
        }
        // rules 21: dispatched as the orbit the engine laid out (its DispatchOrder's task)
        Task::Identify { .. } => {
            return Err("an identify order is flown as the orbit its dispatch lays out".into());
        }
    };
    Ok(TaskRequest {
        task: name.into(),
        uids,
        params,
    })
}

/// Rules 22: the legs the planner routed, or could not, as the dry run, `preview_intent` and the
/// map read them: by vehicle uid, each leg's ends, what it met, the waypoints it adds, how much
/// longer it is and a sentence (the grid it was planned on stays in the decision's log).
pub(super) fn routes_json(plans: &BTreeMap<DUid, Vec<murmur_decide::plan::PlannedLeg>>) -> Value {
    let mut out = serde_json::Map::new();
    for (u, legs) in plans {
        let legs: Vec<Value> = legs
            .iter()
            .map(|p| {
                json!({
                    "leg": p.leg,
                    "from": p.from,
                    "to": p.to,
                    "met": p.met,
                    "keeps": p.keeps,
                    "via": p.via,
                    "no_route": p.no_route,
                    "added_m": p.added_m.round(),
                    "summary": p.summary(),
                })
            })
            .collect();
        out.insert(u.to_string(), Value::Array(legs));
    }
    Value::Object(out)
}
