// Checks for age.ts: node web/src/age.check.ts (prints "age: ok").
import assert from 'node:assert/strict'
import { ageSince, ageWords } from './age.ts'
import { readFileSync } from 'node:fs'
import { fmtDuration as linkDuration } from './linkEmu.ts'
import { spanWords } from './mapWords.ts'
import { agoWords } from './blocking.ts'
import { ago } from './tasking.ts'

assert.equal(ageWords(0), '0 s')
assert.equal(ageWords(-3), '0 s', 'never negative')
assert.equal(ageWords(47.4), '47 s')
assert.equal(ageWords(89), '89 s')
assert.equal(ageWords(90), '1 min')
assert.equal(ageWords(240), '4 min')
assert.equal(ageWords(7199), '119 min')
assert.equal(ageWords(7200), '2 h 00 min')
assert.equal(ageWords(7500), '2 h 05 min')
assert.equal(ageSince(100, 147), '47 s')

// every surface that says an age says it the same way
for (const s of [0, 12, 47, 89, 90, 600, 3700, 7500, 40000]) {
  const want = ageWords(s)
  assert.equal(linkDuration(s), want, `link ${s}`)
  assert.equal(spanWords(s), want, `map labels ${s}`)
  assert.equal(agoWords(1000 - s, 1000 * 1000), want, `blocking ${s}`)
  assert.equal(ago(1_000_000 - s * 1000, 1_000_000), want, `tasking ${s}`)
}
// tracks.ts and decisions.ts import the app's own modules (node cannot load them here): their
// formatters must be the one wording, read from the source
for (const [f, name] of [['tracks.ts', 'fmtAge'], ['decisions.ts', 'fmtDuration']]) {
  const src = readFileSync(new URL(`./${f}`, import.meta.url), 'utf8')
  assert.match(src, new RegExp(`export function ${name}\\(s: number\\)[^{]*\\{\\s*return ageWords\\(s\\)\\s*\\}`), `${f} ${name} is ageWords`)
}
console.log('age: ok')
