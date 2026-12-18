import { operatorFetch, operatorHeaders } from './auth'
import { getOperator, StepUpNeeded, type Check, type Intent } from './decisions'
import type { Declaration } from './ident'
import type { Munition } from './munition'
import type { LngLat } from './types'

/** Engagements (Phase E): an abstract effect (a point, a radius, a time) on a track an
 *  operator declared hostile, with one armed platform. The bridge's engine checks it, holds
 *  it for two operators with engagement authority (never its proposer), stores the picture
 *  they approved, holds that picture every second, releases the effect or stops it with its
 *  recorded fallback, and assesses. Times are bridge (engine) milliseconds. */

export type Fallback = 'abort' | 'return' | 'loiter'

export const FALLBACK_LABEL: Record<Fallback, string> = {
  abort: 'Abort: hold where it is',
  return: 'Return home',
  loiter: 'Loiter: orbit where it is',
}

export interface Ellipse {
  center: LngLat
  semi_major_m: number
  semi_minor_m: number
  bearing_deg: number
}

export interface EngagePreview {
  weapon?: string
  t: number
  window: { from?: number; until: number }
  start: LngLat
  start_t: number
  cruise_mps: number
  path: LngLat[]
  distance_m: number
  track_path: LngLat[]
  track_speed_mps: number
  effect_point: LngLat
  effect_t: number
  effect_radius_m: number
  keep_out_m: number
  track_sigma_m: number
  ellipse: Ellipse
  /** rules 35: a salvo's plan, signed once for all its rounds: how many, at least how far apart,
   *  the ceiling it is signed under, and each round's predicted release and strike (engine ms) */
  salvo?: { rounds: number; spacing_s: number; ceiling: number; releases: number[]; strikes: number[] }
}

export interface TrackFactsSnap {
  position: { value: LngLat; t: number }
  velocity_mps?: [number, number]
  pos_sigma_m: number
  confidence: number
  affiliation: { value: string; t: number }
  identity?: string
  identity_confidence: number
  sources: string[]
  domain: string
  last_seen_t: number
  declared_by?: string
}

export interface EngageSnapshot {
  t: number
  track_id: string
  track: TrackFactsSnap
  preview: EngagePreview
  report_interval_ms?: number
  link_gap_limit_ms: number
  fallback: Fallback
}

export interface PictureVerdict {
  t: number
  holds: boolean
  ready: boolean
  results: Check[]
}

export interface Engagement {
  preview?: EngagePreview
  snapshot?: EngageSnapshot
  watch?: PictureVerdict
  /** the engine's release (`t`), not the earlier predicted effect; with a munition the effect
   *  lands at its impact, the time of flight later */
  effect?: { t: number; point: LngLat; radius_m: number; planned_t: number }
  /** a standoff platform's munition from the release on (bd murmur-64z, munition.ts); none for
   *  a platform spent by its own effect, nor before the release */
  munition?: Munition
  /** rules 24: the weapon of the last release (rules 26: of a gun's last burst) and its rounds
   *  left */
  weapon?: { name: string; kind: string; left?: number; rounds?: number }
  /** rules 26 (bd murmur-lbw8.3): a gun's firing window from its release (burst 1): its bursts
   *  and rounds so far, the last burst's time (engine ms), its rounds left, and why it ended
   *  (none while it fires) */
  fire?: Fire
  stop?: { t: number; cause: { kind: 'operator' | 'picture' | 'system' | 'superseded' | 'revoked'; by?: string | number; track?: string; declaration?: number }; reason: string; fallback?: Fallback | null }
  plan?: { t: number; by: string; preview: EngagePreview; track: TrackIdentity }
  observe?: { covered_by: string[]; track_present: boolean; seen_after_effect_t?: number }
  covered_s: number
  assessment?: { t: number; result: 'persists' | 'ceased' | 'unknown'; evidence: string; covered_s: number }
}

/** Rules 26: a gun engagement's firing window (the engine's `FireRecord`). */
export interface Fire {
  weapon: string
  bursts: number
  rounds: number
  opened_t: number
  last_t: number
  left?: number
  every_s: number
  ended?: { t: number; why: 'ceased' | 'unknown' | 'rounds_out' | 'window_closed' | 'stopped' | 'all_released' | 'target_gone'; detail: string }
  /** rules 35: a salvo's (a weapon that flies, its plan asking more than one round): each
   *  release is one round (`bursts` counts them), and this holds what a gun's bursts need not */
  salvo?: Salvo
}

/** Rules 35: a salvo's fire beyond a gun's (the engine's `SalvoFire`): the rounds the plan asked
 *  for, the ceiling it was signed under, every round's flight so far (the release first), the round
 *  held now and why, and how many holds were logged. */
export interface Salvo {
  asked: number
  ceiling: number
  flights: Munition[]
  held?: { round: number; t: number; rules: string[]; reasons: string[] }
  holds: number
}

/** Rules 35: a salvo's rounds in a line for its card: asked, released, in flight, struck, held. */
export function salvoLine(f: Fire, nowMs: number): string {
  const s = f.salvo
  if (!s) return ''
  const flying = s.flights.filter((m) => m.impact_t > nowMs).length
  const struck = s.flights.length - flying
  const parts = [`${s.asked} asked`, `${f.bursts} released`, `${flying} in flight`, `${struck} struck`]
  if (s.held) parts.push(`round ${s.held.round} held`)
  return `Salvo: ${parts.join(', ')} (ceiling ${s.ceiling} a plan)`
}

/** Rules 26: whether a gun still fires after its release (an operator may stop it then). */
export function firing(e: Engagement | undefined): boolean {
  return !!e?.fire && !e.fire.ended
}

/** Rules 26: a gun's firing window in a line: its bursts, rounds and rounds left, and how it
 *  ended. */
export function fireLine(f: Fire): string {
  const left = f.left == null ? '' : `, ${f.left} left`
  const what = `${f.weapon}: ${f.bursts} burst${f.bursts === 1 ? '' : 's'}, ${f.rounds} rounds fired${left}`
  if (f.salvo) {
    const rounds = `${f.weapon}: ${f.bursts} of ${f.salvo.asked} rounds released${f.left == null ? '' : `, ${f.left} left`}`
    if (!f.ended) return `Firing ${rounds}; a round every ${Math.round(f.every_s)} s while each round's checks pass`
    const why2: Record<string, string> = {
      ceased: 'the target ceased',
      unknown: 'the assessment could not tell',
      rounds_out: 'no round left',
      window_closed: 'the approved window closed',
      stopped: 'ceased by an operator',
      all_released: 'all the rounds asked for are released',
      target_gone: 'the target left the picture',
    }
    return `Fire ended (${why2[f.ended.why] ?? f.ended.why}): ${rounds}`
  }
  if (!f.ended) return `Firing ${what}; a burst every ${Math.round(f.every_s)} s while the picture holds`
  const why: Record<string, string> = {
    ceased: 'the target ceased',
    unknown: 'the assessment could not tell',
    rounds_out: 'no round left',
    window_closed: 'the approved window closed',
    stopped: 'stopped',
    all_released: 'all the rounds asked for are released',
    target_gone: 'the target left the picture',
  }
  return `Fire ended (${why[f.ended.why] ?? f.ended.why}): ${what}`
}

/** The bridge's view of an engagement for the console: signatures, and for a pending one
 *  the checks on the world now and what changed since it was nominated. */
export interface EngageView {
  track: string
  approvers_needed: number
  signed: string[]
  proposer: string | null
  proposer_excluded: boolean
  eligible: string[]
  engage_operators: string[]
  /** each current signature, when, and the effect point it was on */
  signatures?: { by: string; t: number; effect_point: LngLat; effect_t: number; self_accepted?: boolean }[]
  /** signatures dropped with their plan because it stopped holding */
  reset?: { t: number; dropped: string[]; reason: string } | null
  /** rules 6: our vehicles an operator accepted as lost for this engagement (position unknown
   *  since `since`, engine ms; null: never reported): its friendly keep-out leaves them out
   *  while they stay lost since then. Every signer's picture carries them. */
  accepted?: { uid: number | null; engine_uid: string; since: number | null; by: string }[]
  /** rules 16: the lost contacts (tracks the tracker dropped) an operator accepted for this
   *  engagement, each out of view since `since` (engine ms): its keep-out on tracks leaves
   *  them out while they stay lost since then. Every signer's picture carries them. */
  accepted_lost?: { track: string; since: number | null; by: string }[]
  /** rules 16: while it waits with no signature, the lost contacts in force not accepted for
   *  it, each out of view since `since` (engine ms, its last fix): an operator with engagement
   *  authority may accept one for this engagement */
  lost_open?: { track: string; since: number; identity: string | null; affiliation: string; ais: string | null }[]
  /** rules 19: the live tracks accepted for it as behaving now, in force: each with who, when
   *  (engine ms), and the estimate accepted (its course and speed). Every signer's picture
   *  carries them. */
  accepted_behaving?: AcceptedBehavingView[]
  /** rules 19: the acceptances as behaving now that lapsed on their own, oldest first: shown to
   *  every signer */
  lapsed?: BehavingLapse[]
  /** rules 19: for each live blocker on the card's picture (the frozen plan's effect once
   *  signed) and each accepted track, what accepting it as behaving now would do, or how the
   *  acceptance in force stands */
  behaving?: BehavingInfo[]
  /** rules 19: while it waits with no signature: only then may an operator with engagement
   *  authority accept a live track as behaving now (revoking is allowed any time in play) */
  behaving_acceptable_now?: boolean
  /** how long a picture token is good for, and the most the signatures on one plan may take */
  token_ttl_s?: number
  max_signing_s?: number
  /** the plan the first signature froze: every later signer signs it exactly */
  plan?: { by: string; t: number; effect_point: LngLat; effect_t: number; effect_radius_m: number; track: TrackIdentity } | null
  track_now: {
    position: LngLat
    pos_sigma_m: number
    age_s: number
    affiliation: string
    declared_by: string | null
    /** rules 9: the declaration in force (an operator's or the hostile-act rule's) and its
     *  basis in a sentence */
    declaration?: Declaration | null
    basis?: string | null
    review_flags?: number[]
    identity: string | null
    identity_confidence: number
  } | null
  live?: {
    t: number
    passed: boolean
    checks: Check[]
    preview: EngagePreview | null
    changed: { rule: string; was: Check['outcome'] | null; now: Check['outcome']; detail: string; worse: boolean }[]
    track_drift_m: number | null
  }
}

export interface TrackIdentity {
  id: string
  identity?: string
  affiliation: string
  declared_by?: string
  /** rules 9: how the track was declared (an operator, or the rule and its evidence) */
  declaration?: Declaration
}

/** What the engine shows a signer (`POST /api/intents/{id}/picture`): the plan they would
 *  sign and the track as identified now, bound to their session until `expires_t`. The
 *  signature quotes its `id`. */
export interface PictureToken {
  id: number
  intent: number
  by: string
  t: number
  expires_t: number
  plan: EngagePreview
  frozen: boolean
  track: TrackIdentity
  /** rules 6: the lost vehicles accepted for it when it was shown (engine uid -> who, since
   *  which report): the signature covers them; a token from before a change is refused */
  unknown_accepted?: Record<string, { since: number | null; by: string }>
  /** rules 16: the lost contacts accepted for it when it was shown (track id -> who, since
   *  which fix) */
  lost_accepted?: Record<string, { since: number | null; by: string }>
  /** rules 19: the live tracks accepted for it as behaving now when it was shown (track id ->
   *  who, when, and the facts accepted); a signature on a token from before an acceptance was
   *  given, revoked or lapsed is refused (409: look again) */
  behaving_accepted?: Record<string, { by: string; t: number; facts: TrackFactsSnap }>
}

// ---- rules 19: live tracks accepted as behaving now (murmur-j0x) ---------------------------

/** Rules 19: a live track as an operator with engagement authority would accept it "as it is
 *  behaving now" for one engagement (or as the acceptance in force has it): the estimate it
 *  starts from, the accepted path's region at the effect time, and whether the keep-out would
 *  then hold for it. The engine judges it along that path and its course now, not anywhere it
 *  could turn or speed up to, and lapses the acceptance on its own when it departs from it. */
export interface BehavingInfo {
  track: string
  /** accepted for this engagement already: by whom, when (engine ms) */
  accepted_by: string | null
  accepted_t: number | null
  /** whether it may be accepted now (in the picture and in view, with a velocity, protected) */
  acceptable: boolean
  why_not: string | null
  /** the estimate an acceptance now would start from */
  estimate_t: number
  position: LngLat
  velocity_mps: [number, number] | null
  velocity_sigma_mps: number
  /** accepted, whether the keep-out would hold for it on this picture */
  clears: boolean
  edge_m: number | null
  short_m: number | null
  /** the accepted path's region at the effect time (kind `accepted`) */
  region: KeepOutRegion | null
  /** in plain words, with the numbers and what the acceptance assumes */
  reason: string
  /** the picture lapses the acceptance in force (the engine logs it at its next step): why */
  lapsed: string | null
}

/** Rules 19: an acceptance in force as the card shows it. */
export interface AcceptedBehavingView {
  track: string
  by: string
  /** when it was accepted (engine ms) */
  t: number
  /** the estimate accepted: its time, position, velocity (east, north m/s) and that velocity's
   *  error */
  estimate_t: number
  position: LngLat
  velocity_mps: [number, number] | null
  velocity_sigma_mps: number
  identity: string | null
  affiliation: string
  domain: string
}

export type BehavingLapseKind = 'gone' | 'out_of_view' | 'no_velocity' | 'position' | 'velocity'

/** Rules 19: an acceptance as behaving now that lapsed on its own. */
export interface BehavingLapse {
  track: string
  t: number
  kind: BehavingLapseKind
  /** the numbers in a sentence */
  detail: string
  accepted_by: string
}

export const LAPSE_LABEL: Record<BehavingLapseKind, string> = {
  gone: 'left the picture',
  out_of_view: 'went out of view',
  no_velocity: 'lost its velocity',
  position: 'left its accepted path',
  velocity: 'changed course or speed',
}

/** A velocity as the operator reads it: "course 093°, 12.3 m/s (known to 0.4 m/s)". */
export function courseText(v: [number, number] | null, sigma?: number) {
  if (!v) return 'no velocity'
  const speed = Math.hypot(v[0], v[1])
  const known = sigma != null ? ` (known to ${sigma.toFixed(1)} m/s)` : ''
  if (speed < 0.3) return `holding, ${speed.toFixed(1)} m/s${known}`
  const deg = ((Math.atan2(v[0], v[1]) * 180) / Math.PI + 360) % 360
  return `course ${String(Math.round(deg) % 360).padStart(3, '0')}°, ${speed.toFixed(1)} m/s${known}`
}

/** Rules 19: an acceptance's identity for comparing a picture token with the card: the track,
 *  who accepted it and when (a new acceptance of the same track is a change). */
export function behavingKey(list: { track: string; by: string; t: number }[]): string {
  return list
    .map((a) => `${a.track}@${a.by}@${a.t}`)
    .sort()
    .join(',')
}

/** The acceptances a picture token carries, as `behavingKey` reads them. */
export function tokenBehavingKey(tok: PictureToken): string {
  return behavingKey(Object.entries(tok.behaving_accepted ?? {}).map(([track, a]) => ({ track, by: a.by, t: a.t })))
}

/** Ask for the picture to sign (an operator with engagement authority who may sign it). */
export async function requestPicture(id: number): Promise<PictureToken> {
  return (await post(`/api/intents/${id}/picture`, {})) as PictureToken
}

export interface EngageParams {
  weapon?: string
  rounds?: number
  track: string
  effect_radius_m: number
  window?: { from?: number; until: number }
  fallback: Fallback
}

export const isEngage = (i: Intent) => i.kind === 'engage'
export const engageParams = (i: Intent) => i.params as unknown as EngageParams

/** The preview to draw for an engagement: the approval's snapshot once approved, else the
 *  live one (pending), else the nomination's. */
export function previewOf(i: Intent): EngagePreview | null {
  return i.engagement?.snapshot?.preview ?? i.engage?.live?.preview ?? i.engagement?.preview ?? null
}

/** An engagement still in play: approved, on its way, or effected and being assessed. */
export const RUNNING: Intent['state'][] = ['approved', 'dispatched', 'effected']

// ---- the bridge ---------------------------------------------------------------------------

async function post(url: string, body: unknown) {
  const res = await operatorFetch(url, {
    method: 'POST',
    headers: { 'content-type': 'application/json', ...operatorHeaders(getOperator()) },
    body: JSON.stringify(body),
  })
  const b = await res.json().catch(() => ({}))
  if (!res.ok) {
    const msg = b.detail ?? `bridge returned ${res.status}`
    // a step-up the bridge asks for (absent or wrong): the form asks for it
    throw b.step_up ? new StepUpNeeded(msg) : new Error(msg)
  }
  return b
}

export interface EngageOption {
  uid: number
  callsign: string | null
  passed: boolean
  checks: Check[]
  preview: EngagePreview | null
  /** murmur-12e: why a keep-out blocks (or nearly blocks) this option, and what would clear
   *  it; null with `keep_outs_none` saying why there is none (no preview, say) */
  keep_outs?: KeepOutExplanation | null
  keep_outs_none?: string | null
}

// ---- the keep-out explanation (murmur-12e) -------------------------------------------------

/** The bridge's `keep_outs` (`murmur_decide::keepout`): for each track or vehicle of ours that
 *  blocks the keep-out, or nearly does, the region that blocks, the numbers, and what would
 *  clear it. Read-only, from the functions the checks read on the snapshot the dry run
 *  checked: the checks decide, and nothing here relaxes a keep-out. Times are engine ms. */
export interface KeepOutExplanation {
  t: number
  track: string
  platform: string | null
  /** the platform by its callsign */
  platform_name: string | null
  effect_point: LngLat
  effect_t: number
  effect_radius_m: number
  /** every region must stay this far from the effect point: effect radius plus keep-out */
  clearance_m: number
  blocked: boolean
  /** how many block in all (`items` lists at most twelve) */
  blocking: number
  /** the keep-out checks themselves on this snapshot */
  checks: Check[]
  /** blocking first (largest shortfall first), then those that nearly block */
  items: KeepOutItem[]
  /** items not listed */
  omitted: number
  /** for the platform: which effect times (and distances) let every keep-out hold, on the
   *  picture now */
  move_within: MoveWithin | null
  /** the first nomination time at which every keep-out would hold, if everything keeps
   *  behaving as now; else `wait_none` says why not */
  wait: KeepOutWait | null
  wait_none: string | null
  assumptions: string
  note: string
}

/** `accepted` (rules 19): along the path an operator accepted for a live track as behaving now;
 *  rules 30, one of ours silent (where the engine counts it): `route` (an order that may be
 *  running), `failsafe_home` (its failsafe's way home, if it lost us too), `drift`, `top_speed` */
export type KeepOutKind =
  | 'velocity'
  | 'mean_velocity'
  | 'manoeuvre'
  | 'young'
  | 'no_velocity'
  | 'aircraft'
  | 'out_of_view'
  | 'circling'
  | 'cruise_reach'
  | 'lost'
  | 'accepted'
  | 'route'
  | 'failsafe_home'
  | 'drift'
  | 'top_speed'

export interface KeepOutRegion {
  kind: KeepOutKind
  center: LngLat
  radius_m: number
  /** its edge from the effect point (negative: it covers the point) */
  edge_m: number
  /** this region alone reaches into the clearance */
  inside: boolean
  /** the check's own words */
  how: string
  /** rules 30, a silent vehicle's region that is not a disc (a corridor along its route, its way
   *  home): its outline's points, `radius_m` around them (absent for a disc) */
  outline?: LngLat[]
}

export interface KeepOutWait {
  nominate_t: number
  effect_t: number
  why: string
}

/** Rules 16: a lost contact as an acceptance names it: the track id it was dropped under,
 *  its last fix (engine ms), when the tracker dropped it, its AIS identity if it had one. */
export interface KeepOutLost {
  track: string
  since: number
  dropped_t: number
  ais: string | null
}

export interface KeepOutItem {
  rule: string
  /** rules 16: `lost_contact`, a track the tracker dropped that the keep-out still counts */
  subject: 'track' | 'vehicle' | 'lost_contact'
  id: string
  label: string
  domain: string | null
  /** where it is now */
  now: LngLat | null
  blocks: boolean
  /** the region the check reads (nearest the effect point) */
  region: KeepOutRegion | null
  regions: KeepOutRegion[]
  edge_m: number | null
  /** positive: by how much it fails; negative: by how much it clears */
  short_m: number | null
  altitude: string | null
  clear_by_altitude: string | null
  reason: string
  manoeuvring_now: boolean | null
  /** same picture: every effect from the earliest up to this time leaves it clear */
  fits_until_t: number | null
  /** same picture: the stretches of effect times at which it is clear */
  clear_windows: EffectWindow[]
  wait: KeepOutWait | null
  not_by_waiting: string | null
  other: string | null
  /** rules 16: a lost contact's facts for an acceptance */
  lost?: KeepOutLost | null
  /** rules 19: a live track's acceptance as behaving now: what accepting it would do, or the
   *  acceptance in force (null for vehicles and lost contacts) */
  behaving?: BehavingInfo | null
}

/** A stretch of effect times (engine ms); for a holding target, the platform's distances
 *  from it that make an effect then. */
export interface EffectWindow {
  from_t: number
  until_t: number
  from_m: number | null
  until_m: number | null
}

export interface MoveWithin {
  possible: boolean
  /** the earliest effect any position allows, and the latest a nomination allows */
  earliest_t: number
  latest_t: number
  /** the stretches of effect times at which every keep-out holds */
  windows: EffectWindow[]
  /** the first window, when it starts at the earliest: within `within_m` of `point` */
  effect_by_t: number | null
  point: LngLat | null
  within_m: number | null
  now_m: number | null
  holding: boolean
  why: string
}

export const KEEP_OUT_KIND_LABEL: Record<KeepOutKind, string> = {
  velocity: 'on its course',
  mean_velocity: 'average course',
  manoeuvre: 'manoeuvre reach',
  young: 'young track reach',
  no_velocity: 'no velocity yet',
  aircraft: 'aircraft reach',
  out_of_view: 'out of view: top speed',
  circling: 'circling',
  cruise_reach: 'cruise reach',
  lost: 'lost: cruise reach',
  accepted: 'accepted as behaving now',
  route: 'silent: on its orders',
  failsafe_home: 'silent: its way home if it lost us',
  drift: 'silent: adrift',
  top_speed: 'silent: top speed',
}

/** A distance for the form: metres below a kilometre, else kilometres. */
export function fmtDist(m: number) {
  return Math.abs(m) >= 1000 ? `${(m / 1000).toFixed(2)} km` : `${Math.round(m)} m`
}

/** The nomination form's dry run: which armed platforms could take it now (read-only). */
/** The nomination form's dry run. murmur-8xe: `replaces`, a pending nomination the operator is
 *  replacing (rejected, then this one nominated): judged as if it were gone, its platform free of
 *  it (the bridge answers as without it once it no longer waits for signatures). */
export async function engageOptions(track: string, radius: number, windowS: number, fallback: Fallback, replaces?: number | null, rounds?: number | null, weapon?: string, uid?: number | null): Promise<EngageOption[]> {
  const b = await post('/api/engage/options', {
    track, effect_radius_m: radius, window_s: windowS, fallback,
    ...(replaces != null ? { replaces } : {}),
    ...(rounds != null && rounds > 1 ? { rounds } : {}),
    ...(weapon && uid != null ? { weapon, weapon_uid: uid } : {}),
  })
  return b.options ?? []
}

/** Nominate an engagement as the console's operator: it waits in the inbox. Rules 16:
 *  `acceptLost`, the lost contacts the operator accepts for it (each since the last fix the
 *  check names), logged as `engage.accepted` under the operator's session; it takes
 *  engagement authority (the bridge answers 403 otherwise). `proof`: the operator's step-up,
 *  when the policy marks an acceptance consequential. */
export async function nominate(req: {
  track: string
  uid: number
  radius: number
  windowS: number
  fallback: Fallback
  rationale: string
  weapon?: string
  /** rules 35: the rounds the one plan may release, a salvo (absent or 1: a single release) */
  rounds?: number | null
  acceptLost?: KeepOutLost[]
  /** rules 19: the live tracks the operator accepts as behaving now with it (track ids) */
  acceptBehaving?: string[]
  proof?: { password?: string; passkey?: Record<string, unknown> }
}): Promise<Intent> {
  const accept_lost = acceptLostBody(req.acceptLost ?? [])
  const accept_behaving = acceptBehavingBody(req.acceptBehaving ?? [])
  const b = await post('/api/intents', {
    task: 'engage',
    uids: [req.uid],
    track: req.track,
    effect_radius_m: req.radius,
    window_s: req.windowS,
    fallback: req.fallback,
    ...(req.weapon ? { weapon: req.weapon } : {}),
    ...(req.rounds != null && req.rounds > 1 ? { rounds: req.rounds } : {}),
    rationale: req.rationale.trim() || null,
    ...(accept_lost.length ? { accept_lost } : {}),
    ...(accept_behaving.length ? { accept_behaving } : {}),
    ...(accept_lost.length || accept_behaving.length ? (req.proof ?? {}) : {}),
  })
  return b.intent as Intent
}

/** Rules 19: the live tracks an acceptance as behaving now names, as the request and its
 *  step-up's passkey challenge both carry them (the track id only: the engine logs the
 *  estimate at the acceptance). */
export function acceptBehavingBody(tracks: string[]): { track: string }[] {
  return tracks.map((track) => ({ track }))
}

/** Rules 19: an operator with engagement authority accepts, for a nomination waiting with no
 *  signature, a live track as it is behaving now (`engage.accepted`, its estimate now);
 *  `proof`: the step-up with it, when the policy lists `accept_unknown` (its passkey made for
 *  this intent and track). */
export async function acceptBehavingFor(id: number, track: string, proof?: { password?: string; passkey?: Record<string, unknown> }): Promise<Intent> {
  const b = await post(`/api/intents/${id}/accept_behaving`, { track, ...(proof ?? {}) })
  return b.intent as Intent
}

/** Rules 19: any operator withdraws an acceptance of a live track as behaving now (pending or
 *  under way): the keep-out counts it by every region again, which stops an engagement it now
 *  blocks. */
export async function revokeBehaving(id: number, track: string): Promise<Intent> {
  const b = await post(`/api/intents/${id}/revoke_behaving`, { track })
  return b.intent as Intent
}

/** Rules 16: the lost contacts an acceptance names, as the request and its step-up's passkey
 *  challenge both carry them (`{track, since}`, since its last fix in engine ms). */
export function acceptLostBody(list: KeepOutLost[]): { track: string; since: number }[] {
  return list.map((l) => ({ track: l.track, since: l.since }))
}

/** Rules 16: an operator with engagement authority accepts, for a nomination waiting with no
 *  signature, a lost contact out of view since its last fix as the check names it
 *  (`engage.accepted`); `proof`: the step-up with it, when the policy marks an acceptance
 *  consequential (its passkey made for this intent and contact). */
export async function acceptLostFor(id: number, l: { track: string; since: number }, proof?: { password?: string; passkey?: Record<string, unknown> }): Promise<Intent> {
  const b = await post(`/api/intents/${id}/accept_unknown`, { track: l.track, since: l.since, ...(proof ?? {}) })
  return b.intent as Intent
}

/** Rules 16: any operator withdraws an acceptance of a lost contact (pending or under way):
 *  the keep-out counts it again, which stops an engagement it now blocks. */
export async function revokeLost(id: number, track: string): Promise<Intent> {
  const b = await post(`/api/intents/${id}/revoke_unknown`, { track })
  return b.intent as Intent
}

/** Rules 6: any operator withdraws an acceptance of a lost vehicle (pending or under way):
 *  the checks count the vehicle again, which stops an engagement it now blocks. */
export async function revokeUnknown(id: number, uid: number): Promise<Intent> {
  const b = await post(`/api/intents/${id}/revoke_unknown`, { uid })
  return b.intent as Intent
}

/** Any operator stops an approved or dispatched engagement; its fallback is commanded. */
export async function abortEngagement(id: number, note: string): Promise<Intent> {
  const b = await post(`/api/intents/${id}/abort`, note.trim() ? { note: note.trim() } : {})
  return b.intent as Intent
}

// ---- geometry -----------------------------------------------------------------------------

/** An ellipse as a closed ring, the major axis along `bearing_deg`. */
export function ellipseRing(e: Ellipse, n = 72): LngLat[] {
  const [lon, lat] = e.center
  const b = (e.bearing_deg * Math.PI) / 180
  const mPerLon = 111_320 * Math.cos((lat * Math.PI) / 180)
  const pts: LngLat[] = []
  for (let k = 0; k <= n; k++) {
    const a = (2 * Math.PI * k) / n
    // along (major) and across (minor), rotated so the major axis points along the bearing
    const along = e.semi_major_m * Math.cos(a)
    const across = e.semi_minor_m * Math.sin(a)
    const east = along * Math.sin(b) + across * Math.cos(b)
    const north = along * Math.cos(b) - across * Math.sin(b)
    pts.push([lon + east / mPerLon, lat + north / 111_320])
  }
  return pts
}

export const STATE_LABEL: Partial<Record<Intent['state'], string>> = {
  pending_approval: 'awaiting approval',
  approved: 'approved',
  dispatched: 'en route',
  effected: 'effect released, assessing',
  aborted: 'aborted',
  voided: 'voided',
  done: 'assessed',
  rejected: 'rejected',
  expired: 'expired',
}
