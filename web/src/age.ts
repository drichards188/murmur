// One wording for "how long": the age of a report, how long a vehicle has been silent, how long a
// contact has gone unseen, the time left to decide. Every list, card and map label that says it
// goes through here, so "47 s" never reads "47s" in one place and "0m47s" in another
// (docs/research/console-gaps-plan.md, G9). Run `node src/age.check.ts`.

/** "47 s", "4 min", "2 h 05 min": seconds to 90, whole minutes to two hours, then hours and minutes. */
export function ageWords(s: number): string {
  const n = Math.max(0, Math.round(s))
  if (n < 90) return `${n} s`
  const m = Math.floor(n / 60)
  return m < 120 ? `${m} min` : `${Math.floor(m / 60)} h ${String(m % 60).padStart(2, '0')} min`
}

/** The age of a fact stamped `atS` (epoch seconds) at `nowS`. */
export function ageSince(atS: number, nowS: number): string {
  return ageWords(nowS - atS)
}
