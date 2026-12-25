import { usePoll } from './api.js'
import { duration, size, time, vram } from './format.js'
import { Badge, Loaded, MemoryMeter, Meter, RelativeTime, useSecond } from './ui.jsx'

const countText = (poll) => (!poll.data ? '—' : poll.data.next_before ? `${poll.data.jobs.length}+` : poll.data.jobs.length)

export default function Overview({ status, admin }) {
  const runningPoll = usePoll('jobs?state=running&limit=200', 3000)
  const queuedPoll = usePoll('jobs?state=queued&limit=200', 3000)

  return (
    <>
      <h1>Overview</h1>
      <Loaded poll={status} cards={3} hideBanner>
        {(s) => {
          const running = runningPoll.data?.jobs ?? null
          const queued = queuedPoll.data?.jobs ?? null
          const runningById = new Map((running ?? []).map((j) => [j.id, j]))
          const activeServices = (gpuIdx) => s.services.filter((sv) => sv.state !== 'stopped' && sv.gpus.includes(gpuIdx))
          const freeCards = s.gpus.filter((g) => (
            !g.drained && !g.allocations.length && !activeServices(g.index).length
            && Math.max(g.total_mib - g.free_mib, 0) <= 1024
          )).length
          const upServices = s.services.filter((sv) => sv.state === 'running').length

          return (
            <>
              <Summary
                admin={admin}
                gpuCount={s.gpus.length}
                freeCards={freeCards}
                runningCount={countText(runningPoll)}
                queuedCount={countText(queuedPoll)}
                upServices={upServices}
                totalServices={s.services.length}
              />

              <div className="cards">
                {!s.gpus.length ? (
                  <section className="card empty-card">
                    <h2>GPUs</h2>
                    <p className="muted">No GPUs detected. vramd schedules CPU and RAM only.</p>
                  </section>
                ) : s.gpus.map((gpu) => (
                  <Gpu key={gpu.index} gpu={gpu} services={s.services} runningById={runningById} />
                ))}
                <section className="card">
                  <h2>Host</h2>
                  <MemoryMeter label="RAM used" used={s.ram_total_mib - s.ram_available_mib} total={s.ram_total_mib} />
                  <Meter label="CPUs reserved" value={s.cpus_reserved} max={s.cpus} text={`${s.cpus_reserved} of ${s.cpus}`} />
                </section>
              </div>

              <Services services={s.services} />

              <div className="overview-jobs">
                <JobPanel title={admin ? 'Running jobs' : 'Your running jobs'} jobs={running} empty="No jobs running." admin={admin} poll={runningPoll} />
                <JobPanel title={`${admin ? 'Waiting jobs' : 'Your waiting jobs'}${queuedPoll.data?.next_before ? '' : ', oldest first'}`} jobs={queued} empty="No jobs waiting." admin={admin} poll={queuedPoll} waiting />
              </div>
            </>
          )
        }}
      </Loaded>
    </>
  )
}

function Summary({ admin, gpuCount, freeCards, runningCount, queuedCount, upServices, totalServices }) {
  return (
    <dl className="summary-grid" aria-label="Machine summary">
      <div className="summary-item">
        <dt>Cards free</dt>
        <dd className="mono">{gpuCount ? `${freeCards} / ${gpuCount}` : 'CPU/RAM only'}</dd>
      </div>
      <div className="summary-item">
        <dt>{admin ? 'Jobs running' : 'Your jobs running'}</dt>
        <dd className="mono">{runningCount}</dd>
      </div>
      <div className="summary-item">
        <dt>{admin ? 'Jobs waiting' : 'Your jobs waiting'}</dt>
        <dd className="mono">{queuedCount}</dd>
      </div>
      <div className="summary-item">
        <dt>LLM servers up</dt>
        <dd className="mono">{totalServices ? `${upServices} / ${totalServices}` : '0'}</dd>
      </div>
    </dl>
  )
}

const KEY_LABELS = [
  ['batch', 'Batch'],
  ['llm', 'LLM'],
  ['person', 'Interactive'],
  ['other', 'Job'],
  ['outside', 'Outside vramd'],
]

function Gpu({ gpu, services, runningById }) {
  const here = services.filter((s) => s.state !== 'stopped' && s.gpus.includes(gpu.index))
  const total = gpu.total_mib || 1
  const actualUsed = Math.max(gpu.total_mib - gpu.free_mib, 0)
  const svcUsed = here.reduce((n, s) => n + (s.current_mib || s.vram_mib), 0)
  const allocKnown = gpu.allocations.reduce((n, a) => n + (a.vram_mib || 0), 0)
  const wholeCount = gpu.allocations.filter((a) => !a.vram_mib).length
  const unattributed = Math.max(actualUsed - svcUsed - allocKnown, 0)
  const outside = wholeCount > 0 ? 0 : unattributed
  const wholeShare = wholeCount > 0 ? unattributed / wholeCount : 0

  const segments = []
  for (const [i, a] of gpu.allocations.entries()) {
    const mib = a.vram_mib || wholeShare
    if (mib <= 0) continue
    const job = a.job_id ? runningById.get(a.job_id) : null
    const kind = job?.class === 'interactive' ? 'person' : job?.class === 'batch' ? 'batch' : 'other'
    segments.push({ key: a.job_id ?? `alloc-${i}`, mib, kind })
  }
  for (const s of here) {
    const mib = s.current_mib || s.vram_mib
    if (mib > 0) segments.push({ key: `svc-${s.name}`, mib, kind: 'llm' })
  }
  if (outside > 0) segments.push({ key: 'outside', mib: outside, kind: 'outside' })

  const unreserved = Math.max(gpu.total_mib - segments.reduce((n, seg) => n + seg.mib, 0), 0)
  const presentKinds = new Set(segments.map((seg) => seg.kind))
  let x = 0
  const barLabel = `GPU ${gpu.index}: ${size(actualUsed)} used of ${size(gpu.total_mib)}${outside >= 256 ? `, ${size(outside)} outside vramd` : ''}`

  return (
    <section className="card gpu-card">
      <div className="card-head">
        <h2>GPU {gpu.index}</h2>
        {gpu.drained && <Badge state="drained" />}
      </div>
      <p className="muted gpu-name">{gpu.name}</p>
      {gpu.drained && (
        <p className="notice">
          Drained: {gpu.drained.reason} (by {gpu.drained.by}, <RelativeTime ts={gpu.drained.at} />)
        </p>
      )}
      <div className="meter">
        <div className="meter-head">
          <span>VRAM used</span>
          <span className="mono">{size(actualUsed)} of {size(gpu.total_mib)}</span>
        </div>
        <svg className="vram-bar" viewBox="0 0 100 8" preserveAspectRatio="none" role="img" aria-label={barLabel}>
          <rect className="seg-free" x="0" y="0" width="100" height="8" />
          {segments.map((seg) => {
            const w = Math.min((seg.mib / total) * 100, Math.max(100 - x, 0))
            const start = x
            x += w
            return <rect key={seg.key} className={`seg-${seg.kind}`} x={start} y="0" width={w} height="8" />
          })}
        </svg>
        <p className="key muted">
          {KEY_LABELS.filter(([kind]) => presentKinds.has(kind)).map(([kind, label]) => (
            <span key={kind} className={kind}>{label}</span>
          ))}
          {Math.round(unreserved) > 0 && <span className="free">Not reserved ({size(Math.round(unreserved))})</span>}
        </p>
      </div>
      <dl className="gpu-metrics mono">
        <div><dt>Util</dt><dd>{gpu.util_pct}%</dd></div>
        <div><dt>Temp</dt><dd>{gpu.temp_c != null ? `${gpu.temp_c} °C` : '—'}</dd></div>
        <div><dt>Power</dt><dd>{gpu.power_w != null ? `${gpu.power_w} W` : '—'}</dd></div>
      </dl>
      <h3>Held by</h3>
      <ul className="holders">
        {gpu.allocations.map((a, i) => (
          <li key={a.job_id ?? `other-${i}`}>
            <span className="wrap">
              {a.job_id === null
                ? <span className="muted">Another user’s job</span>
                : <><a href={`#/jobs/${encodeURIComponent(a.job_id)}`}>Job {a.job_id}</a> {a.label} · {a.user}</>}
            </span>
            <span className="mono nowrap">{a.vram_mib ? size(a.vram_mib) : 'whole card'}</span>
          </li>
        ))}
        {here.map((s) => (
          <li key={`service-${s.name}`}>
            <span className="wrap">Service {s.name} <Badge state={s.state} /></span>
            <span className="mono nowrap">{size(s.current_mib || s.vram_mib)}</span>
          </li>
        ))}
        {outside >= 256 && (
          <li>
            <span className="muted">Outside vramd</span>
            <span className="mono nowrap">{size(outside)}</span>
          </li>
        )}
        {!gpu.allocations.length && !here.length && outside < 256 && (
          <li className="muted">Idle</li>
        )}
      </ul>
    </section>
  )
}

function Services({ services }) {
  return (
    <section className="overview-section">
      <h2>LLM services</h2>
      {!services.length ? (
        <p className="muted">No services configured. <a href="#/docs/llm-servers">How to add one</a>.</p>
      ) : (
        <table className="stack">
          <thead>
            <tr>
              <th>Name</th><th>State</th><th className="nowrap">GPUs</th><th className="num nowrap">Size</th>
              <th className="num nowrap">In flight</th><th className="num nowrap">Waiting</th><th>Listen</th><th>Detail</th>
            </tr>
          </thead>
          <tbody>
            {services.map((s) => (
              <tr key={s.name}>
                <th scope="row" data-label="Name" className="nowrap">{s.name}</th>
                <td data-label="State"><Badge state={s.state} /></td>
                <td data-label="GPUs" className="mono nowrap">{s.gpus.join(', ') || '—'}</td>
                <td data-label="Size" className="num nowrap">
                  {s.current_mib > 0 && s.current_mib < s.vram_mib ? `${size(s.current_mib)} / ${size(s.vram_mib)}` : size(s.vram_mib)}
                </td>
                <td data-label="In flight" className="num">{s.in_flight}</td>
                <td data-label="Waiting" className="num">{s.waiting}</td>
                <td data-label="Listen" className="mono nowrap">{s.listen}</td>
                <td data-label="Detail" className="wrap">{s.detail || '—'}</td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
    </section>
  )
}

function JobPanel({ title, jobs, empty, admin, poll, waiting = false }) {
  const shown = jobs
    ? (waiting ? [...jobs].sort((a, b) => Number(a.id) - Number(b.id)).slice(0, 8) : jobs)
    : []
  const nowSec = useSecond(!waiting && shown.length > 0)
  const more = waiting && jobs && jobs.length > 8

  return (
    <section className="card">
      <div className="card-head">
        <h2>{title}</h2>
        <a href={`#/jobs?state=${waiting ? 'queued' : 'running'}`}>View all</a>
      </div>
      {!jobs ? (
        <p className="muted" role="status">{poll.error ? poll.error.message : 'Loading…'}</p>
      ) : !shown.length ? (
        <p className="muted">{empty}</p>
      ) : (
        <ul className="job-list">
          {shown.map((j) => (
            <li key={j.id}>
              <div className="job-list-main">
                <a className="mono" href={`#/jobs/${encodeURIComponent(j.id)}`}>#{j.id}</a>{' '}
                <span className="wrap">{j.name}</span>
                {admin && <span className="muted"> · {j.user}</span>}
              </div>
              <div className="job-list-meta muted">
                {waiting ? (
                  <>
                    <span>{j.detail || 'waiting'}</span>
                    <span>
                      {j.estimated_start_at
                        ? <>Expected <RelativeTime ts={j.estimated_start_at} /> ({time(j.estimated_start_at)})</>
                        : 'no estimate'}
                    </span>
                  </>
                ) : (
                  <>
                    <span className="mono">{j.gpus.length ? `GPU ${j.gpus.join(',')} · ${vram(j)}` : 'CPU/RAM'}</span>
                    <span className="mono">{j.started_at ? duration(Math.max(nowSec - j.started_at, 0)) : '—'}</span>
                    {j.detail && <span className="warn-text">{j.detail}</span>}
                  </>
                )}
              </div>
            </li>
          ))}
        </ul>
      )}
      {more && (
        <p className="muted job-list-more">
          <a href="#/jobs?state=queued">{jobs.length - 8}{poll.data?.next_before ? '+' : ''} more waiting jobs</a>
        </p>
      )}
    </section>
  )
}
