import { useState } from 'react'
import { currentOrders, review, send, withdrawOrder, type Action, type Review } from './cancellation'
import { callsign, type Tasking, type Vehicle } from './types'
import type { Intent } from './decisions'
import { canCancel } from './orderWords'

type NameOf = (uid: number) => Vehicle | undefined

export function WithdrawOrder({ intent, note, disabled, setBusy, onDone, setError }: {
  intent: Intent
  note: string
  disabled: boolean
  setBusy: (busy: boolean) => void
  onDone: (text: string, tone: 'ok' | 'bad') => void
  setError: (error: string | null) => void
}) {
  const withdraw = async () => {
    setBusy(true)
    setError(null)
    try {
      await withdrawOrder(intent, note)
      onDone(`Withdrew i${intent.id}. ${intent.dispatched_before ? 'A previous start may still be running.' : 'No command sent.'}`, 'ok')
    } catch (e) {
      setError((e as Error).message)
      setBusy(false)
    }
  }
  return (
    <button type="button" className="ghost mini" disabled={disabled} onClick={() => void withdraw()} title="Withdraw this proposal and any signatures without sending it">
      Withdraw order
    </button>
  )
}

/** The live feed keeps only the last 30 taskings. Look up unfinished orders that have
 *  left it, including group orders with only some members still in transit. */
export function EarlierOrders({ taskings, nameOf }: { taskings: Tasking[]; nameOf: NameOf }) {
  const [older, setOlder] = useState<Review[] | null>(null)
  const [error, setError] = useState('')
  const find = async () => {
    setError('')
    try {
      const recent = new Set(taskings.map((t) => t.id))
      const list = await currentOrders()
      setOlder(list.filter(({ choice }) => Object.values(choice.taskings).some((id) => !recent.has(id))))
    } catch (e) {
      setError((e as Error).message)
    }
  }
  return (
    <div className="cancel-order">
      <button type="button" className="ghost mini" onClick={() => void find()}>{older ? 'Refresh' : 'Find earlier unfinished orders'}</button>
      {older && <button type="button" className="ghost mini" onClick={() => setOlder(null)}>Close</button>}
      {error && <span role="alert">{error}</span>}
      {older?.length === 0 && <span>No earlier unfinished orders.</span>}
      {older?.map(({ run, choice }) => (
        <CancelOrder key={run + choice.id} earlier={{ run, choice }} nameOf={nameOf} />
      ))}
    </div>
  )
}

export function CancelOrder({ t, kind, earlier, nameOf }: { t?: Tasking; kind?: string; earlier?: Review; nameOf: NameOf }) {
  const [reviewing, setReviewing] = useState<Review | null>(null)
  const [busy, setBusy] = useState(false)
  const [message, setMessage] = useState('')
  const enabled = t ? canCancel(t, kind) : !!earlier
  const name = (uid: string) => {
    const v = nameOf(Number(uid))
    return v ? callsign(v) : 'vehicle ' + uid
  }
  const open = async () => {
    setBusy(true)
    setMessage('')
    try {
      if (t) {
        const ids = new Set(t.ops.map((o) => o.tasking))
        setReviewing(await review((c) => Object.values(c.taskings).some((id) => ids.has(id))
          && (t.ops.length > 1 || Object.values(c.orders).some((id) => id === t.intent_id))))
      } else if (earlier) {
        const current = await review((c) => c.id === earlier.choice.id && c.actions.includes('hold'))
        if (current.run !== earlier.run) throw new Error('Run changed. Refresh the list.')
        setReviewing(current)
      }
    } catch (e) {
      setMessage((e as Error).message)
    } finally {
      setBusy(false)
    }
  }
  const replace = async (r: Review, action: Action) => {
    setBusy(true)
    try {
      const { intent, members } = await send(r, action)
      const order = (action === 'hold' ? 'Hold' : 'Return home') + ' i' + intent.id
      const waiting = Object.entries(members).filter(([, m]) => m.state !== 'dispatched')
      if (intent.state === 'queued' || intent.state === 'pending_approval') {
        setMessage(order + (intent.state === 'queued' ? ' queued.' : ' awaits approval.') + ' The original order may continue.')
      } else if (intent.state !== 'dispatched') {
        setMessage(order + ' was not sent. ' + (intent.history.at(-1)?.reason ?? 'Check the command log.'))
      } else if (waiting.length) {
        setMessage(order + ' · Check delivery for ' + waiting.map(([uid, m]) => name(uid) + ' (i' + m.id + ' ' + m.state + ')').join(', '))
      } else {
        setMessage(order + ' sent. Check the new order for confirmation.')
      }
    } catch (e) {
      setMessage((e as Error).message)
    } finally {
      setReviewing(null)
      setBusy(false)
    }
  }
  if (kind === 'engage') return <small className="muted">Use the engagement card to stop remaining fire. Released rounds cannot be recalled.</small>
  return (
    <div className="cancel-order">
      {earlier && <span>i{earlier.choice.id} · {earlier.choice.kind} · {Object.keys(earlier.choice.orders).map(name).join(', ')}</span>}
      {reviewing && enabled ? (
        <>
          <span>Cancel i{reviewing.choice.id} for {Object.keys(reviewing.choice.orders).map(name).join(', ')}?</span>
          {reviewing.choice.kind === 'lay' && <span>Mines already laid remain in place.</span>}
          <span className="muted">The order may continue until the replacement reaches the vehicle.</span>
          {reviewing.choice.actions.map((action) => (
            <button key={action} type="button" className="ghost mini" disabled={busy} onClick={() => void replace(reviewing, action)}>
              {action === 'hold' ? 'Cancel and hold' : 'Cancel and return home'}
            </button>
          ))}
          <button type="button" className="ghost mini" disabled={busy} onClick={() => setReviewing(null)}>Keep order</button>
        </>
      ) : (
        <button type="button" className="ghost mini" disabled={busy || !enabled} onClick={() => void open()} title={enabled ? 'Review the vehicles still carrying out this order' : 'No unfinished vehicle task to cancel'}>
          {busy ? 'Checking…' : earlier ? 'Review' : 'Cancel'}
        </button>
      )}
      {message && <span role="status">{message}</span>}
    </div>
  )
}
