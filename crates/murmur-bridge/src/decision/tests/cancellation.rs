//! Cancellation through the real policy, fake autopilots and audit replay.
use super::super::cancel::Request;
use super::*;

fn request(r: &Rig, id: IntentId, action: &str) -> Request {
    let v = r.d.cancellations();
    let c = v["choices"]
        .as_array()
        .expect("test fixture")
        .iter()
        .find(|c| c["id"] == id.0)
        .unwrap_or_else(|| panic!("missing {id}: {v}"));
    serde_json::from_value(json!({"choice": c, "run": v["run"], "action": action}))
        .expect("test fixture")
}

fn transit(uid: Uid) -> IntentRequest {
    let mut req = simple("transit", uid);
    req.params.route = Some(vec![[LON + 0.004, LAT]]);
    req
}

#[tokio::test(start_paused = true)]
async fn cancel_a_transit_then_refuse_stale_clicks_and_never_offer_hold() {
    let r = rig();
    r.vehicle(1, Firmware::Copter, "x10", (LAT, LON));
    sleep(Duration::from_secs(1)).await;
    let old = r.d.submit(&op1(), transit(1)).await.expect("test fixture");
    assert_eq!(old.state, State::Dispatched, "{}", old.intent);
    let again = request(&r, old.id, "rtl");
    let mut wrong = request(&r, old.id, "hold");
    wrong.run.push('x');
    assert_eq!(
        r.d.cancel_order(&op1(), wrong)
            .await
            .expect_err("refused")
            .status,
        409
    );
    let v =
        r.d.cancel_order(&op1(), request(&r, old.id, "hold"))
            .await
            .expect("test fixture");
    let id = IntentId(v["intent"]["id"].as_u64().expect("test fixture"));
    assert_eq!(v["intent"]["state"], "dispatched", "{v}");
    assert_eq!(
        v["intent"]["rationale"],
        format!("Cancel {} and hold", old.id)
    );
    assert_eq!(
        r.d.cancel_order(&op1(), again)
            .await
            .expect_err("refused")
            .status,
        409
    );
    assert_eq!(r.d.cancellations()["choices"], json!([]));
    assert_eq!(r.run_until_finished(id, 60).await, State::Done);
    assert!(
        r.reason(old.id).contains("superseded"),
        "{}",
        r.reason(old.id)
    );
    r.replays();
}

#[tokio::test(start_paused = true)]
async fn no_cancel_on_station_even_before_the_engine_tick() {
    let r = rig();
    r.vehicle(1, Firmware::Copter, "x10", (LAT, LON));
    sleep(Duration::from_secs(1)).await;
    let old = r.d.submit(&op1(), orbit(1)).await.expect("test fixture");
    let req = request(&r, old.id, "hold");
    for _ in 0..300 {
        sleep(Duration::from_secs(1)).await;
        if r.world.tasks.current_ops()[0].state == OpState::Done {
            break;
        }
    }
    assert_eq!(r.world.tasks.current_ops()[0].state, OpState::Done);
    assert_eq!(r.state(old.id), State::Dispatched);
    assert_eq!(
        r.d.cancel_order(&op1(), req)
            .await
            .expect_err("refused")
            .status,
        409
    );
    r.d.tick();
    assert_eq!(r.state(old.id), State::Done);
    assert_eq!(r.d.cancellations()["choices"], json!([]));
    r.replays();
}

#[tokio::test(start_paused = true)]
async fn cancel_cannot_take_a_newer_pending_proposal() {
    let mut policy = waiting_policy();
    let mut tier = policy.tiers.last().expect("test fixture").clone();
    tier.name = "test-patrol".into();
    tier.when.kind = Some(vec![murmur_decide::TaskKind::Patrol]);
    tier.tier = murmur_decide::Tier::Human;
    policy.tiers.insert(0, tier);
    let r = rig_with(policy);
    r.vehicle(1, Firmware::Copter, "x10", (LAT, LON));
    sleep(Duration::from_secs(1)).await;
    let old = r.d.submit(&op1(), orbit(1)).await.expect("test fixture");
    let stale = request(&r, old.id, "hold");
    let new =
        r.d.submit(&op1(), patrol(1, vec![[LON, LAT], [LON + 0.004, LAT]]))
            .await
            .expect("test fixture");
    assert_eq!(new.state, State::PendingApproval, "{}", new.intent);
    assert_eq!(
        r.d.cancel_order(&op1(), stale)
            .await
            .expect_err("refused")
            .status,
        409
    );
    let mut withdrawal = request(&r, new.id, "withdraw");
    withdrawal.note = Some("Changed plan".into());
    r.d.cancel_order(&op1(), withdrawal)
        .await
        .expect("test fixture");
    assert_eq!(r.state(new.id), State::Voided);
    assert!(r.reason(new.id).contains("Changed plan"));
    assert_eq!(r.state(old.id), State::Dispatched);
    r.replays();
}

#[tokio::test(start_paused = true)]
async fn cancelling_over_a_silent_link_queues_the_replacement() {
    let r = rig();
    let (cell, watch) = r.watched(1, Firmware::Copter, "x10", (LAT, LON), quick());
    sleep(Duration::from_secs(1)).await;
    let old = r.d.submit(&op1(), transit(1)).await.expect("test fixture");
    super::queue::go_silent(&cell, &watch, 5.0);
    let v =
        r.d.cancel_order(&op1(), request(&r, old.id, "hold"))
            .await
            .expect("test fixture");
    assert_eq!(v["intent"]["state"], "queued", "{v}");
    let hold = IntentId(v["intent"]["id"].as_u64().expect("test fixture"));
    watch.set_cut(false);
    sleep(Duration::from_secs(1)).await;
    assert_eq!(r.run_until_finished(hold, 60).await, State::Done);
    r.replays();
}

#[tokio::test(start_paused = true)]
async fn cancelling_a_group_excludes_a_member_taken_by_another_order() {
    let r = rig();
    let mut req = transit(1);
    req.uids = vec![1, 2, 3];
    req.params.route = Some(vec![[LON, LAT], [LON + 0.004, LAT]]);
    for &u in &req.uids {
        r.vehicle(u, Firmware::Copter, "x10", (LAT, LON + u as f64 * 0.0001));
    }
    sleep(Duration::from_secs(1)).await;
    let old = r.d.submit(&op1(), req).await.expect("test fixture");
    assert_eq!(old.state, State::Dispatched, "{}", old.intent);
    let stale = request(&r, old.id, "hold");
    let other = r.d.submit(&op1(), orbit(2)).await.expect("test fixture");
    assert_eq!(
        r.d.cancel_order(&op1(), stale)
            .await
            .expect_err("refused")
            .status,
        409
    );
    let v =
        r.d.cancel_order(&op1(), request(&r, old.id, "hold"))
            .await
            .expect("test fixture");
    assert_eq!(v["intent"]["uids"], json!(["1", "3"]), "{v}");
    assert_eq!(v["members"].as_object().expect("test fixture").len(), 2);
    r.d.tick();
    assert_eq!(r.state(other.id), State::Dispatched);
    r.replays();
}

#[tokio::test(start_paused = true)]
async fn cancelling_an_active_transit_with_rtl_is_a_new_checked_order() {
    let r = rig();
    r.vehicle(1, Firmware::Copter, "x10", (LAT, LON));
    sleep(Duration::from_secs(1)).await;
    let old = r.d.submit(&op1(), transit(1)).await.expect("transit");
    for _ in 0..60 {
        sleep(Duration::from_secs(1)).await;
        r.d.tick();
        if r.world.tasks.current_ops()[0].state == OpState::Active {
            break;
        }
    }
    assert_eq!(r.world.tasks.current_ops()[0].state, OpState::Active);
    let v =
        r.d.cancel_order(&op1(), request(&r, old.id, "rtl"))
            .await
            .expect("cancel");
    assert_eq!(v["intent"]["kind"], "rtl");
    assert_eq!(v["intent"]["state"], "dispatched", "{v}");
    let id = IntentId(v["intent"]["id"].as_u64().expect("id"));
    assert_eq!(r.run_until_finished(id, 180).await, State::Done);
    r.replays();
}
