# Closing the console's gaps: research and plan

Written 2026-11-30. Display and instrumentation only: nothing here changes a decision of the
engine, the audit log's decisions or replay, except where a section says a new display event is
logged beside `operator.view`.

Scope: the question was how the console compares with single-pane-of-glass and control-plane
practice. The answer in short: its method (docs/CONSOLE-REQUIREMENTS.md) is stronger than most,
but almost nothing has been measured, and a handful of known gaps remain. This note ranks them and
says how to close each and how to tell it worked.

How this was checked. Repo claims below were read from the code on 2026-11-30 (`web/src`), not from
a live run; the console was not opened. Web sources were found by search; where a figure came from
a vendor paper or a snippet, it says so. "Inference" marks my reasoning.

## 1. What the research says, and how far to trust it

| Topic | What it supports | Strength | Source |
|---|---|---|---|
| Single pane of glass | Aggregation is only worth it if it is actionable; a pane that holds too much gets ignored; breadth costs depth, so keep one-click drill-down to the evidence | Practitioner opinion, no experiments | [BigPanda](https://bigpanda.io/blog/single-pane-or-single-pain-of-glass), [Medium SRE](https://medium.com/site-reliability-engineering-leadership/the-single-pain-of-glass-6e42930e966), [IBM](https://www.ibm.com/think/topics/single-pane-of-glass) |
| Quiet by default, colour for abnormal | Grey base, colour reserved for abnormal situations; a new palette alone is not a high performance HMI, the displays must be built around the operator's objectives | Standard (ISA-101) described by vendors; ABB's "five times earlier detection" is a vendor claim | [Honeywell/ASM white paper](https://process.honeywell.com/content/dam/process/en/documents/document-lists/doc_asm-consortium/white-papers/March%2031%202015%20-%20Operator%20Situation%20Awareness%20and%20Delivering%20ASM%20compliant%20High%20Performance%20HMIs%20Failure%20Modes%20and%20Success%20Factors.pdf), [ISA](https://blog.isa.org/the-high-performance-hmi) |
| Alarm rates | Targets: about 1 to 2 alarms per operator per 10 minutes on average, no more than 10 in any 10 minutes, flood (more than 10 in 10 minutes) under 1 to 5 % of the time, shelved or out-of-service alarms counted and bounded | Figures from vendor and training decks; check against ISA-18.2 / IEC 62682 before quoting | [Emerson](https://emerson.com/documents/automation/article-make-some-alarming-moves-deltav-en-57328.pdf), [IChemE](https://www.icheme.org/media/16019/icheme-alarm-management-practical-guide-06_05_2021.pdf) |
| Multi-vehicle supervision | One operator manages 4 to 5 vehicles directly and up to about 12 by exception; faster automated re-planning raised workload and lowered system performance; a moderate level of automation gave the best awareness | Experiments (Cummings and colleagues), read from abstracts | [Cummings and Mitchell](https://dspace.mit.edu/bitstream/1721.1/90289/1/CummingsMitchell_AST06.pdf), [HAL2008](https://dspace.mit.edu/bitstream/1721.1/46737/1/HAL2008_02.pdf) |
| Situation awareness design | Organise information around goals; requirements analysis, then design, then measure awareness | Book and papers (Endsley); the 50 principles are in the book, not read here | [Endsley and Jones](https://www.routledge.com/Designing-for-Situation-Awareness-An-Approach-to-User-Centered-Design-Third-Edition/Endsley-Jones/p/book/9781032482118) |
| Automation bias | Mixed. Requiring a written justification raised deliberation time but did not reduce deference to the AI; consequence framing did reduce over-reliance; deciding before seeing the AI's recommendation reduces it; confidence displays help only when well calibrated; accountability helps | Several small experiments, mostly clinical; no study of a C2 console | [AIES paper](https://ojs.aaai.org/index.php/AIES/article/download/43309/50869/47415), [Tatasciore et al.](https://link.springer.com/article/10.1186/s41235-024-00599-x), [CSET](https://cset.georgetown.edu/wp-content/uploads/CSET-AI-Safety-and-Automation-Bias.pdf) |
| Meaningful human control | Needs active design: layered control granularity and simple controls to retake control quickly; observability, predictability, directability | Position papers and frameworks | [arXiv 2512.04334](https://arxiv.org/pdf/2512.04334), [ESREL 2025](https://rpsonline.com.sg/proceedings/esrel-sra-e2025/pdf/ESREL-SRA-E2025-P8179.pdf) |
| Accessibility | Colour must not be the only cue (an icon, text, colour and border together); graphics need 3:1 contrast | W3C WCAG 2.2 | [Non-text contrast](https://w3.org/WAI/WCAG22/Understanding/non-text-contrast) |

Not found: anything on staleness or freshness indicators for control panes, on how a shelved-alarm
list should look, or on `aria-live` for operator consoles. Those items below rest on the existing
ISA and Endsley material in the repo and on inference.

## 2. Where Murmur stands (verified in the code)

Already done, so not in the plan:

- Requirements-driven cutdown with tiers and a ledger (docs/CONSOLE-REQUIREMENTS.md).
- One label budget by priority across map layers (`declutter.ts`; saturation R2).
- `operator.view` instrumentation: a card opened, closed or decided, and the tracks opened while it
  was selected (`operatorView.ts`, in the approval and engage cards).
- Reduced-motion rules in `index.css`, `blocking.css`, `tutorial.css`; focus-visible outlines on
  cards (`inbox.css`).
- Standing pointer to a step a person alone holds up (`WaitingStrip.tsx`, `blocking.ts`).
- "Show all N" folds in the Sitrep and group lists.

## 3. Gaps, ranked

Effort: S a day or two, M about a week, L more.

| # | Gap | Evidence | Current state | Fix | Effort |
|---|---|---|---|---|---|
| G1 | Nothing measured with people. The three layouts were compared by element counts and the owner's walkthrough; the timed tasks are "optional" | Endsley (measure awareness); every source above judges by operator performance | `docs/CONSOLE-REQUIREMENTS.md` and `logs/ui-sweep3/directions.md` name the tasks, no results | Section 4's protocol | M |
| G2 | No alarm or proposal rate numbers, and no list of muted items | ISA-18.2 KPIs; Cummings on re-planning rate | Snooze was removed; `muted-card` exists on inbox alerts; no rate is computed from the audit log anywhere I found | Compute per-10-minute rates from the log (alerts, AI proposals, items waiting), report peak and flood share per run; show a muted-items count with a way to list them | S for the numbers, S for the list |
| G3 | Edits lost on a drawer switch | PRODUCT principle 1 (understand what you approve), and a lost half-typed note is a slip waiting to happen | `ApprovalCard` keeps `note` in local `useState`; CLAUDE.md says a drawer switch unmounts it | Hold drafts in a small store keyed by intent id, cleared on decide; show "draft kept" on the card | S |
| G4 | The saturation note's unshipped items: counts of what is hidden or lowlit on the map (R3), flood summary on the inbox (R10), edge markers for off-screen exceptions (R9), raids (R7) | docs/research/saturation-display.md E3, E5, E8, E9 | Lists have "Show all"; I found no map-side hidden count, no edge markers, no raids (only `exceptions.ts` mentions them) | Hidden count first (S), inbox arrival summary (S), edge markers (M); raids stay an owner decision (their question 1) | S, S, M, L |
| G5 | Keyboard use is thin, against "expert-fast, from the keyboard" | PRODUCT users section | Only Escape, Enter, Ctrl+Enter, arrows in the menu; no way to move through "Needs you" or open a drawer by key | Minimal set: next and previous item in Needs you, open it, close, open each drawer, focus the map. Approve and reject are never single keys (they stay a focused button and a click, so a stray key cannot sign) | M |
| G6 | Accessibility is declared out of scope, yet the study is "novice-safe" and the dark theme's alerts lean on colour | WCAG use of colour and 3:1 contrast; ISA-101 | 145 `aria-label`s across about 250 `<button>`s; `role=status` on a few result lines; no live region announcing a new inbox item or alert | A small subset, not full conformance: live region for new items needing the person, a colour-only audit of alert states (icon or word beside every red or amber), 3:1 on alert borders and map symbols | M |
| G7 | Automation bias is the thing under test, but the console has one fixed way of presenting the AI's proposal | Automation bias studies above | AI proposals are labelled as the AI's; the card shows evidence and consequence | Do not change the default. Add the variants as study conditions, chosen at run start and logged: evidence first with the AI's proposal revealed after the person marks a view; consequence-first wording; confidence shown or hidden. Skip "type a justification" (null result) | M |
| G8 | Control granularity and quick retake are unchecked | Meaningful-human-control papers; Cummings' hierarchy | Group orders and a Sitrep exist; I did not verify a single "hold this group", "hold all" or "stop all" control within one click | Check first. If missing, add a hold-all and hold-group that go through the same engine checks (display and command design; an owner call) | S to check, M to build |
| G9 | Freshness is only partly consistent | ISA and Endsley (perceive: know how old a fact is); no direct source found | R19 covers the console not being live; 78 `stale` references exist, but I did not check that every list row and map symbol shows age the same way | Audit pass over vehicles, tracks, weapons and links: one rule for when age shows (quiet when fresh) and one wording | S |

Not recommended:

- A role-based view split. Murmur is one operator by design; the role-based advice from the
  single-pane literature applies to multi-team operations. The reviewer and signer roles already
  see the same picture on purpose.
- More panes or a second window. The single-pane critiques (overload, lost depth) argue for fewer
  surfaces and better drill-down, which the cutdown already followed.
- A "justification required" step on approvals as an automation bias remedy: the one experiment I
  found showed no effect on deference.
- Treating the vendor claims (five times earlier detection) as targets.

## 4. Measurement protocol (G1, and the check for every other gap)

Run it before changing anything (baseline), after each phase, and at the end. Compare the decisions
layout against one alternative (rail or cockpit) on the same situations, with the same seeds
(`hostile-act-engagement`, `group-command`, `harbor-watch`, and the tutorial as a regression).

| Measure | How | Notes |
|---|---|---|
| Time to say "what needs you right now" and "what is wrong with HUNTER 1" | A timed probe at fixed beats | Participant answers aloud; screen recorded |
| Situation awareness | Freeze the screen at set beats and ask what is where and what comes next (SAGAT style) | Needs a pause hook; the scripted beats exist |
| Notice, confirm and decide times | `operator.view` events and the audit log | Existing instrumentation; matches the saturation note's section 4 |
| Missed and wrong | Items unresolved or expired; revoked correct declarations | Audit log |
| Alarm and proposal load | Per 10 minutes: alerts, AI proposals, items waiting; peak; share of time over 10 (G2) | New script over the log |
| Workload | NASA-TLX after each run | Questionnaire |
| Clutter | Screenshot measures at fixed beats | Saturation note, section 4 |

Rules: a dev run is never evidence about people (CLAUDE.md), so a real comparison uses a credentials
or study run. The owner's own runs are a smoke test. State the pass criteria before measuring, as
the saturation note did: no slower to notice or confirm, no more missed items, no decision on
something hidden at the time, and the small situations unchanged.

## 5. Phases

0. **Baseline (about a week).** G1 protocol on the current build; G2's rate script; G8's one-click
   check; G9's audit. Output: a numbers table to beat. No UI change.
1. **Cheap fixes that remove slips (about a week).** G3 drafts kept; G4 hidden count and inbox
   arrival summary; G2's muted-items list.
2. **Reach and access (about two weeks).** G5 keyboard set; G6 live region, colour-only audit,
   contrast; G4 edge markers.
3. **Study arms (about a week, after owner OK).** G7 variants, each logged in `run.started` so
   replay and scoring know the condition.
4. **Re-measure** with section 4 and write the result into METRICS.md with its caveats. A gap
   closes only when its measure moves or the audit comes back clean.

Raids (G4) and any hold-all control (G8) wait for the owner.

## 6. Questions for the owner

1. Accessibility: accept the small subset in G6 (live region, no colour-only alerts, contrast on
   alerts) while full WCAG conformance stays out of scope?
2. Automation bias variants (G7): may they be run as logged study conditions, with the current
   presentation staying the default?
3. Does a hold-all or hold-group control belong in scope, or is that command design reserved for
   you (it routes through the engine's checks either way)?
4. Raids and display-side grouping of hostile and unknown tracks: still your call (the saturation
   note's question 1).
5. Who are the first participants for the baseline: you alone, or a few people cold? The novice-safe
   goal needs at least a few who have not seen it.
