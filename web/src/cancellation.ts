import { operatorFetch, operatorHeaders } from './auth'
import { getOperator, type Intent } from './decisions'

export type Action = 'hold' | 'rtl' | 'withdraw'
interface Choice {
  id: number
  kind: string
  state: string
  taskings: Record<string, number>
  orders: Record<string, number>
  actions: Action[]
  signatures: number
  uncertain: boolean
}

export interface Review {
  run: string
  choice: Choice
}

export async function currentOrders(): Promise<Review[]> {
  const res = await fetch('/api/cancellations', { cache: 'no-store' })
  if (!res.ok) throw new Error('Could not check current orders.')
  const { run, choices }: { run: string; choices: Choice[] } = await res.json()
  return choices.map((choice) => ({ run, choice }))
}

export async function review(find: (choice: Choice) => boolean): Promise<Review> {
  const match = (await currentOrders()).find((r) => find(r.choice))
  if (!match) throw new Error('Order changed or finished. Check the current order.')
  return match
}

export async function send(r: Review, action: Action, note?: string) {
  const res = await operatorFetch('/api/cancellations', {
    method: 'POST',
    headers: { 'content-type': 'application/json', ...operatorHeaders(getOperator()) },
    body: JSON.stringify({ ...r, action, note: note?.trim() || undefined }),
  })
  const reply = await res.json().catch(() => ({}))
  if (!res.ok || !reply.intent) throw new Error(reply.detail ?? 'Delivery unknown. Check the command log before retrying.')
  return reply as { intent: Intent; members: Record<string, { id: number; state: string }> }
}

export async function withdrawOrder(i: Intent, note?: string) {
  const signatures = (i.concurrences?.length ?? 0) + Number(!!i.approval)
  const r = await review((c) =>
    c.id === i.id && c.kind === i.kind && c.state === i.state && c.signatures === signatures && c.actions.includes('withdraw')
    && Object.keys(c.orders).length === i.uids.length && i.uids.every((u) => c.orders[u] === i.id),
  )
  return send(r, 'withdraw', note)
}
