import { useId, useState } from 'react'
import { usePoll } from './api.js'
import { Loaded } from './ui.jsx'

const PERIODS = [7, 30, 90]
const hours = (n) => n.toFixed(1)
const tickText = (n) => (Number.isInteger(n) ? String(n) : String(Number(n.toFixed(1))))
const sum = (rows, key) => rows.reduce((total, row) => total + row[key], 0)

function niceMax(v) {
  const safe = Math.max(v, 1)
  const pow = 10 ** Math.floor(Math.log10(safe))
  const norm = safe / pow
  if (norm <= 1) return pow
  if (norm <= 2) return 2 * pow
  if (norm <= 5) return 5 * pow
  return 10 * pow
}

export default function Usage({ admin, query, hideBanner = false }) {
  const raw = Number(query.get('days'))
  const days = PERIODS.includes(raw) ? raw : 30
  const poll = usePoll(`usage?days=${days}`)

  return (
    <>
      <h1>Usage</h1>
      <nav className="tabs" aria-label="Usage period">
        {PERIODS.map((d) => (
          <a key={d} href={`#/usage?days=${d}`} aria-current={days === d ? 'true' : undefined}>
            Last {d} days
          </a>
        ))}
      </nav>
      <Loaded poll={poll} cards={2} hideBanner={hideBanner}>
        {(usage) => (
          <>
            <dl className="summary-grid summary-grid-3" aria-label="Usage totals">
              <div className="summary-item">
                <dt>GPU-hours</dt>
                <dd className="mono">{hours(sum(usage.days, 'gpu_hours'))}</dd>
              </div>
              <div className="summary-item">
                <dt>CPU-hours</dt>
                <dd className="mono">{hours(sum(usage.days, 'cpu_hours'))}</dd>
              </div>
              <div className="summary-item">
                <dt>Period</dt>
                <dd className="mono">{days} days</dd>
              </div>
            </dl>

            {!usage.days.length ? (
              <p className="muted">No usage in this period.</p>
            ) : (
              <div className="chart-grid">
                <BarChart title="GPU-hours per day" days={usage.days} field="gpu_hours" barClass="chart-bar-gpu" />
                <BarChart title="CPU-hours per day" days={usage.days} field="cpu_hours" barClass="chart-bar-cpu" />
              </div>
            )}

            {admin && usage.users.length > 0 && <Users users={usage.users} />}
          </>
        )}
      </Loaded>
    </>
  )
}

function BarChart({ title, days, field, barClass }) {
  const [active, setActive] = useState(null)
  const readoutId = useId()
  const ordered = [...days].sort((a, b) => a.date.localeCompare(b.date))
  const maxVal = niceMax(Math.max(...ordered.map((d) => d[field]), 0))

  const W = 600
  const H = 200
  const padL = 44
  const padR = 12
  const padT = 12
  const padB = 28
  const plotW = W - padL - padR
  const plotH = H - padT - padB
  const step = plotW / ordered.length
  const barW = Math.max(step * 0.72, 2)
  const labelEvery = ordered.length > 45 ? 15 : ordered.length > 14 ? 5 : 1

  const ticks = [0, maxVal / 2, maxVal]
  const idx = active != null && active < ordered.length ? active : null
  const current = idx != null ? ordered[idx] : null

  const onKeyDown = (e) => {
    const last = ordered.length - 1
    if (e.key === 'ArrowRight') setActive((i) => Math.min((i ?? -1) + 1, last))
    else if (e.key === 'ArrowLeft') setActive((i) => Math.max((i ?? 1) - 1, 0))
    else if (e.key === 'Home') setActive(0)
    else if (e.key === 'End') setActive(last)
    else return
    e.preventDefault()
  }

  return (
    <section className="card chart-card">
      <div className="chart-head">
        <h2>{title}</h2>
        <p id={readoutId} className="chart-readout mono" role="status" aria-live="polite" aria-atomic="true">
          {current ? `${current.date}: ${hours(current[field])} h` : 'Hover or use arrow keys'}
        </p>
      </div>
      <svg
        className="bar-chart"
        viewBox={`0 0 ${W} ${H}`}
        role="group"
        tabIndex={0}
        aria-label={title}
        aria-describedby={readoutId}
        onFocus={() => setActive((i) => (i == null || i >= ordered.length ? 0 : i))}
        onBlur={() => setActive(null)}
        onKeyDown={onKeyDown}
        onMouseLeave={() => setActive(null)}
      >
        {ticks.map((t) => {
          const y = padT + plotH - (t / maxVal) * plotH
          return (
            <g key={t}>
              <line className="chart-gridline" x1={padL} y1={y} x2={W - padR} y2={y} />
              <text className="chart-axis" x={padL - 6} y={y + 4} textAnchor="end">{tickText(t)}</text>
            </g>
          )
        })}
        {ordered.map((d, i) => {
          const h = Math.max((d[field] / maxVal) * plotH, d[field] > 0 ? 1 : 0)
          const x = padL + i * step + (step - barW) / 2
          const y = padT + plotH - h
          const showLabel = i === 0 || i === ordered.length - 1 || i % labelEvery === 0
          return (
            <g key={d.date}>
              <rect
                className={`${barClass}${idx === i ? ' chart-bar-active' : ''}`}
                x={x}
                y={y}
                width={barW}
                height={h}
                rx="1.5"
                onMouseEnter={() => setActive(i)}
              />
              {showLabel && (
                <text className="chart-axis" x={padL + i * step + step / 2} y={H - 8} textAnchor="middle">
                  {d.date.slice(5)}
                </text>
              )}
            </g>
          )
        })}
      </svg>
      <div className="sr-only">
        <table>
          <caption>{title}</caption>
          <thead><tr><th>Date</th><th>Hours</th></tr></thead>
          <tbody>
            {ordered.map((d) => (
              <tr key={d.date}><th scope="row">{d.date}</th><td>{hours(d[field])}</td></tr>
            ))}
          </tbody>
        </table>
      </div>
    </section>
  )
}

const COLS = [
  ['user', 'User', false],
  ['gpu_hours', 'GPU-hours', true],
  ['cpu_hours', 'CPU-hours', true],
  ['share', 'Share', true],
  ['fair_factor', 'Fair-share factor', true],
]

function Users({ users }) {
  const [sort, setSort] = useState({ key: 'gpu_hours', dir: 'desc' })
  const toggle = (key) => setSort((s) => (
    s.key === key ? { key, dir: s.dir === 'asc' ? 'desc' : 'asc' } : { key, dir: key === 'user' ? 'asc' : 'desc' }
  ))
  const sorted = [...users].sort((a, b) => {
    const mul = sort.dir === 'asc' ? 1 : -1
    if (sort.key === 'user') return mul * a.user.localeCompare(b.user)
    return mul * (a[sort.key] - b[sort.key])
  })

  return (
    <section className="overview-section">
      <h2>Per user</h2>
      <p className="muted">
        Share is the configured weight; fair-share factor weighs recent usage (7-day half-life) against share so lighter users start first.{' '}
        <a href="#/docs/limits-and-fair-share">More in docs</a>.
      </p>
      <div className="table-wrap" role="region" aria-label="Usage per user table" tabIndex={0}>
        <table>
          <thead>
            <tr>
              {COLS.map(([key, label, numeric]) => (
                <th
                  key={key}
                  className={numeric ? 'num' : undefined}
                  aria-sort={sort.key === key ? (sort.dir === 'asc' ? 'ascending' : 'descending') : 'none'}
                >
                  <button type="button" className="sort-btn" onClick={() => toggle(key)}>
                    {label}
                    {sort.key === key && <span aria-hidden="true">{sort.dir === 'asc' ? ' ↑' : ' ↓'}</span>}
                  </button>
                </th>
              ))}
            </tr>
          </thead>
          <tbody>
            {sorted.map((u) => (
              <tr key={u.user}>
                <th scope="row">{u.user}</th>
                <td className="num">{hours(u.gpu_hours)}</td>
                <td className="num">{hours(u.cpu_hours)}</td>
                <td className="num">{u.share}</td>
                <td className="num">{u.fair_factor.toFixed(2)}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </section>
  )
}
