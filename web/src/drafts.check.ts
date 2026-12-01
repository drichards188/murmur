// Checks for drafts.ts: node web/src/drafts.check.ts (prints "drafts: ok").
import assert from 'node:assert/strict'
import { clearDraft, draftCount, getDraft, setDraft } from './drafts.ts'

assert.equal(getDraft(7), '', 'no draft: empty')
setDraft(7, 'seen the track on both radars')
assert.equal(getDraft(7), 'seen the track on both radars', 'a draft is kept for its intent')
assert.equal(getDraft(8), '', 'another intent has none')
setDraft(7, '')
assert.equal(draftCount(), 0, 'emptying a note drops the draft')
setDraft(9, 'x')
clearDraft(9)
assert.equal(getDraft(9), '', 'a decided intent keeps nothing')
console.log('drafts: ok')
