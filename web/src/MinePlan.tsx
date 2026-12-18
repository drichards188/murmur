import type { Check } from './decisions'
import type { LngLat } from './types'
import { distanceM } from './geo'
import './minePlan.css'

/** North up, with equal scales in metres. The bridge supplies each planned position. */
export function MinePlan({ points, mines, count, hours, checks, draft = false }: {
  points: LngLat[]
  mines?: LngLat[]
  count?: number
  hours?: number
  checks: Check[]
  draft?: boolean
}) {
  const check = checks.find((c) => c.rule === 'minefield')
  const weapon = checks.find((c) => c.rule === 'weapon')
  const [lon, lat] = points[0] ?? [0, 0]
  const east = Math.cos(lat * Math.PI / 180)
  const xs = points.map(([x]) => (x - lon) * east)
  const ys = points.map(([, y]) => lat - y)
  const midX = (Math.min(...xs) + Math.max(...xs)) / 2
  const midY = (Math.min(...ys) + Math.max(...ys)) / 2
  const scale = Math.min(264 / (Math.max(...xs) - Math.min(...xs)), 64 / (Math.max(...ys) - Math.min(...ys)), 1e9)
  const px = ([x]: LngLat) => 150 + ((x - lon) * east - midX) * scale
  const py = ([, y]: LngLat) => 44 + (lat - y - midY) * scale
  const metres = points.reduce((n, q, k) => k ? n + distanceM(points[k - 1], q) : n, 0)
  const where = ([x, y]: LngLat) => `${y.toFixed(5)}, ${x.toFixed(5)}`
  return (
    <section className="mine-plan" aria-label="Planned minefield">
      <strong>Planned field · {count ?? '?'} {count === 1 ? 'mine' : 'mines'}</strong>
      {points.length > 0 && mines?.length === count && (
        <svg viewBox="0 0 300 88" role="img" aria-label={`North up, ${Math.round(metres)} m line with ${count} planned positions`}>
          <polyline points={points.map((q) => `${px(q)},${py(q)}`).join(' ')} fill="none" stroke="currentColor" strokeDasharray="4 3" />
          {mines?.map((q, k) => <circle key={k} cx={px(q)} cy={py(q)} r="4" fill="currentColor" stroke="#111923"><title>{k + 1} · {where(q)}</title></circle>)}
          <text x="294" y="14" textAnchor="end" fill="currentColor">↑ N</text>
        </svg>
      )}
      {points.length > 0 && <div className="mine-pos">{where(points[0])}{points.length > 1 && ` → ${where(points[points.length - 1])} · ${Math.round(metres)} m`}</div>}
      <span>Each mine goes inert {hours ?? '?'} h after it is laid.</span>
      <div className={check?.outcome === 'pass' ? 'ok' : 'bad'}>
        <b>Minefield check{draft ? '' : ' at proposal'} · {check?.outcome.replaceAll('_', ' ') ?? 'unavailable'}</b>
        <div className="mine-detail">{check?.detail}</div>
      </div>
      {weapon && <details><summary>Weapon check · {weapon.outcome.replaceAll('_', ' ')}</summary>{weapon.detail}</details>}
    </section>
  )
}
