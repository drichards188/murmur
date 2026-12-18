# Cancelling orders

In **Command log**, choose **Cancel** on an unfinished task, check the vehicles
listed, then choose **Cancel and hold** or **Cancel and return home**. **Keep
order** closes the review without sending anything. For orders older than the
30 most recent taskings, use **Find earlier unfinished orders**.

## What can change

| Order | Action and result |
| --- | --- |
| Pending, including a first signature | **Withdraw order** in the Inbox voids the proposal and its signatures. |
| Queued, including carry-over | **Withdraw from queue** stops retries. If a start went unconfirmed the vehicle may still be running it. Check telemetry and issue a fresh Hold or Return Home if needed. |
| Orbit, patrol or transit | Cancel during delivery or travel. Once on station, through the first lap, or holding at the destination, give a new order directly. |
| Hold or completed task | Cancel is disabled, including while an established orbit continues. |
| Return home or antenna tracking in progress | Cancel and hold. The tracker stops following its target. |
| Identify | An outstanding identification is work even after arrival. Replacing it ends the look and prevents an automatic return to the previous mission. |
| Lay | Replacement stops further laying. Mines already laid remain in place. |
| Group | Replace only unfinished members together. Completed, reassigned and separately queued members stay out of the selection. Withdraw queued shares in the Queue. |
| Collect or cover | Cancel the request on its card. A pass under way cannot be recalled. |
| Approved or dispatched engagement | Use the engagement card to stop it with its approved fallback or cease remaining fire. Released rounds cannot be recalled. |

## Delivery and authority

Only operators may cancel another source's work. An agent can withdraw its
own pending proposal. A replacement follows the normal policy, queue, expiry
and restart rules. The original mission may continue until delivery. Check the
replacement in the log for confirmation. Cancelling never restores a previous
assignment automatically.

## Bridge and replay

`GET /api/cancellations` returns the run hash and available choices. An
authenticated operator posts the run, unchanged choice and one offered action
(`withdraw`, `hold`, `rtl`) to the same path. The bridge rechecks the task,
membership and outstanding approvals under its decision lock. A stale view or
a conflicting order gets HTTP 409. Review the fresh list before retrying.

Withdrawals use the existing operator action and void or space cancellation
events. A vehicle replacement is a new operator proposal naming the original
intent in its rationale. Replay checks the new order's authority, checks,
queue, dispatch and outcomes. The original operation records supersession.
