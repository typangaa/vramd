import { useState } from 'react'
import { usePoll } from './api.js'
import { Loaded } from './ui.jsx'

const hours = (n) => n.toFixed(1)
const sum = (rows, key) => rows.reduce((total, row) => total + row[key], 0)

export default function Usage({ admin }) {
  const [days, setDays] = useState(30)
  const poll = usePoll(`usage?days=${days}`)

  return (
    <>
      <h1>Usage</h1>
      <p>
        <label>
          Period{' '}
          <select value={days} onChange={(e) => setDays(Number(e.target.value))}>
            {[7, 30, 90].map((d) => <option key={d} value={d}>Last {d} days</option>)}
          </select>
        </label>
      </p>
      <Loaded poll={poll}>
        {(usage) => (
          <>
            <p className="lead">
              <strong>{hours(sum(usage.days, 'gpu_hours'))}</strong> GPU-hours ·{' '}
              <strong>{hours(sum(usage.days, 'cpu_hours'))}</strong> CPU-hours
            </p>
            {admin && usage.users.length > 0 && <Users users={usage.users} />}
            <Days days={usage.days} />
          </>
        )}
      </Loaded>
    </>
  )
}

function Users({ users }) {
  return (
    <section>
      <h2>Per user</h2>
      <div className="table-wrap" role="region" aria-label="Usage per user table" tabIndex={0}>
        <table>
          <thead>
            <tr>
              <th>User</th><th className="num">GPU-hours</th><th className="num">CPU-hours</th>
              <th className="num">Share</th><th className="num">Fair-share factor</th>
            </tr>
          </thead>
          <tbody>
            {users.map((u) => (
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

function Days({ days }) {
  if (!days.length) return <p className="muted">No usage in this period.</p>
  const newest = [...days].sort((a, b) => b.date.localeCompare(a.date))
  const max = (key) => Math.max(...days.map((d) => d[key]))
  const maxGpu = max('gpu_hours')
  const maxCpu = max('cpu_hours')
  const cell = (value, top) => (
    <td>
      <span className="bar">
        <progress value={value} max={top || 1} aria-hidden="true" />
        <span className="num">{hours(value)}</span>
      </span>
    </td>
  )
  return (
    <section>
      <h2>Per day</h2>
      <table>
        <thead><tr><th>Date</th><th>GPU-hours</th><th>CPU-hours</th></tr></thead>
        <tbody>
          {newest.map((d) => (
            <tr key={d.date}>
              <th scope="row" className="nowrap">{d.date}</th>
              {cell(d.gpu_hours, maxGpu)}
              {cell(d.cpu_hours, maxCpu)}
            </tr>
          ))}
        </tbody>
      </table>
    </section>
  )
}
