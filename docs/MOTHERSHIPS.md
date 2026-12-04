# Motherships: carried nodes, launches and relayed links

Draft spec, 2026-11-24. Research and sources: `docs/research/motherships.md` (section numbers
below refer to it). Nothing here is built. Status of each item is "missing" unless stated.

## 1. What it is for

A mothership carries smaller nodes, releases them during a run, and relays their control link.
Three carriers drive the work:

| Carrier | Children | Child class | Link of children |
|---|---|---|---|
| MQ-9B carrier (ours) | Altius-600 scouts, Altius-600M and Switchblade 600 strikers | nodes (strikers carry a `self` weapon) | relayed through the carrier |
| Offshore support vessel, Stirling Castle type (ours; red twin) | Magura V5, REMUS 600 | nodes | Magura on its own SATCOM; REMUS through the ship's acoustic modem |
| MV11 (ours) | 18 Stings | munitions (an engagement's round) | none needed |

The questions it lets Murmur ask: when does a launch start a clock a person must beat; what does
losing the relay do to its children; can two signatures per strike keep up with a salvo; and
(red twin) when does a launcher that looks like traffic become hostile.

## 2. Design decisions already taken (this conversation)

- A child is a **node** if it can be ordered after launch; a **munition** if the release is the
  whole decision (research section 4). Only the Sting is a munition.
- The launch is a vehicle order, not an engagement. Each strike by an armed child is its own
  nomination, two signatures, never automatic, as every engagement.
- Nodes act from their type's coding (feedback: self-contained nodes): no situation hot-wires
  a red launch or kill. A red carrier launches by an `[[order]]` to its node.
- Estimates are marked `[E]` in the catalog, with the reasoning, as `docs/research/weapons.md`
  does.

## 3. Decisions taken by the owner (2026-11-24)

1. **Naval pair's mission: a far strike** on a declared hostile ship. Mine hunting with the
   REMUS is out of scope (it would need red mines, which do not exist). The REMUS's role in the
   strike stays open.
2. **An armed child's launch goes to a person**: one ordinary approval per launch request (the
   engine expands "launch six Maguras" into timed launches under it). No engagement authority,
   no second signer, never automatic. Guardrails:
   - the card says "approving this launches the children; it does not authorise any strike,
     each strike needs its own nomination and two signatures";
   - the launch dry run is the substance of the approval (the child's `remaining_s` and reach
     under current conditions);
   - an unarmed child's launch stays on the ordinary table;
   - an approval not started within the usual hold (120 s) returns to the inbox;
   - in autoplay op-auto approves it.
   Expected finding to measure: people launch late, since the launch comes minutes before any
   contact exists.
3. **Rules version**: M2 to M5 change what the engine decides on, so they are rules 36
   (`CARRIER_SINCE`), staged behind `RULES_NEWEST` as rules 30 and 33 were. M1, M7 and the
   catalog are no rules change. (Proposed; not yet confirmed by the owner.)

## 4. The missing capabilities

### M1. Carried fleet members (stowed state)

**Missing:** every vehicle is spawned and running at start (`sim/swarm.py` `plan()`/`main()`);
the nearest things are `moored` and `start_at` (`crates/murmur-standins/src/config.rs`), neither
follows a moving host.

**Spec.**
- Fleet schema: a `[[vehicle]]` or swarm member may say `carried_by = "<callsign or uid>"` and
  optionally `bay = "<name>"`. The manifest (`sim/run/fleet.json`) records `carried_by` per
  vehicle; `swarm.py --manifest-only` writes it.
- A stowed stand-in holds the carrier's position and velocity each step (reads the carrier's
  state from the stand-ins process; both are stand-ins, so one process holds both, no network
  hop). It reports telemetry as `stowed` (a new vehicle fact, below), sends no mission traffic,
  does not drain endurance, and takes no order except `launch`.
- Stowed children are SITL-excluded: carried children are stand-ins only (a carrier may be SITL
  or stand-in; if SITL, its children follow the bridge's telemetry of it, not the stand-in's
  own state). First build: stand-in carriers only.
- Vehicle fact `stowed: { carrier, bay }` rides the heartbeat/telemetry path the bridge already
  turns into vehicle facts. Every decision logs it (`run.started` carries each vehicle's
  `carried_by` so replay knows the topology; `<log stem>.fleet.json` carries it too).
- Carry-over after a restart: a stowed child stays stowed on the same carrier only; a launched
  child is carried as any vehicle is today.

**Acceptance.** A fleet with a carrier and three stowed children starts; the console shows them
inside the carrier, not on the map as free vehicles; a carrier moving 20 km drags them with it;
none drain battery; ordering any of them anything but `launch` is refused with the reason.

### M2. The launch order

**Missing:** no way to bring a vehicle into play mid-run.

**Spec.** New task kind `launch` (REST `propose_intent`, MCP, console): `carrier`, `children`
(uids, or `count` and `kind`), `then` (what the child does at once: orbit, hold, or a stated
task). Per carrier kind in the catalog:

- `launcher = { kind = "pylon" | "crane" | "tube", interval_s, stop_below_mps, max_sea_state,
  max_alt_m }`. Pylon: one child per `interval_s` (seconds), carrier above a minimum speed.
  Crane: one per `interval_s` (minutes), carrier at or below `stop_below_mps` and sea state at
  or below `max_sea_state`, else refused with the condition named. Tube (Sting): per engagement
  release, not an order (M6).
- The engine judges the launch on the facts it logs: carrier reporting and not silent, child
  stowed on that carrier, launcher conditions met, carrier link up to carry the child's first
  report, no keep-out violation at the release point (children are ours: the friendly keep-out
  of the new node is the carrier's own position).
- Logged: `carrier.launch` (carrier, child, bay, the carrier's position and the launcher's
  condition facts) before the order goes out (rules 7's "start logged ahead"). The child's
  `stowed` fact clears on its first report from outside the bay. A launch that fails (carrier
  silent, link down) is `carrier.launch_failed` with the reason; the child stays stowed.
- Launch interval enforcement: the engine refuses a second launch inside `interval_s`; a request
  for several children is expanded by the engine into timed launches (`carrier.launch` at each
  time), so a seven-boat vessel launch takes the real time (research 4.1).
- Policy: `launch` of an unarmed child follows the ordinary table; launch of an armed child is
  never automatic (decision 2, section 3). Approval and rejection as any intent; `cancel` stops
  remaining launches in an expanded request.

**Replay.** Replay rechecks each launch against the logged facts (stowed, launcher conditions,
interval). Tamper cases: `launch_unstowed`, `launch_too_soon`, `launch_outside_conditions`.

**Acceptance.** Launch two Switchblades from a pylon carrier 10 s apart: both leave, second one
refused if asked at 5 s with the reason. A crane launch in sea state 5 is refused with "sea
state 5 exceeds the vessel's 3".

### M3. Relayed links (the link emulator)

**Missing:** links go vehicle to fixed ground station only (`crates/murmur-linkemu/README.md:315`,
`station.rs`); `[class.mesh]` is a shorter-range profile from a fixed station, not a relay.

**Spec.**
- Links file: `[relay.<name>]` tables: `carrier` (a uid or a platform-class selector),
  `children` (uids or selector), `profile` (a link class for the child-to-carrier hop),
  `uplink = "carrier"` (the child's path to the station is its hop then the carrier's own
  link).
- A relayed path's delivered fraction is the product of the hop's and the carrier's current
  delivered fraction; latencies add; jitter combines; the carrier's bandwidth is shared by
  its active children (a cap in packets per second, children dropped by queue, not silently).
  The child never uses a direct station path while a relay is configured for it (a profile
  option `fallback = "none" | "direct"`; default `none`, the case the research describes).
- The carrier's position comes from the emulator's own view of the carrier's reports (the same
  position it already uses for the carrier's station path), updated each step. Terrain between
  child and carrier is judged as a path between two moving points: cache by cell pair,
  invalidated when either moves past a cell; start with line of sight over the DEM and range
  only if a per-step cost bound fails (the scale watch decides).
- The child's path dies when the carrier's does: stale carrier position, carrier silent or
  link down means the relayed path delivers 0 (the emulator logs `relay.down`, cause the
  carrier). It restarts as soon as the carrier's does.
- Stowed children use no radio path (they ride the carrier's own telemetry; M1).
- `/api/links[/{uid}]` and `/stats` name the relay (`via`) and the hop's state; the coverage
  predictor (`coverage.rs`) answers a relayed child as "depends on carrier: <uid>", with the
  carrier's own prediction, not a point answer. It does not predict a carrier that moves.
- Not in scope: relays that are not carriers (a dedicated comm node), multi-hop chains, mesh
  routing around a lost relay.

**Acceptance.** A child 40 km from the station on a `los` class (25 km max) delivers through
a carrier within 20 km of both; moving the carrier out of range of the station drops the child
at the same moment; the carrier's own link killed by a scripted link event kills the child's.
Existing runs (no `[relay]`) are byte-identical in the emulator's log and the headless golden.

### M4. What losing the relay does to the children

**Missing:** no "relay lost" evidence; children would sit silent forever.

**Spec.**
- A child whose relay is down is silent by the existing derivation (stale position). Rules 30
  stays as it is for the carrier.
- New evidence for **presumed lost** (rules 36): when the carrier is itself presumed or
  confirmed lost, every child whose only path was that relay is presumed lost at the same
  time (`node.presumed`, cause `relay_lost`), a flag that decides nothing. It is confirmed
  only by an operator with engagement authority as today, per vehicle or one confirmation
  naming the carrier (the confirmation lists the children it covers, shown in the review).
- Children's silent-region reach uses their own `lost_link` failsafe, which in a relayed fleet
  is the vehicle's own GCS-failsafe parameter, as now (RTL to its home, **which is the carrier's
  stowed position at launch: `home` of a launched child is the carrier's position at launch**,
  a vehicle fact). A child that returns finds no carrier: it is held at its last
  position by the stand-in's failsafe (new: the stand-in, not the bridge, so SITL is
  untouched), its battery counting down, until the carrier reports again or it expires.
- Revocation: any report from the carrier revokes the carrier's loss; each child's presumption
  clears when that child is heard (`node.presumption_cleared`).

**Acceptance.** Destroy a carrier (struck report): its children go silent, are presumed lost
within the presume window (cause `relay_lost`), one operator confirmation closes all, and the
log replays.

### M5. The child's clock

**Missing/unchecked:** stand-ins drain a battery to the catalog endurance
(`crates/murmur-standins/src/battery.rs`) but nothing says a one-way child's life is a
planning fact the operator sees or the engine reasons about.

**Spec.**
- Stage 0 (check before building): confirm a launched Switchblade really runs dry in
  `endurance_h` in a stand-in, and what the stand-in does at empty (lands or crashes; for a
  one-way child, spent without effect). Fix if it does not.
- Vehicle fact `remaining_s` for a one-way child (battery over cruise draw), shown in the
  console on the child and in the launch order's dry run ("a Switchblade launched now
  can loiter about 38 minutes").
- A child expired without effect is `expended_by_effect` false but gone: the new end is
  `expired` (a vehicle event; the platform is spent, as rules 15's `spent`, so a restart
  cannot bring it back). It is in the report's counts as wasted.
- Wave-off is the existing cease; re-commit a new nomination. No change to engagement
  rules.
- The dry run for a launch states the child's reach (range and `remaining_s`) from the
  catalog, never a clear day's only: the physical conditions where the carrier is.

### M6. The MV11 and the Sting (a munition kind that shoots drones)

**Missing:** no air-target weapon on a surface platform; no Sting.

**Spec.**
- Catalog: `[magura_mv11]` (surface, SATCOM, 2,200 kg payload class, endurance a week) and a
  loadout line `{ name = "Sting", kind = "missile", count = 18, min_range_m, max_range_m =
  37000, speed_mps [E], profile, guidance = "operator_video_eo", warhead = { class =
  "blast_fragmentation", mass_kg = 0.3 [E] }, targets = ["air"], effects = { small_drone = {...}
  } }`. Effects are [E] and marked; pick the CCA's AMRAAM `small_drone` row as a starting shape and
  cut `p_hit` to model a quadrotor interceptor.
- Range and ceiling, from the sources: 37 km and 7,000 m (Wild Hornets' claim, research 2); the
  MV11 sits at the surface, so a slant-range check the engine already does for missiles
  against an air track applies (rules 24 and 28's slant range).
- Rules 28's standoff does not apply (it is for ground and surface platforms firing at the
  surface); an air-target missile released from a surface platform is judged as an aircraft's
  is. Verify in `engage.rs` that a surface platform's missile against an air track is accepted
  (the `weapon` check chooses by `targets`); add the case if not.
- A salvo (rules 35) is the natural form for two or three Stings at one inbound.
- The keep-out the strike needs is the usual one; a Sting is not recovered if it misses (stated
  shortcut: the maker says it can be recovered; modelling that is a later change).
- Stated shortcut: a real Sting is piloted to the target; here the weapon's own guidance
  stands for the pilot.

### M7. Red carriers on the truth side

**Missing:** no red kind carries or launches anything (`crates/murmur-contacts`).

**Spec.**
- contacts catalog: a kind with `carries = [{ kind = "explosive_boat" | "oneway_drone", count,
  bay }]` and `launcher` figures (as M2). `[[order]]` verb `launch` with `count` and optional
  `target` (the child's attack order, given at launch). The node's fire control launches them in
  order at `interval_s`.
- Each child is a contact of its own kind from the launch on (it appears, with `parent =
  <carrier>`), takes the attack `[[order]]` as any node does, and flies by its kind. Until
  launched it is not a contact at all (no start_s trick).
- Relay dependency, per child kind: `needs_relay = true` (an FPV-like child): if its parent is
  destroyed or its link to it is out of range (`relay_range_m`), the child stops (its kind
  says how: `on_relay_lost = "stop" | "continue"`), default `stop` (research 5). An explosive
  boat on SATCOM continues.
- Truth message and `GET /api/sim/contacts`: each contact carries `parent` and `launched_t`.
  Sensors read nothing of it (the truth is not the picture).
- Sensing: the launch is a visible event. Under the physical model, a launching crane or
  pylon is a launch the cameras may see (`observe_launch`: a new class of "release", never a
  radar plot); a seen release is an ordinary track-level evidence item "launched from T-n",
  shown on the carrier's card and in the review (display only: no rules change, no
  hostile-act declaration from a release alone). Declaring the carrier is the person's call;
  the engine's rule declaration stays on an observed hostile act (the first strike), as
  today.
- The carrier's own emissions: ESM can hear a relaying red carrier (`emits`, a contacts-kind
  field); gives `get_tracks`' ESM class "relay" with a bearing. Optional, last.
- A red carrier is an ordinary contact: our tracker tracks it, AIS and kind as the catalog
  says. The Benghazi-shaped one is a merchant kind with `ais = "on"` and the carried
  `explosive_boat`s.

### M8. Console and agents

- A carrier's card shows its children: stowed (with each child's clock when launched),
  launched, lost; a Launch control opening the dry run. A child's card says "relayed through
  <carrier>" and the hop's state; a relay's down is an alert (`relay_down`, high).
- The map draws a stowed child inside its carrier (not a separate marker), a relayed link as a
  line child to carrier, the carrier's own link as before. deck.gl at the surface for the
  water (WEATHER.md notes).
- MCP: `get_fleet` and `get_vehicle` carry `carried_by`, `stowed`, `relay`, `remaining_s`;
  `preview_intent`/`propose_intent` take `launch`; an agent may propose a launch, never sign
  an engagement (unchanged). `get_inbox`'s review lists "launched from T-n" evidence.
- The dock needs no new drawer; the launch dry run is the nomination form's pattern.

### M9. Catalog, scenarios, evaluation

- Catalog entries (`sim/platforms.toml`, each figure sourced or `[E]`): `[mq9b_carrier]`
  (an `mq9b_armed` with `launcher = pylon` and `carries`), `[altius_600]` (scout, unarmed,
  4+ h, relayed), `[altius_600m]` (armed `self`, 160 km, 90 min, 4 kg [40]), the Switchblade
  as is, `[vessel_osv]` (Stirling Castle type: 96.8 m, crane `launcher`, stop below
  1 m/s, sea state 3 [E]), the Magura as is, REMUS as is, `[magura_mv11]`. Link classes:
  `relay_los` for Altius and Switchblade child-to-carrier hops, the acoustic hop for REMUS.
- Fleets: `sim/fleets/` entries for each carrier with its children `carried_by`.
- Situations: `sim/situations/<name>.toml` for each of the two scenarios, with a Situation
  panel narration, opening orders, the contacts file, and `[autoplay]` (a scripted op-2 and
  op-3 signing a nomination as every situation does). The air scenario first.
- Headless: a v3 world for each so eval can score them; not before the live path works.
- Scoring: nothing new in the first pass; the report counts launches, expired children,
  children lost with a relay, salvo rounds released.

## 5. Build order

| Stage | Scope | Rules change |
|---|---|---|
| 0 | Check child clock in stand-ins; confirm surface-launched missile at an air track passes `weapon`; add MV11 and Sting to the catalog; a Sting situation test beside hostile-act-air-to-air | none |
| 1 | M1 (stowed) and M7 first half (red carrier launches children as contacts, no relay) | none |
| 2 | M3 (link emulator relays) and the stand-in's held-at-last-position failsafe | none |
| 3 | M2, M4, M5 in the engine and replay (rules 36, `CARRIER_SINCE`, behind `RULES_NEWEST`) | rules 36, staged |
| 4 | M8 (console, MCP) | none |
| 5 | M9 (catalog entries, fleets, the air situation, then the red harbor one) | none |
| 6 | Last stage sets `RULES_VERSION` to 36, adds fixtures, re-takes digests; M7's relay dependency and ESM | rules 36 on |

Stage 1 and 2 can run in parallel in separate worktrees (different crates); stage 3 depends on
both. Each stage lands on main as one squashed commit with the checks that stage needs; a full
`make check` at landing only.

## 6. Risks and things to check first

- **The coverage predictor assumes a point answer** (`station.rs`, `docs/LINK-COVERAGE.md`): a
  relayed child has none. Scope: state "depends on carrier" and stop.
- **Per-step cost of two-moving-point terrain checks** at scale: watch with `scripts/measure.py`.
- **Headless golden and every digest**: M3 and M1 must change nothing for runs with no relay
  and no `carried_by` (a test that diffs the emulator log and the golden).
- **`murmur-headless` compiles bridge modules by path**: a new module or `api::App` field needs
  both (`cargo clippy --workspace`).
- **Replay**: every new logged event goes through `Engine::log_inputs` and the pictures path if
  it carries inputs (CLAUDE.md, rules on tracks hash); add tampers with each rule.
- **SITL carriers**: not supported in the first build (children follow stand-in state).
- **Sourced figures are thin**: Sting speed, warhead and effects; Altius range and endurance by
  variant; the vessel's crane and sea-state limit; every launch interval. All `[E]` and
  said so; the figures the research gives are in `docs/research/motherships.md`.
- **Naming**: the real Stirling Castle is a Royal Navy ship. Use "offshore support vessel" for
  the catalog entry and any red twin; never name a real hull in a red role.
