//! HTTP and WebSocket API (same routes and JSON as the Python bridge, keyed by uid), plus
//! the decision layer's intents and inbox.
//!
//! Every task goes through `crate::decision`: `POST /api/tasks` (the console) is a thin
//! wrapper that creates a human intent. Its response is the tasking as before plus
//! `intent_id`, `state` and `dispatched`; an intent that needs approval answers 202 with
//! `dispatched: false` and why, one approved but held for a vehicle the link can't reach now
//! (rules 5, state `queued`) answers 202 saying so, one the rules reject answers 422 with the
//! reasons. `GET /api/inbox` lists the queue as `queued` (each with `reach_now`).
//!
//! Intents: `POST /api/intents` (the task request plus optional `constraints` and
//! `rationale`; `task: "engage"` with `track`, `effect_radius_m`, `window_s`, `fallback`
//! nominates an engagement, Phase E), `GET /api/intents`, `GET /api/intents/{id}`, `POST
//! /api/intents/{id}/approve|reject|cancel|abort|picture` (optional body `{"note": "..."}`;
//! `picture` asks for what an operator with engagement authority would sign, a picture
//! token, and an engagement's approve quotes it as `"token": <id>`; an approval whose
//! dispatch would stop an engagement in play needs `"acknowledge_supersede": true`; `abort`
//! stops an approved or dispatched engagement before its effect, any operator), `GET
//! /api/inbox`, `GET /api/operators` (who may sign an engagement), `POST /api/identify/options`
//! (rules 21: the vehicles that could be sent to identify a track, ranked), `GET /api/policy` (the
//! policy in force, as MCP `get_policy` serves it, with `rules_version` and the nomination's
//! `engage_defaults`: read-only, no identity needed), `POST /api/engage/options`
//! (the nomination form's dry run: which armed platforms could take it, with checks and
//! preview; nothing is created or logged; murmur-8xe: `replaces`, a pending nomination the
//! console is replacing, judges as if it were gone, and the answer's `replaces` says whether it
//! was), `POST /api/restores/write_off` (rules 12: an
//! operator writes off a vehicle's lost-link values owed back, or an earlier log whose carry
//! failed, saying why). Who acts is `crate::auth`'s answer: the operator
//! signed in on this browser (the session cookie; `POST /api/auth/login`), or in a dev run
//! (`MURMUR_AUTH=dev`) the `X-Murmur-Operator` header. An approval the decision marks
//! consequential (every engagement signature) carries `"password"`, the signer's own,
//! checked again before it is signed (rules 8, a step-up). The WebSocket also sends
//! `{"type": "decisions", "inbox": ..., "intents": [...]}` and `{"type": "tracks", ...}`
//! (Phase C2, see `tracks`) on connect and whenever they change (existing clients ignore
//! message types they don't know).
//!
//! Predicted link coverage (`crate::coverage`, information only): `GET /api/links/coverage`
//! (`class` or `uid`, `alt`, `bbox`, `res`: a grid; or `point`) and `POST /api/links/coverage`
//! (the same as JSON, a `route`, an `order` as the dry run takes it, or `queries`); the dry run
//! carries the order's answer as `link_coverage`.
//!
//! Sensor reach now (`crate::tracks::reach`, bd murmur-4tq, information only: never logged,
//! never a check): `GET /api/sensing/reach` (optional `uid`, `uids` as `1,2,3`, or `bbox` as
//! `west,south,east,north`: only those vehicles, bd murmur-jvdc): each vehicle's radar, EO/IR and
//! sonar reach per domain against a reference contact in the conditions where it is (weather,
//! the sun), beside the catalog's clear-day reach, and what keeps it short (`limited_by`).
//!
//! Operator groups (`crate::groups`) and the watch officer's tasking (`crate::tasking`),
//! conveniences an operator keeps, never decision inputs and never logged: `GET /api/groups`,
//! `POST /api/groups`, `PATCH|DELETE /api/groups/{id}`; `GET /api/tasking`, `POST /api/tasking`,
//! `POST /api/tasking/{id}/deactivate`. Anyone reads them; only an operator writes them (an
//! agent's request, by its id header or a key, is refused 403), with no step-up. The one
//! exception is the watch officer's acknowledgement, `POST /api/tasking/{id}/ack` (an agent only:
//! an operator's request is refused 403), which moves an item's delivery state forward (seen,
//! processed) and nothing else; and a read of `GET /api/tasking` by an agent is remembered, so the
//! console can say whether an officer is connected. Neither is logged or read by a decision. The
//! officer's other writes to these stores, a group made for a tasking item and a reply to one, go
//! through its own MCP tools only (`crate::mcp::tools`: `make_group`, `reply_tasking`), never
//! these routes; each group says who made it (`by`) and each reply which agent wrote it.

use std::collections::HashSet;
use std::sync::{Arc, RwLock};

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::rejection::JsonRejection;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use murmur_decide::OperatorView;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::watch;

use crate::clock;
use crate::decision::{Decision, DecisionError, IntentRequest, Outcome};
use crate::platforms;
use crate::push::{self, ClientView, FrameCache, LodSettings, PushFrame, Subscription};
use crate::tasks::TaskRequest;
use crate::tracks::Tracks;
use crate::world::World;

#[derive(Clone)]
pub struct App {
    pub world: Arc<World>,
    pub frames: Arc<watch::Sender<Option<Arc<PushFrame>>>>,
    pub decision: Arc<Decision>,
    /// contacts that are not ours, as our sensors see them (Phase C2)
    pub tracks: Arc<Tracks>,
    /// the console feed's level-of-detail limits (`/ws?lod=1`, see `push`)
    pub lod: LodSettings,
    /// Who is acting (rules 8): logins, step-ups and agent keys, or dev-mode headers.
    pub auth: Arc<crate::auth::Auth>,
    /// operator groups: non-decision, in memory, never logged
    pub groups: Arc<RwLock<crate::groups::GroupStore>>,
    /// operator guidance for the live watch officer: non-decision, in memory, never logged
    pub tasking: Arc<RwLock<crate::tasking::TaskingStore>>,
}

pub fn router(app: App) -> Router {
    Router::new()
        .route("/api/state", get(state))
        .route("/api/weather", get(weather))
        .route("/api/weather/grid", get(weather_grid))
        .route("/api/sensing/reach", get(sensing_reach))
        .route("/api/tasks", post(tasks))
        .route("/api/intents", post(create_intent).get(list_intents))
        .route("/api/cancellations", get(cancellations).post(cancel_order))
        .route("/api/intents/preview", post(preview_intent))
        .route("/api/intents/{id}", get(get_intent))
        .route("/api/intents/{id}/{action}", post(intent_action))
        .route("/api/inbox", get(inbox))
        .route("/api/swarms", get(swarms))
        .route("/api/groups", get(groups_list).post(groups_create))
        .route("/api/tasking", get(tasking_list).post(tasking_post))
        .route("/api/tasking/{id}/deactivate", post(tasking_deactivate))
        .route("/api/tasking/{id}/ack", post(tasking_ack))
        .route("/api/groups/{id}", axum::routing::patch(groups_patch).delete(groups_delete))
        .route("/api/restores/write_off", post(write_off))
        .route("/api/restores/unspend", post(unspend))
        .route("/api/operator/view", post(operator_view))
        .route("/api/operators", get(operators))
        // rules 33: the policy, its watch settings and the nomination's defaults (read-only)
        .route("/api/policy", get(policy))
        .route("/api/engage/options", post(engage_options))
        .route("/api/identify/options", post(identify_options))
        .route("/api/platforms", get(platforms))
        .route("/api/loadouts", get(loadouts))
        // rules 27: our minefields not yet inert (read-only)
        .route("/api/minefields", get(minefields))
        .route("/api/stats", get(stats))
        .route("/api/links/coverage", get(coverage_get).post(coverage_post))
        .route("/ws", get(ws))
        .route("/api/space/runs", get(space_runs))
        .merge(crate::space::router(app.world.clone(), {
            let d = app.decision.clone();
            Some(Arc::new(move |space, map| d.install_space(space, map)))
        }))
        .merge(crate::cot::router())
        .merge(crate::tracks::router(
            app.tracks.clone(),
            app.world.clone(),
            app.decision.clone(),
            app.auth.clone(),
        ))
        .merge(crate::auth::router(app.auth.clone()))
        .with_state(app)
}

fn error(status: StatusCode, detail: impl Into<String>) -> Response {
    (status, Json(json!({ "detail": detail.into() }))).into_response()
}

fn decision_error(e: DecisionError) -> Response {
    let status = StatusCode::from_u16(e.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut body = json!({ "detail": e.detail });
    if let Some(i) = e.intent {
        body["intent_id"] = i["id"].clone();
        body["state"] = i["state"].clone();
        body["intent"] = i;
    }
    (status, Json(body)).into_response()
}

fn raw_json(body: String) -> Response {
    ([(header::CONTENT_TYPE, "application/json")], body).into_response()
}

/// Full state, the same message a WebSocket client gets first.
async fn state(State(app): State<App>) -> Response {
    raw_json(push::state_json(&push::build_frame(
        &app.world,
        &mut FrameCache::default(),
    )))
}

fn last_reason(intent: &Value) -> String {
    intent["history"]
        .as_array()
        .and_then(|h| h.last())
        .and_then(|h| h["reason"].as_str())
        .unwrap_or("")
        .to_string()
}

/// The console's endpoint: a human intent, answered in the tasking shape it always had.
async fn tasks(
    State(app): State<App>,
    headers: HeaderMap,
    body: Result<Json<TaskRequest>, JsonRejection>,
) -> Response {
    let req = match body {
        Ok(Json(req)) => req,
        Err(e) => return error(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()),
    };
    let op = match app.auth.actor(&headers, true) {
        Ok(op) => op,
        Err(e) => return decision_error(e),
    };
    let task = req.task.clone();
    let params = serde_json::to_value(&req.params).unwrap_or(Value::Null);
    let Outcome {
        id,
        state,
        intent,
        tasking,
        authorization,
        ..
    } = match app.decision.submit(&op, IntentRequest::from(req)).await {
        Ok(o) => o,
        Err(e) => return decision_error(e),
    };
    let state_name = serde_json::to_value(state).unwrap_or(Value::Null);
    if let Some(t) = tasking {
        let mut v = serde_json::to_value(t).unwrap_or(Value::Null);
        v["intent_id"] = json!(id.0);
        v["state"] = state_name;
        v["dispatched"] = json!(true);
        // A human-tier task the operator authorized by sending it: say which tier and why.
        if let Some(a) = authorization {
            v["authorization"] = a;
        }
        return Json(v).into_response();
    }
    let reason = last_reason(&intent);
    let (status, detail) = if state == murmur_decide::State::PendingApproval {
        (
            StatusCode::ACCEPTED,
            format!("not dispatched: waiting for an operator to approve intent {id} ({reason})"),
        )
    } else if state == murmur_decide::State::Queued {
        // rules 5: approved, held for a vehicle the link can't carry it to now
        (
            StatusCode::ACCEPTED,
            format!(
                "queued: intent {id} is approved and goes when the link can carry it, re-checked first ({reason})"
            ),
        )
    } else {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            format!(
                "not dispatched: intent {id} {}: {reason}",
                state_name.as_str().unwrap_or("?")
            ),
        )
    };
    let body = json!({
        "id": null,
        "intent_id": id.0,
        "state": state_name,
        "dispatched": false,
        "detail": detail,
        "task": task,
        "params": params,
        "ops": [],
        "expires_t": intent["expires_t"].clone(),
        "intent": intent,
    });
    (status, Json(body)).into_response()
}

async fn create_intent(
    State(app): State<App>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    // rules 8: a nomination accepting lost vehicles may carry the password again (a step-up,
    // when the policy lists accept_unknown); it is taken out here, checked and dropped,
    // never logged or echoed
    let mut v = match body {
        Ok(Json(v)) => v,
        Err(e) => return error(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()),
    };
    let password = v
        .as_object_mut()
        .and_then(|o| o.remove("password"))
        .and_then(|p| p.as_str().map(str::to_string));
    // rules 10: or a passkey's assertion (made for these acceptances)
    let passkey = v.as_object_mut().and_then(|o| o.remove("passkey"));
    let proof = crate::auth::Proof { password, passkey };
    let req: IntentRequest = match serde_json::from_value(v) {
        Ok(r) => r,
        Err(e) => {
            return error(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("Failed to deserialize the JSON body into the target type: {e}"),
            );
        }
    };
    let op = match app.auth.actor(&headers, false) {
        Ok(op) => op,
        Err(e) => return decision_error(e),
    };
    let accepting =
        !req.engage.accept_unknown.is_empty() || !req.engage.accept_lost.is_empty() || !req.engage.accept_behaving.is_empty();
    if proof.is_some() && !accepting {
        return error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a password or passkey goes with a nomination that accepts lost vehicles (a step-up) only",
        );
    }
    let needed = accepting && app.decision.steps_up(murmur_decide::StepUpAct::AcceptUnknown);
    let step = match app.auth.step_up(&op, "accept_unknown", proof, needed).await {
        Ok(s) => s,
        Err(r) => return *r,
    };
    match app.decision.submit_stepped(&op, req, step).await {
        Ok(o) => (
            StatusCode::CREATED,
            Json(json!({
                "dispatched": o.dispatched(),
                "intent": o.intent,
                "tasking": o.tasking,
                "space": o.space,
                "authorization": o.authorization,
            })),
        )
            .into_response(),
        Err(e) => decision_error(e),
    }
}

/// `POST /api/intents/preview`: an operator's dry run of a vehicle task (the checks and the
/// policy decision now, and whether the submission would be its own approval). Nothing is
/// created or logged, and it does not keep a session alive (it is not an act).
async fn preview_intent(
    State(app): State<App>,
    headers: HeaderMap,
    body: Result<Json<IntentRequest>, JsonRejection>,
) -> Response {
    let req = match body {
        Ok(Json(req)) => req,
        Err(e) => return error(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()),
    };
    let op = match app.auth.actor_peek(&headers) {
        Ok(op) => op,
        Err(e) => return decision_error(e),
    };
    match app.decision.operator_dry_run(&op, req).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => decision_error(e),
    }
}

/// `GET /api/links/coverage`: predicted link coverage (`crate::coverage`), read-only.
async fn coverage_get(
    State(app): State<App>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let q = crate::coverage::from_query_string(&params);
    match crate::coverage::query(&app.world, &app.decision, &q).await {
        Ok(v) => Json(v).into_response(),
        Err((status, detail)) => error(StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST), detail),
    }
}

/// `POST /api/links/coverage`: the same as JSON, and routes, orders and several queries.
async fn coverage_post(State(app): State<App>, body: Result<Json<Value>, JsonRejection>) -> Response {
    let q = match body {
        Ok(Json(q)) => q,
        Err(e) => return error(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()),
    };
    match crate::coverage::query(&app.world, &app.decision, &q).await {
        Ok(v) => Json(v).into_response(),
        Err((status, detail)) => error(StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST), detail),
    }
}

async fn cancellations(State(app): State<App>) -> Response {
    Json(app.decision.cancellations()).into_response()
}

async fn cancel_order(
    State(app): State<App>,
    headers: HeaderMap,
    Json(request): Json<crate::decision::cancel::Request>,
) -> Response {
    let op = match operator_only(&app, &headers) {
        Ok(op) => op,
        Err(response) => return *response,
    };
    match app.decision.cancel_order(&op, request).await {
        Ok(result) => Json(result).into_response(),
        Err(e) => decision_error(e),
    }
}

async fn list_intents(State(app): State<App>) -> Response {
    Json(app.decision.intents_json()).into_response()
}

async fn get_intent(State(app): State<App>, Path(id): Path<u64>) -> Response {
    match app.decision.intent_json(id) {
        Some(v) => Json(v).into_response(),
        None => error(StatusCode::NOT_FOUND, format!("unknown intent {id}")),
    }
}

async fn intent_action(
    State(app): State<App>,
    Path((id, action)): Path<(u64, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // rules 8: an approval may carry the approver's password again (a step-up); it is
    // checked and dropped here, never logged or echoed; rules 10: or a passkey's assertion
    // made for this act (`passkey`), which is logged
    let (note, token, acknowledge, password, passkey) = if body.iter().all(u8::is_ascii_whitespace) {
        (None, None, false, None, None)
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(v) => {
                let token = match v.get("token").filter(|s| !s.is_null()) {
                    None => None,
                    Some(t) => match t.as_u64() {
                        Some(t) => Some(t),
                        None => {
                            return error(StatusCode::UNPROCESSABLE_ENTITY, "token: a picture token id".to_string());
                        }
                    },
                };
                (
                    v["note"].as_str().map(str::to_string),
                    token,
                    v["acknowledge_supersede"].as_bool().unwrap_or(false),
                    v["password"].as_str().map(str::to_string),
                    v.get("passkey").filter(|p| !p.is_null()).cloned(),
                )
            }
            Err(_) => return error(StatusCode::UNPROCESSABLE_ENTITY, "body: not JSON"),
        }
    };
    let proof = crate::auth::Proof { password, passkey };
    let op = match app.auth.actor(&headers, false) {
        Ok(op) => op,
        Err(e) => return decision_error(e),
    };
    if action == "picture" {
        return match app.decision.issue_picture(&op, id) {
            Ok(v) => Json(v).into_response(),
            Err(e) => decision_error(e),
        };
    }
    if proof.is_some() && !matches!(action.as_str(), "approve" | "accept_unknown" | "accept_behaving") {
        return error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a password or passkey goes with an approval or an acceptance of a lost vehicle (a step-up) only",
        );
    }
    let result = match action.as_str() {
        "approve" => {
            // a consequential signature re-enters the credential first (credentials run)
            let needed = app.decision.needs_step_up(id);
            let step = match app.auth.step_up(&op, &format!("i{id}"), proof, needed).await {
                Ok(s) => s,
                Err(r) => return *r,
            };
            app.decision.approve_stepped(&op, id, note, token, acknowledge, step).await
        }
        "reject" => app.decision.reject(&op, id, note),
        "cancel" => app.decision.cancel(&op, id, note),
        "abort" => app.decision.abort(&op, id, note),
        // rules 16: {"track": id, "since": engine ms}, a lost contact as the check names it, and
        // the step-up with it when the policy asks for one (`password` or `passkey`, read above)
        "accept_unknown" if lost_contact(&body) => match serde_json::from_slice::<AcceptLostAction>(&body) {
            Ok(a) => {
                let a = crate::decision::engage::AcceptLost { track: a.track, since: a.since };
                let needed = app.decision.steps_up(murmur_decide::StepUpAct::AcceptUnknown);
                let step = match app.auth.step_up(&op, &format!("i{id} accept_unknown"), proof, needed).await {
                    Ok(s) => s,
                    Err(r) => return *r,
                };
                app.decision.accept_lost(&op, id, &a, step)
            }
            Err(e) => {
                return error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!("accept_unknown wants {{\"track\": id, \"since\": engine ms}} for a lost contact: {e}"),
                );
            }
        },
        // rules 6: {"uid": n, "since": engine ms or null}, as the keep-out check names it
        "accept_unknown" => match serde_json::from_slice::<crate::decision::engage::AcceptUnknown>(&body) {
            Ok(a) => {
                // rules 8: re-enters the credential when the policy lists accept_unknown
                let needed = app.decision.steps_up(murmur_decide::StepUpAct::AcceptUnknown);
                let step = match app.auth.step_up(&op, &format!("i{id} accept_unknown"), proof, needed).await {
                    Ok(s) => s,
                    Err(r) => return *r,
                };
                app.decision.accept_unknown(&op, id, &a, step)
            }
            Err(e) => {
                return error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!("accept_unknown wants {{\"uid\": n, \"since\": engine ms or null}}: {e}"),
                );
            }
        },
        // rules 19: {"track": id}, a live track as behaving now (its facts at the acceptance), and
        // the step-up with it when the policy lists accept_unknown (`password` or `passkey`)
        "accept_behaving" => match serde_json::from_slice::<AcceptBehavingAction>(&body) {
            Ok(a) => {
                let needed = app.decision.steps_up(murmur_decide::StepUpAct::AcceptUnknown);
                let step = match app.auth.step_up(&op, &format!("i{id} accept_behaving"), proof, needed).await {
                    Ok(s) => s,
                    Err(r) => return *r,
                };
                app.decision.accept_behaving(&op, id, &a.track, step)
            }
            Err(e) => {
                return error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!("accept_behaving wants {{\"track\": id}}: {e}"),
                );
            }
        },
        // rules 19: {"track": id}
        "revoke_behaving" => match serde_json::from_slice::<Value>(&body) {
            Ok(v) => match v["track"].as_str() {
                Some(t) => app.decision.revoke_behaving(&op, id, t),
                None => return error(StatusCode::UNPROCESSABLE_ENTITY, "revoke_behaving wants {\"track\": id}"),
            },
            Err(e) => {
                return error(StatusCode::UNPROCESSABLE_ENTITY, format!("revoke_behaving wants {{\"track\": id}}: {e}"));
            }
        },
        // rules 16: {"track": id}
        "revoke_unknown" if lost_contact(&body) => match serde_json::from_slice::<Value>(&body) {
            Ok(v) => app.decision.revoke_lost(&op, id, v["track"].as_str().unwrap_or_default()),
            Err(e) => {
                return error(StatusCode::UNPROCESSABLE_ENTITY, format!("revoke_unknown wants {{\"track\": id}}: {e}"));
            }
        },
        // rules 6: {"uid": n}
        "revoke_unknown" => match serde_json::from_slice::<crate::decision::engage::AcceptUnknown>(&body) {
            Ok(a) => app.decision.revoke_unknown(&op, id, a.uid),
            Err(e) => {
                return error(StatusCode::UNPROCESSABLE_ENTITY, format!("revoke_unknown wants {{\"uid\": n}}: {e}"));
            }
        },
        _ => {
            return error(
                StatusCode::NOT_FOUND,
                format!(
                    "unknown action {action:?} (approve, reject, cancel, abort, picture, accept_unknown, revoke_unknown, accept_behaving, revoke_behaving)"
                ),
            );
        }
    };
    match result {
        Ok(o) => Json(json!({
            "dispatched": o.dispatched(),
            "intent": o.intent,
            "tasking": o.tasking,
            "space": o.space,
        }))
        .into_response(),
        Err(e) => decision_error(e),
    }
}

/// Rules 16: `accept_unknown` naming a lost contact: the contact as the check names it, and the
/// step-up's `password` or `passkey` (taken as the proof before this is read; nothing else).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AcceptLostAction {
    track: String,
    since: i64,
    #[serde(default, rename = "password")]
    _password: Option<Value>,
    #[serde(default, rename = "passkey")]
    _passkey: Option<Value>,
}

/// Rules 19: `accept_behaving`: the live track, and the step-up's `password` or `passkey` (taken
/// as the proof before this is read; nothing else).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AcceptBehavingAction {
    track: String,
    #[serde(default, rename = "password")]
    _password: Option<Value>,
    #[serde(default, rename = "passkey")]
    _passkey: Option<Value>,
}

/// Rules 16: an acceptance (or its revocation) names a lost contact (`track`), not a vehicle.
fn lost_contact(body: &[u8]) -> bool {
    serde_json::from_slice::<Value>(body).is_ok_and(|v| v.get("track").is_some_and(|t| !t.is_null()))
}

async fn inbox(State(app): State<App>) -> Response {
    Json(app.decision.inbox_json()).into_response()
}

/// `GET /api/swarms` (murmur-z07i): each swarm the fleet manifest names, with its members'
/// readiness, lost links, low batteries, centroid, hull and tasks (`crate::swarms`), made at
/// most once a second. Read-only, never logged.
async fn swarms(State(app): State<App>) -> Response {
    let v = crate::swarms::api_json(&app.world, app.decision.reserve_pct(), || app.decision.group_views());
    Json(v.as_ref().clone()).into_response()
}

/// `POST /api/restores/write_off` (rules 12): an operator writes off what is owed back: a
/// vehicle's own lost-link values (`{"uid": n, "note": "..."}`: it is lost or spent, or another
/// vehicle has its uid now) or an earlier log whose carry failed (`{"log": "<file>", "note":
/// "..."}`: gone for good). Logged as `restore.closed` under the operator's own session; the
/// note is required. 409 when nothing such is owed or an engagement is under way on the vehicle.
async fn write_off(State(app): State<App>, headers: HeaderMap, body: Bytes) -> Response {
    #[derive(Deserialize)]
    struct WriteOff {
        #[serde(default)]
        uid: Option<crate::vehicle::Uid>,
        #[serde(default)]
        log: Option<String>,
        #[serde(default)]
        note: String,
    }
    let req = match serde_json::from_slice::<WriteOff>(&body) {
        Ok(r) => r,
        Err(e) => {
            return error(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("write_off wants {{\"uid\": n}} or {{\"log\": \"<file>\"}} with a \"note\": {e}"),
            );
        }
    };
    let op = match app.auth.actor(&headers, false) {
        Ok(op) => op,
        Err(e) => return decision_error(e),
    };
    match app.decision.write_off(&op, req.uid, req.log, &req.note) {
        Ok(v) => Json(v).into_response(),
        Err(e) => decision_error(e),
    }
}

/// `POST /api/restores/unspend` (rules 15): an operator with engagement authority un-spends a
/// platform spent by its own effect that they believe survived (`{"uid": n, "note": "..."}`),
/// once the engagement that spent it ended and the platform was heard since and is heard now.
/// Logged as `platform.unspent` under the operator's own session; the note is required. Its
/// own lost-link values are owed back again (a mission waits for the restore). In a credentials
/// run it makes an armed platform taskable again, so it re-enters the credential (`"password"`,
/// or `"passkey"`: an assertion made for this un-spend, `/api/auth/step_up {"act": "unspend",
/// "uid": n}`), checked and dropped here, never logged or echoed. In that order: 403 without
/// engagement authority, 409 for a platform not spent or one the rules refuse now (a dry check:
/// nothing logged, no credential asked for), then 401 without a valid step-up.
async fn unspend(State(app): State<App>, headers: HeaderMap, body: Bytes) -> Response {
    #[derive(Deserialize)]
    struct Unspend {
        uid: crate::vehicle::Uid,
        #[serde(default)]
        note: String,
        #[serde(default)]
        password: Option<String>,
        #[serde(default)]
        passkey: Option<Value>,
    }
    let req = match serde_json::from_slice::<Unspend>(&body) {
        Ok(r) => r,
        Err(e) => {
            return error(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("unspend wants {{\"uid\": n, \"note\": \"why\"}}: {e}"),
            );
        }
    };
    let op = match app.auth.actor(&headers, false) {
        Ok(op) => op,
        Err(e) => return decision_error(e),
    };
    // only engagement authority un-spends, and only what the rules take now: both said before
    // any credential is asked for (a refused un-spend never takes, nor counts, a password)
    if let Err(e) = app.decision.unspend_check(&op, req.uid) {
        return decision_error(e);
    }
    let proof = crate::auth::Proof {
        password: req.password,
        passkey: req.passkey.filter(|p| !p.is_null()),
    };
    let step = match app.auth.step_up(&op, &format!("unspend vehicle {}", req.uid), proof, true).await {
        Ok(s) => s,
        Err(r) => return *r,
    };
    match app.decision.unspend(&op, req.uid, &req.note, step) {
        Ok(v) => Json(v).into_response(),
        Err(e) => decision_error(e),
    }
}

/// `POST /api/operator/view` (Phase G): the console says what it showed for a pending
/// intent. `{"intent_id": n, "event": "open"|"close"|"decide", "action": "approve"|"reject"
/// (decide only), "shown": {"checks": [rule ids], "warnings": [lines], "rationale": bool,
/// "tracks": [track ids]}, "open_ms": n, "client_t": ms}`. Logged as `operator.view` under
/// the operator's session; it decides nothing. The operator header is required (no default
/// operator): a display event attributed to someone who did not send it would corrupt the
/// measurement.
#[derive(Deserialize)]
struct ViewBody {
    intent_id: u64,
    #[serde(flatten)]
    view: OperatorView,
}

async fn operator_view(
    State(app): State<App>,
    headers: HeaderMap,
    body: Result<Json<ViewBody>, JsonRejection>,
) -> Response {
    let Json(body) = match body {
        Ok(b) => b,
        Err(e) => return error(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()),
    };
    // a display report is not an operator's action: it does not keep the session alive
    let op = match app.auth.actor_peek(&headers) {
        Ok(op) => op,
        Err(e) => return decision_error(e),
    };
    match app.decision.record_view(&op, body.intent_id, body.view) {
        Ok(()) => Json(json!({ "ok": true, "intent_id": body.intent_id })).into_response(),
        Err(e) => decision_error(e),
    }
}

/// The nomination form's dry run: which armed platforms could take an engagement on a track
/// now, each with its checks and preview (read-only; nothing is created or logged).
async fn engage_options(
    State(app): State<App>,
    body: Result<Json<crate::decision::engage::OptionsRequest>, JsonRejection>,
) -> Response {
    let req = match body {
        Ok(Json(req)) => req,
        Err(e) => return error(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()),
    };
    match app.decision.engage_options(req).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => decision_error(e),
    }
}

/// Rules 21: the vehicles that could be sent to identify a track, ranked (read-only).
async fn identify_options(
    State(app): State<App>,
    body: Result<Json<crate::decision::identify::OptionsRequest>, JsonRejection>,
) -> Response {
    let req = match body {
        Ok(Json(req)) => req,
        Err(e) => return error(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()),
    };
    match app.decision.identify_options(req).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => decision_error(e),
    }
}

/// The operators the bridge accepts, those with engagement authority, and how they are
/// authenticated (`credentials`: the credential file; `dev`: `MURMUR_OPERATORS`,
/// `MURMUR_ENGAGE_OPERATORS`, asserted by header).
async fn operators(State(app): State<App>) -> Response {
    Json(app.decision.operators_json()).into_response()
}

/// Collect and cover runs: the scenario clock map and each run's states (also in the
/// WebSocket `decisions` message as `space`).
async fn space_runs(State(app): State<App>) -> Response {
    Json(app.decision.space_runs_json()).into_response()
}

/// Rules 24 (bd murmur-lbw8.1): each armed vehicle's loadout and the rounds of each weapon left.
/// Read-only, no identity needed.
async fn loadouts(State(app): State<App>) -> Response {
    Json(app.decision.loadouts()).into_response()
}

async fn minefields(State(app): State<App>) -> Response {
    Json(serde_json::json!({ "minefields": app.decision.minefields_json() })).into_response()
}

async fn platforms(State(app): State<App>) -> Response {
    let world = app.world.clone();
    // rules 34: transit beside patrol where the run's rules take one
    let transit = app.decision.rules().group_orders();
    match tokio::task::spawn_blocking(move || platforms::catalog(&world, transit)).await {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(e)) => error(StatusCode::INTERNAL_SERVER_ERROR, e),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// Per-vehicle packet counters (for load tests; kept out of the UI stream), and the GCS
/// heartbeat's jitter (`crate::heartbeat`).
async fn stats(State(app): State<App>) -> Response {
    let vehicles: Map<String, Value> = app
        .world
        .vehicles()
        .iter()
        .map(|v| {
            (
                v.uid.to_string(),
                serde_json::to_value(v.link_counters()).unwrap_or(Value::Null),
            )
        })
        .collect();
    // the heartbeat thread's jitter: worst send delay and longest gap per minute
    let heartbeat = crate::heartbeat::stats().map_or(Value::Null, |s| s.json());
    // how long the periodic work takes and how regularly it runs (`crate::perf`)
    let loops = crate::perf::json();
    Json(json!({ "t": clock::wall(), "vehicles": vehicles, "gcs_heartbeat": heartbeat, "loops": loops }))
        .into_response()
}

/// `/ws` is the feed as it always was; `/ws?lod=1` asks for level of detail by the view
/// the client then sends (`{"type":"view",...}` messages, see `push`).
#[derive(Deserialize)]
struct WsQuery {
    #[serde(default)]
    lod: Option<String>,
}

async fn ws(State(app): State<App>, Query(q): Query<WsQuery>, upgrade: WebSocketUpgrade) -> Response {
    let lod = matches!(q.lod.as_deref(), Some("1" | "true" | "yes"));
    upgrade.on_upgrade(move |socket| client(socket, app, lod))
}

async fn client(mut socket: WebSocket, app: App, lod: bool) {
    let mut frames = app.frames.subscribe();
    let mut view = ClientView::new(lod.then_some(app.lod));
    let full = view.full_state(&push::build_frame(&app.world, &mut FrameCache::default()));
    if socket.send(Message::Text(full.into())).await.is_err() {
        return;
    }
    // the inbox and intents: a message type of its own, after the state
    let mut decisions = app.decision.subscribe();
    let first = decisions.borrow_and_update().clone();
    if socket
        .send(Message::Text(first.as_str().into()))
        .await
        .is_err()
    {
        return;
    }
    // tracks: another message type, sent whole whenever a track changes
    let mut tracks = app.tracks.subscribe();
    let first = tracks.borrow_and_update().clone();
    if socket
        .send(Message::Text(first.as_str().into()))
        .await
        .is_err()
    {
        return;
    }
    loop {
        tokio::select! {
            changed = decisions.changed() => {
                if changed.is_err() {
                    break;
                }
                let msg = decisions.borrow_and_update().clone();
                if socket.send(Message::Text(msg.as_str().into())).await.is_err() {
                    break;
                }
            }
            changed = tracks.changed() => {
                if changed.is_err() {
                    break;
                }
                let msg = tracks.borrow_and_update().clone();
                if socket.send(Message::Text(msg.as_str().into())).await.is_err() {
                    break;
                }
            }
            changed = frames.changed() => {
                if changed.is_err() {
                    break;
                }
                let frame = frames.borrow_and_update().clone();
                let Some(frame) = frame else { continue };
                if socket.send(Message::Text(view.delta(&frame).into())).await.is_err() {
                    break;
                }
            }
            // tasks go over REST; the only message a client sends here is its view, which
            // gets a delta at once so a pan does not wait for the next tick
            incoming = socket.recv() => match incoming {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                Some(Ok(Message::Text(text))) => {
                    if let Some(sub) = Subscription::parse(&text) {
                        view.subscribe(sub);
                        let frame = frames.borrow().clone();
                        if let Some(frame) = frame
                            && socket.send(Message::Text(view.delta(&frame).into())).await.is_err()
                        {
                            break;
                        }
                    }
                }
                Some(Ok(_)) => {}
            },
        }
    }
}

#[derive(Deserialize)]
struct WeatherQuery {
    lat: f64,
    lon: f64,
}
async fn weather(State(app): State<App>, Query(q): Query<WeatherQuery>) -> Response {
    if !murmur_weather::valid_point(q.lat, q.lon) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "lat/lon out of range"})),
        )
            .into_response();
    }
    let mut body = app.tracks.weather_json(q.lat, q.lon, clock::wall());
    // the scenario clock beside the conditions it is the time of (bd murmur-iobd.5): the
    // console's top bar shows the world's time from it, never the browser's. Display only.
    body["scenario"] = crate::space::console_clock().map_json();
    Json(body).into_response()
}

#[derive(Deserialize)]
struct ReachQuery {
    uid: Option<u64>,
    uids: Option<String>,
    bbox: Option<String>,
}

impl ReachQuery {
    /// Which vehicles it asks for: `uid`, else `uids`, else those within `bbox`, else all.
    fn of(&self) -> Result<crate::tracks::ReachOf, String> {
        use crate::tracks::ReachOf;
        if let Some(u) = self.uid {
            return Ok(ReachOf::uid(u));
        }
        if let Some(list) = &self.uids {
            return list
                .split(',')
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.trim().parse::<u64>().map_err(|_| format!("uids: {s:?} is not a vehicle uid")))
                .collect::<Result<_, _>>()
                .map(ReachOf::Uids);
        }
        if let Some(b) = &self.bbox {
            let v = b.split(',').map(|x| x.trim().parse::<f64>()).collect::<Result<Vec<_>, _>>();
            return match v.ok().and_then(|v| <[f64; 4]>::try_from(v).ok()) {
                Some([w, s, e, n]) if murmur_weather::valid_point(s, w) && murmur_weather::valid_point(n, e) && w < e && s < n => {
                    Ok(ReachOf::Within([w, s, e, n]))
                }
                _ => Err("bbox must be west,south,east,north within lat/lon bounds".into()),
            };
        }
        Ok(ReachOf::All)
    }
}
/// bd murmur-4tq: each vehicle's sensor reach now (`Tracks::reach_json`), computed off the
/// async workers (a vehicle's answer whose cache has lapsed takes a few milliseconds).
async fn sensing_reach(State(app): State<App>, Query(q): Query<ReachQuery>) -> Response {
    let of = match q.of() {
        Ok(of) => of,
        Err(e) => return error(StatusCode::BAD_REQUEST, e),
    };
    let (tracks, world) = (app.tracks.clone(), app.world.clone());
    match tokio::task::spawn_blocking(move || tracks.reach_json(&world, &of, clock::wall())).await {
        Ok(v) => Json(reach_note(v, app.decision.rules(), app.decision.watch())).into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, format!("sensor reach: {e}")),
    }
}

/// The sensor reach answer (`GET /api/sensing/reach`, MCP `get_sensor_reach`) as agents read it:
/// under rules 33, where it shows reaches (the physical model), its note also says each is the
/// even-chance range and an identify order's standoff 70 % of the camera's (`reach::p50_words`, at
/// the run's watch bar); under older rules, and under the legacy model, as it was.
pub(crate) fn reach_note(mut v: Value, rules: &murmur_decide::RulesConfig, watch: &murmur_decide::WatchSettings) -> Value {
    let shows = v["vehicles"].is_array() && v["model"].as_str() == Some("physical") && v["available"] == json!(true);
    if rules.scenario_settings()
        && shows
        && let Some(note) = v.get("note").and_then(Value::as_str)
    {
        let words = crate::tracks::reach::p50_words(watch.bar);
        let mut first = words.chars();
        let words = first.next().map(|c| c.to_uppercase().chain(first).collect::<String>()).unwrap_or_default();
        v["note"] = json!(format!("{note} {words}"));
    }
    v
}

/// `GET /api/policy` (read-only, no identity needed): the policy in force as MCP `get_policy`
/// serves it, with its decision rules and the nomination's defaults (the console's forms read
/// them: `Decision::policy_api_json`).
async fn policy(State(app): State<App>) -> Response {
    Json(app.decision.policy_api_json()).into_response()
}

#[derive(Deserialize)]
struct WeatherGridQuery { bbox: String }
async fn weather_grid(State(app): State<App>, Query(q): Query<WeatherGridQuery>) -> Response {
    let bounds = q.bbox.split(',').map(str::parse::<f64>).collect::<Result<Vec<_>,_>>();
    if let Ok(b) = bounds && let Ok([w,s,e,n]) = <[f64;4]>::try_from(b)
        && murmur_weather::valid_point(s,w) && murmur_weather::valid_point(n,e) && w < e && s < n
    {
        return Json(app.tracks.weather_grid_json([w,s,e,n], clock::wall())).into_response();
    }
    (StatusCode::BAD_REQUEST, Json(json!({"error": "bbox must be west,south,east,north within lat/lon bounds"}))).into_response()
}

// ---- operator groups: non-decision, never logged ----

fn now_ms() -> u64 {
    (clock::wall() * 1000.0) as u64
}

/// Operator-only writes. Reject agent credentials even alongside a dev operator id.
fn operator_only(app: &App, headers: &HeaderMap) -> Result<crate::decision::Actor, Box<Response>> {
    // as the node-loss routes tell an agent: its id header, or any key (an operator's request
    // carries a session cookie or, in a dev run, the operator header, never Authorization)
    if headers.contains_key(crate::mcp::AGENT_HEADER) || headers.contains_key(header::AUTHORIZATION) {
        return Err(Box::new(error(StatusCode::FORBIDDEN, "an agent may read this, only an operator writes it")));
    }
    app.auth.actor(headers, false).map_err(|e| Box::new(decision_error(e)))
}

fn known_uids(app: &App) -> HashSet<crate::vehicle::Uid> {
    app.world.vehicles().iter().map(|v| v.uid).collect()
}

fn group_error(e: crate::groups::GroupError) -> Response {
    error(StatusCode::BAD_REQUEST, e.to_string())
}

/// `GET /api/groups`: the operator groups. Read-only, no identity needed.
async fn groups_list(State(app): State<App>) -> Response {
    let groups = app.groups.read().unwrap_or_else(|e| e.into_inner()).list();
    Json(json!({ "t": now_ms(), "groups": groups })).into_response()
}

#[derive(Deserialize)]
struct GroupCreate {
    name: String,
    #[serde(default)]
    members: Vec<crate::vehicle::Uid>,
    #[serde(default)]
    color: Option<String>,
}

/// `POST /api/groups`: 201 with the group and any `dropped` uids (not in the fleet).
async fn groups_create(State(app): State<App>, headers: HeaderMap, body: Result<Json<GroupCreate>, JsonRejection>) -> Response {
    let op = match operator_only(&app, &headers) {
        Ok(op) => op,
        Err(r) => return *r,
    };
    let req = match body {
        Ok(Json(r)) => r,
        Err(e) => return error(StatusCode::BAD_REQUEST, e.body_text()),
    };
    let known = known_uids(&app);
    let made = app
        .groups
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .create(&req.name, &req.members, req.color, &known, now_ms(), op.operator().as_str());
    match made {
        Ok((g, dropped)) => {
            let mut v = serde_json::to_value(g).unwrap_or(Value::Null);
            v["dropped"] = json!(dropped);
            (StatusCode::CREATED, Json(v)).into_response()
        }
        Err(e) => group_error(e),
    }
}

fn uid_list(v: Option<&Value>) -> Result<Option<Vec<crate::vehicle::Uid>>, &'static str> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(a)) => a
            .iter()
            .map(|u| u.as_u64().ok_or("uids are integers"))
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(_) => Err("uids are a list of integers"),
    }
}

/// `PATCH /api/groups/{id}`: `name`, `color` (null clears), `add`, `remove`, `members`. Any group,
/// one the watch officer made included: the operator's change takes it from the officer
/// (`changed_by`), which may change it no more.
async fn groups_patch(State(app): State<App>, Path(id): Path<String>, headers: HeaderMap, body: Result<Json<Map<String, Value>>, JsonRejection>) -> Response {
    let op = match operator_only(&app, &headers) {
        Ok(op) => op,
        Err(r) => return *r,
    };
    let b = match body {
        Ok(Json(b)) => b,
        Err(e) => return error(StatusCode::BAD_REQUEST, e.body_text()),
    };
    let name = match b.get("name") {
        None => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return error(StatusCode::BAD_REQUEST, "a name is text"),
    };
    let color = match b.get("color") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(s)) => Some(Some(s.clone())),
        Some(_) => return error(StatusCode::BAD_REQUEST, "a colour is text or null"),
    };
    let (add, remove, members) = match (uid_list(b.get("add")), uid_list(b.get("remove")), uid_list(b.get("members"))) {
        (Ok(a), Ok(r), Ok(m)) => (a.unwrap_or_default(), r.unwrap_or_default(), m),
        (Err(r), _, _) | (_, Err(r), _) | (_, _, Err(r)) => return error(StatusCode::BAD_REQUEST, r),
    };
    let known = known_uids(&app);
    let patch = crate::groups::Patch { name, color, add, remove, members };
    let done = app.groups.write().unwrap_or_else(|e| e.into_inner()).patch(&id, patch, &known, now_ms(), op.operator().as_str());
    match done {
        Ok(Some((g, dropped))) => {
            let mut v = serde_json::to_value(g).unwrap_or(Value::Null);
            v["dropped"] = json!(dropped);
            Json(v).into_response()
        }
        Ok(None) => error(StatusCode::NOT_FOUND, format!("no group {id}")),
        Err(e) => group_error(e),
    }
}

/// `DELETE /api/groups/{id}`: 204, or 404.
async fn groups_delete(State(app): State<App>, Path(id): Path<String>, headers: HeaderMap) -> Response {
    if let Err(r) = operator_only(&app, &headers) {
        return *r;
    }
    if app.groups.write().unwrap_or_else(|e| e.into_inner()).delete(&id) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        error(StatusCode::NOT_FOUND, format!("no group {id}"))
    }
}

// ---- operator tasking for the watch officer: guidance, not a decision ----

/// `GET /api/tasking`: every item, newest first (the officer sends only the active ones), with
/// how far the officer has each and its replies, `officer`: the agent that last read it and when
/// (null: none has), and `officer_replies` (this bridge offers the officer `reply_tasking`, so an
/// item it had and has not answered can be shown as such; false where it does not). No identity needed; a read that names an agent
/// (its id header or key, as `/mcp` takes them) is remembered as the officer's last read, one that
/// names none or a wrong one is served all the same.
async fn tasking_list(State(app): State<App>, headers: HeaderMap) -> Response {
    let now = now_ms();
    let mut store = app.tasking.write().unwrap_or_else(|e| e.into_inner());
    if let Ok(Some(agent)) = app.auth.agent_of(&headers) {
        store.read_by(agent.as_str(), now);
    }
    let officer = store.reader().map(|(agent, t)| json!({ "agent": agent, "read_t": t }));
    Json(json!({ "t": now, "items": store.list(), "officer": officer, "officer_replies": store.replies_kept() })).into_response()
}

#[derive(Deserialize)]
struct TaskingPost {
    text: String,
}

/// `POST /api/tasking`: 201 the item; 400 on empty or over-long text; 403 for an agent.
async fn tasking_post(State(app): State<App>, headers: HeaderMap, body: Result<Json<TaskingPost>, JsonRejection>) -> Response {
    let op = match operator_only(&app, &headers) {
        Ok(op) => op,
        Err(r) => return *r,
    };
    let req = match body {
        Ok(Json(r)) => r,
        Err(e) => return error(StatusCode::BAD_REQUEST, e.body_text()),
    };
    let made = app
        .tasking
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .post(&req.text, op.operator().as_str(), now_ms());
    match made {
        Ok(item) => (StatusCode::CREATED, Json(item)).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskingAck {
    state: crate::tasking::AckState,
    #[serde(default)]
    wake: Option<u64>,
    #[serde(default)]
    why: Option<String>,
}

/// `POST /api/tasking/{id}/ack` `{state: waiting|seen|processed|failed, wake, why}`: the watch
/// officer says how far it has an item (`crate::tasking`): 200 the item; 403 for a request that
/// names no agent (an operator's); 400 for an unknown state, a field other than these (an
/// acknowledgement never carries text or `active`), or a state without its `wake` or `why`; 404
/// for an unknown id; 409 for a state that would move the item back. Display only: never logged.
async fn tasking_ack(State(app): State<App>, Path(id): Path<String>, headers: HeaderMap, body: Result<Json<TaskingAck>, JsonRejection>) -> Response {
    let agent = match app.auth.agent_of(&headers) {
        Ok(Some(a)) => a,
        Ok(None) => {
            return error(
                StatusCode::FORBIDDEN,
                "only the watch officer, an agent, acknowledges tasking (its X-Murmur-Agent header in a dev run, else its key)",
            );
        }
        Err(e) => return decision_error(e),
    };
    let req = match body {
        Ok(Json(r)) => r,
        Err(e) => return error(StatusCode::BAD_REQUEST, e.body_text()),
    };
    let ack = crate::tasking::Ack { state: req.state, wake: req.wake, why: req.why.as_deref(), agent: agent.as_str() };
    match app.tasking.write().unwrap_or_else(|e| e.into_inner()).ack(&id, ack, now_ms()) {
        Ok(item) => Json(item).into_response(),
        Err(crate::tasking::AckError::Unknown) => error(StatusCode::NOT_FOUND, format!("no tasking {id}")),
        Err(crate::tasking::AckError::Invalid(why)) => error(StatusCode::BAD_REQUEST, why),
        Err(crate::tasking::AckError::Behind(why)) => error(StatusCode::CONFLICT, why),
    }
}

/// `POST /api/tasking/{id}/deactivate`: retire guidance that no longer applies.
async fn tasking_deactivate(State(app): State<App>, Path(id): Path<String>, headers: HeaderMap) -> Response {
    if let Err(r) = operator_only(&app, &headers) {
        return *r;
    }
    match app.tasking.write().unwrap_or_else(|e| e.into_inner()).deactivate(&id) {
        Some(item) => Json(item).into_response(),
        None => error(StatusCode::NOT_FOUND, format!("no tasking {id}")),
    }
}
