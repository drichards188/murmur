//! Operator cancellation (docs/ORDER-CANCEL.md). A vehicle cannot execute a void.
//! Replace its current order through the same checks and delivery as any other order.

use super::{Actor, Core, Decision, DecisionError, OpState, Outcome, duid, engine_err};
use murmur_decide::{IntentId, Proposal, Rationale, State, Task, TaskKind, Uid};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Withdraw,
    Hold,
    Rtl,
}

/// Echoed by the console. Compare the whole selection under the decision lock, including
/// individual member orders (a re-form can change these without changing the group id).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Choice {
    pub id: IntentId,
    kind: TaskKind,
    state: State,
    pub orders: BTreeMap<Uid, IntentId>,
    signatures: usize,
    uncertain: bool,
    taskings: BTreeMap<Uid, u64>,
    pub actions: Vec<Action>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub run: String,
    pub choice: Choice,
    pub action: Action,
    pub note: Option<String>,
}

fn choices(core: &Core) -> BTreeMap<IntentId, Choice> {
    let mut out = BTreeMap::new();
    // Withdrawals are separate from vehicle stops. They send nothing to a vehicle.
    for i in core.engine.intents() {
        if !matches!(
            i.state(),
            State::PendingApproval | State::Queued | State::Approved | State::AutoApproved
        ) && !(i.spec().task.is_space() && i.state() == State::Dispatched)
        {
            continue;
        }
        if i.spec().kind() == TaskKind::Engage && i.state() != State::PendingApproval {
            continue;
        }
        out.insert(
            i.id(),
            Choice {
                id: i.id(),
                kind: i.spec().kind(),
                state: i.state(),
                orders: i.spec().uids.iter().map(|u| (u.clone(), i.id())).collect(),
                signatures: i.concurrences().len() + usize::from(i.approval().is_some()),
                uncertain: i.dispatched_before() || !i.maybe_started().is_empty(),
                taskings: BTreeMap::new(),
                actions: vec![Action::Withdraw],
            },
        );
    }
    // The engine can still say dispatched between reaching the goal and the next
    // decision tick. Read the op itself. Never act on an established orbit or hold.
    for (&id, run) in &core.running {
        let Some(i) = core.engine.intent(id) else {
            continue;
        };
        if i.state() != State::Dispatched
            || matches!(i.spec().kind(), TaskKind::Engage | TaskKind::Hold)
        {
            continue;
        }
        let root = i
            .spec()
            .parent()
            .and_then(|pid| core.engine.intent(pid))
            .unwrap_or(i);
        for op in &run.tasking.ops {
            let uid = duid(op.uid);
            let state = op.state();
            // An identify still has an outstanding look even once on station.
            if run.lost.contains(&op.id)
                || core.engine.last_dispatch_on(&uid) != Some(id)
                || (state.is_terminal() && !(state == OpState::Done && run.look))
                || run.tasking.kind == crate::tasks::TaskKind::Hold
            {
                continue;
            }
            let entry = out.entry(root.id()).or_insert_with(|| Choice {
                id: root.id(),
                kind: root.spec().kind(),
                state: root.state(),
                orders: BTreeMap::new(),
                signatures: 0,
                uncertain: false,
                taskings: BTreeMap::new(),
                actions: if matches!(i.spec().kind(), TaskKind::Track | TaskKind::Rtl) {
                    vec![Action::Hold]
                } else {
                    vec![Action::Hold, Action::Rtl]
                },
            });
            entry.taskings.insert(uid.clone(), run.tasking.id);
            entry.orders.insert(uid, id);
        }
    }
    out
}

fn check_request(core: &Core, request: &Request) -> Result<(), DecisionError> {
    let c = &request.choice;
    if request.run != core.engine.run_hash()
        || !c.actions.contains(&request.action)
        || choices(core).get(&c.id) != Some(c)
    {
        return Err(DecisionError::new(
            409,
            "Order or run changed. Refresh and review the current order.",
        ));
    }
    Ok(())
}

impl Decision {
    /// On demand, independent of the bounded task and intent histories on the feed.
    pub fn cancellations(&self) -> Value {
        let core = self.lock();
        json!({"run": core.engine.run_hash(), "choices": choices(&core).into_values().rev().collect::<Vec<_>>()})
    }

    pub async fn cancel_order(&self, by: &Actor, request: Request) -> Result<Value, DecisionError> {
        // Check before doing any terrain work on the requested selection and
        // again under the dispatch lock after the asynchronous fetch.
        check_request(&self.lock(), &request)?;
        if request
            .note
            .as_ref()
            .is_some_and(|s| s.chars().count() > 300)
        {
            return Err(DecisionError::new(
                422,
                "Use at most 300 characters for the cancellation note.",
            ));
        }
        let task = match request.action {
            Action::Hold => Some(Task::Hold {}),
            Action::Rtl => Some(Task::Rtl {}),
            Action::Withdraw => None,
        };
        let proposal = if let Some(task) = task {
            let mut p = Proposal::new(task, request.choice.orders.keys().cloned().collect());
            if p.uids.len() > 1 && self.rules.group_orders() {
                p.group = Some(murmur_decide::group::GroupSpec {
                    min_members: Some(p.uids.len() as u32),
                    ..Default::default()
                });
            }
            p.rationale = Some(
                Rationale::new(format!(
                    "Cancel {} and {}{}",
                    request.choice.id,
                    p.task.kind().as_str(),
                    request
                        .note
                        .as_deref()
                        .map(|n| format!(". {n}"))
                        .unwrap_or_default()
                ))
                .map_err(|e| DecisionError::new(422, e.to_string()))?,
            );
            p.validate()
                .map_err(|e| DecisionError::new(422, e.to_string()))?;
            self.prefetch_grouped(&p.task, &p.uids, p.group.as_ref())
                .await;
            Some(p)
        } else {
            None
        };
        let result = self.cancel_locked(&mut self.lock(), by, request, proposal);
        self.publish();
        result
    }

    fn cancel_locked(
        &self,
        core: &mut Core,
        by: &Actor,
        request: Request,
        proposal: Option<Proposal>,
    ) -> Result<Value, DecisionError> {
        check_request(core, &request)?;
        let c = request.choice;
        let out = if let Some(p) = proposal {
            self.replace_order(core, by, &c, p)?
        } else {
            self.withdraw_locked(core, by, c.id, request.note)?
        };
        let members: BTreeMap<_, _> = core
            .engine
            .intent(out.id)
            .into_iter()
            .flat_map(|i| i.members())
            .filter_map(|(uid, mid)| {
                let m = core.engine.intent(*mid)?;
                Some((uid, json!({"id": mid, "state": m.state()})))
            })
            .collect();
        Ok(json!({"intent": out.intent, "members": members, "space": out.space}))
    }

    fn replace_order(
        &self,
        core: &mut Core,
        by: &Actor,
        c: &Choice,
        p: Proposal,
    ) -> Result<Outcome, DecisionError> {
        // Ordinary dispatch voids other pending orders and can stop an engagement.
        // That authority is never implicit in cancelling one particular order.
        for other in core.engine.intents() {
            if other.id() == c.id {
                continue;
            }
            let waiting = matches!(
                other.state(),
                State::PendingApproval | State::Approved | State::AutoApproved | State::Queued
            );
            let engaged =
                other.spec().kind() == TaskKind::Engage && other.play_state() == State::Dispatched;
            if (waiting || engaged) && other.spec().uids.iter().any(|u| c.orders.contains_key(u)) {
                return Err(DecisionError::new(
                    409,
                    format!(
                        "Review {} first. Replacing {} could stop that order too.",
                        other.id(),
                        c.id
                    ),
                ));
            }
        }
        let session = Self::session(
            &mut core.engine,
            &mut core.sessions,
            &core.logins,
            by,
            &self.engage_operators,
            self.auth,
        )?;
        let id = core
            .engine
            .submit(
                session.authority(),
                p,
                &self.snapshot(),
                &self.terrain.oracle(),
            )
            .map_err(engine_err)?
            .id();
        self.after_decision(core, id)
    }
}
