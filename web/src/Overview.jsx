import { useState } from 'react'
import { usePoll } from './api.js'
import { Areas, Axis, Swatch, useWidth } from './charts.jsx'
import { cores, duration, held, hm, size, vram } from './format.js'
import { Badge, Button, Card, Choice } from './shadcn.jsx'
import { KINDS, isOurs, rows, useTimeline } from './timeline.js'
import { Loaded, RelativeTime, useNow } from './ui.jsx'

const AHEAD_H = 4
const LEGEND = 4
const count = (poll) => `${poll.data?.jobs.length ?? 0}${poll.data?.next_before ? '+' : ''}`

export default function Overview({ status, admin }) {
  const [hours, setHours] = useState('6')
  const [picked, setPicked] = useState(null)
  const nowSec = useNow()
  const timeline = useTimeline(Number(hours), nowSec)
  const queued = usePoll('jobs?state=queued&limit=200', 3000)
  const both = { ...timeline, data: status.data && timeline.data, error: status.data ? timeline.error : status.error ?? timeline.error }

  return (
    <>
      <div className="mb-4 flex flex-wrap items-center justify-between gap-3">
        <div>
          <h1>Overview</h1>
          <p className="muted" aria-label="Machine summary">
            {status.data && `${freeCards(status.data, nowSec, timeline.running.data?.jobs ?? [])} · `}
            {count(timeline.running)} running, {count(queued)} waiting{admin ? '' : ' (yours)'}
          </p>
        </div>
        <Choice value={hours} onChange={setHours} options={[['6', '6 hours'], ['24', '24 hours']]} aria-label="Time range" />
      </div>
      <Loaded poll={both} hideBanner={Boolean(status.error)}>
        {(t) => {
          const run = t.runs.find((r) => r.key === picked) ?? t.runs.find((r) => r.live && isOurs(r.kind)) ?? t.runs[0]
          return (
            <div className="grid gap-4">
              <Lanes s={status.data} t={t} queued={queued.data?.jobs ?? []} selected={run?.key} pick={setPicked} />
              <div className="grid items-start gap-4 lg:grid-cols-2">
                {run && <Run run={run} s={status.data} />}
                <Waiting jobs={queued.data?.jobs} error={queued.error} more={queued.data?.next_before} admin={admin} />
              </div>
              <Services services={status.data.services} />
            </div>
          )
        }}
      </Loaded>
    </>
  )
}

function freeCards(s, nowSec, jobs) {
  if (!s.gpus.length) return 'CPU and RAM only'
  const usable = s.gpus.filter((g) => !g.drained)
  const busy = usable.filter((g) => (
    g.allocations.length || g.total_mib - g.free_mib > 1024
    || s.services.some((sv) => sv.state !== 'stopped' && sv.gpus.includes(g.index))
  ))
  if (busy.length < usable.length) return `${usable.length - busy.length} of ${s.gpus.length} cards free`
  // When a card's jobs are all known and must all end, and nothing else is on it.
  const ends = busy.map((g) => {
    const here = g.allocations.map((a) => jobs.find((j) => j.id === a.job_id))
    const known = here.length && here.every((j) => j?.time_limit_s && j.vram_mib)
    const rest = known && g.total_mib - g.free_mib - here.reduce((n, j) => n + j.vram_mib, 0)
    return known && rest <= 1024 ? Math.max(...here.map((j) => j.started_at + j.time_limit_s)) : Infinity
  })
  const next = Math.min(...ends)
  return next === Infinity || next < nowSec ? 'No card free' : `Next free card by ${hm(next)}`
}

function Lanes({ s, t, queued, selected, pick }) {
  const [ref, width] = useWidth()
  const to = t.nowSec + AHEAD_H * 3600
  const x = (at) => (Math.max(t.from, Math.min(at, to)) - t.from) / (to - t.from) * width
  const nowX = x(t.nowSec)
  const lane = { nowX, width }
  const ram = s.ram_total_mib - s.ram_available_mib
  const cpu = t.now.reduce((n, p) => n + p.cpu, 0)
  const legend = (key, format) => (
    <Legend items={t.now.filter((p) => p[key] > 0).sort((a, b) => b[key] - a[key])} left={nowX} width={width} t={t} pick={pick}
      text={(p) => format(p[key])} />
  )

  return (
    <Card className="lanes overflow-hidden p-0">
      <div className="lg:flex">
        <div className="hidden w-[210px] shrink-0 lg:block" />
        <div ref={ref} className="min-w-0 flex-1 pt-3"><Axis from={t.from} to={to} now={t.nowSec} width={width} /></div>
      </div>
      {!s.gpus.length && <p className="muted border-t px-4 py-3">No GPUs detected. vramd schedules CPU and RAM only.</p>}
      {s.gpus.map((gpu) => {
        const { placed, count: high } = rows(t.runs.filter((r) => r.cards.includes(gpu.index)))
        const plans = planned(gpu, t, queued, to)
        return (
          <Lane key={gpu.index} {...lane} name={`GPU ${gpu.index}`} height={Math.max(88, high * 34 + 16)}
            big={size(gpu.total_mib - gpu.free_mib)} of={`of ${size(gpu.total_mib)}`}
            sub={(
              <>
                {[`${gpu.util_pct}%`, gpu.temp_c != null && `${gpu.temp_c} °C`, gpu.power_w != null && `${gpu.power_w} W`].filter(Boolean).join(', ')}
                {gpu.drained && (
                  <span className="mt-1 block text-warning">
                    Drained: {gpu.drained.reason} (by {gpu.drained.by}, <RelativeTime ts={gpu.drained.at} />)
                  </span>
                )}
                {(s.outside ?? []).filter((p) => p.gpu === gpu.index).map((p, i) => (
                  <span key={p.pid ?? i} className="mt-1 block text-warning">
                    {p.name ? `${p.name} (pid ${p.pid})` : 'Another user’s program'} uses {size(p.used_mib)} outside vramd
                  </span>
                ))}
              </>
            )}>
            {placed.map(({ run, row }) => (
              <Block key={run.key} run={run} on={run.key === selected} pick={pick} left={x(run.start)} right={x(run.end)}
                top={`calc(8px + (100% - 16px) * ${row / high})`} height={`calc((100% - 16px) / ${high} - ${high > 1 ? 3 : 0}px)`} tall={high === 1} />
            ))}
            {plans.map((p) => <Plan key={p.key} {...p} left={x(p.start)} right={x(p.end)} />)}
          </Lane>
        )
      })}
      <Lane {...lane} name="RAM" big={size(ram)} of={`of ${size(s.ram_total_mib)}`} sub={`${size(s.ram_available_mib)} free`} height={116}>
        <div className="absolute top-2 bottom-0 left-0" style={{ width: nowX }}>
          <Areas data={t} values={(p) => p.ram} max={s.ram_total_mib} label="RAM by program over time" />
        </div>
        {legend('ram', size)}
      </Lane>
      <Lane {...lane} name="CPU" big={cpu.toFixed(1)} of={`of ${s.cpus} cores`} sub={`${s.cpus_reserved} reserved`} height={116}>
        <div className="absolute top-2 bottom-0 left-0" style={{ width: nowX }}>
          <Areas data={t} values={(p) => p.cpu} max={s.cpus} label="CPU by program over time" />
        </div>
        {legend('cpu', (n) => n.toFixed(1))}
      </Lane>
    </Card>
  )
}

function Lane({ name, big, of, sub, height, nowX, width, children }) {
  return (
    <div className="border-t lg:flex">
      <div className="px-4 py-3 lg:w-[210px] lg:shrink-0">
        <h2 className="text-sm">{name}</h2>
        <p className="text-[22px] leading-tight font-semibold">{big} <span className="text-sm font-normal text-muted-foreground">{of}</span></p>
        <p className="text-[13px] text-muted-foreground">{sub}</p>
      </div>
      <div className="relative min-w-0 flex-1" style={{ minHeight: height }}>
        {width > 0 && (
          <>
            <div aria-hidden="true" className="absolute inset-y-0 right-0 bg-muted" style={{ left: nowX }} />
            {children}
            <div aria-hidden="true" className="absolute inset-y-0 w-0.5 bg-now" style={{ left: nowX - 1 }} />
          </>
        )}
      </div>
    </div>
  )
}

const BLOCK = 'absolute overflow-hidden rounded-md text-left leading-snug whitespace-nowrap'
const label = (run) => `${run.name}${run.job ? ` #${run.job.id}` : ''}`

function Block({ run, on, pick, left, right, top, height, tall }) {
  const width = Math.max(right - left - 2, 3)
  const style = { left, width, top, height, background: run.color, color: 'var(--on-program)' }
  const about = `${label(run)}, ${hm(run.start)} to ${run.live ? 'now' : hm(run.end)}`
  // Too narrow for a finger or a label: the history log in Usage has it too.
  if (width < 24) return <div className={`${BLOCK} cursor-pointer`} style={style} title={about} onClick={() => pick(run.key)} />
  return (
    <button type="button" aria-pressed={on} aria-label={about} title={about} style={style} onClick={() => pick(run.key)}
      className={`${BLOCK} cursor-pointer aria-pressed:ring-2 aria-pressed:ring-foreground aria-pressed:ring-offset-2 aria-pressed:ring-offset-card ${width > 60 ? 'px-2.5' : ''}`}>
      {width > 60 && (
        <>
          <span className="block truncate font-semibold">{run.name}</span>
          {tall && <span className="block truncate text-[13px]">{run.vram == null ? `${vram(run.job)} asked` : `${held(run.vram)} VRAM, ${held(run.ram)} RAM`}</span>}
        </>
      )}
    </button>
  )
}

// What is known to come on a card: until when its jobs may run, and what is expected to start then.
function planned(gpu, t, queued, to) {
  const bounded = t.runs.filter((r) => r.mustEnd > t.nowSec && r.cards.includes(gpu.index)).sort((a, b) => b.mustEnd - a.mustEnd)
  if (!bounded.length) return []
  const { key, mustEnd: last, color, name } = bounded[0]
  const out = [{ key, start: t.nowSec, end: last, color, title: `Until ${hm(last)} at most`, text: bounded.length > 1 ? `${bounded.length} jobs` : name }]
  const next = queued.find((j) => j.vram_mib && j.estimated_start_at && Math.abs(j.estimated_start_at - last) < 90)
  if (next && last < to) {
    const end = Math.min(last + (next.time_limit_s ?? Infinity), to)
    out.push({ key: next.id, start: last, end, color: 'var(--input)', title: `#${next.id} ${next.name}`, text: 'expected next' })
  }
  return out
}

const Plan = ({ left, right, color, title, text }) => right - left > 8 && (
  <div className={`${BLOCK} inset-y-2 border-[1.5px] border-dashed bg-card ${right - left > 70 ? 'px-2.5 py-1' : ''}`} title={`${title}, ${text}`}
    style={{ left: left + 3, width: right - left - 5, borderColor: color }}>
    {right - left > 70 && (
      <>
        <span className="block truncate font-semibold">{title}</span>
        <span className="block truncate text-[13px] text-muted-foreground">{text}</span>
      </>
    )}
  </div>
)

function Legend({ items, left, width, text, t, pick }) {
  if (width - left < 110) return null
  const shown = items.slice(0, items.length > LEGEND ? LEGEND - 1 : LEGEND)
  return (
    <ul className="absolute top-2 right-1 text-[13px]" style={{ left: left + 12 }}>
      {shown.map((p) => {
        const run = t.runs.find((r) => r.live && (p.job ? r.job?.id === p.job.id : r.kind === p.kind && r.name === p.name))
        const line = <><Swatch color={p.color} /><span className="truncate">{p.name}</span><strong className="font-semibold">{text(p)}</strong></>
        return (
          <li key={`${p.kind} ${p.name} ${p.job?.id}`}>
            {run
              ? <button type="button" className="flex min-h-6 max-w-full cursor-pointer items-center gap-2 whitespace-nowrap hover:underline" onClick={() => pick(run.key)}>{line}</button>
              : <span className="flex min-h-6 items-center gap-2 whitespace-nowrap">{line}</span>}
          </li>
        )
      })}
      {items.length > LEGEND && <li><a className="inline-flex min-h-6 items-center" href="#/usage">{items.length - shown.length} more</a></li>}
    </ul>
  )
}

function Run({ run, s }) {
  const when = run.live ? 'now' : 'peak'
  const card = Math.max(0, ...s.gpus.filter((g) => run.cards.includes(g.index)).map((g) => g.total_mib)) * run.cards.length
  const parts = [
    ['VRAM', held(run.vram), run.vram / card],
    ['RAM', held(run.ram), run.ram / s.ram_total_mib],
    run.live ? ['CPU', cores(run.cpu), run.cpu / s.cpus] : ['CPU-hours', run.cpuHours?.toFixed(1) ?? '—'],
  ]
  return (
    <Card aria-label="Selected program">
      <div className="flex items-center justify-between gap-2">
        <h2 className="flex min-w-0 items-center gap-2.5"><Swatch color={run.color} /><span className="wrap">{label(run)}</span></h2>
        <Badge state={run.state} />
      </div>
      <p className="muted text-[13px]">{KINDS[run.kind]}{run.job ? ` of ${run.job.user}` : ''}{run.cards.length ? `, GPU ${run.cards.join(', ')}` : ''}</p>
      <dl className="grid grid-cols-3 gap-4 py-4">
        {parts.map(([name, value, share]) => (
          <div key={name}>
            <dt className="text-[13px] text-muted-foreground">{name}{name === 'CPU-hours' ? '' : ` ${when}`}</dt>
            <dd className="pb-1.5 text-lg leading-tight font-semibold sm:text-xl">{value}</dd>
            {share != null && (
              <dd aria-hidden="true" className="h-1.5 overflow-hidden rounded-full bg-muted">
                <div className="h-full" style={{ width: `${Math.min(share || 0, 1) * 100}%`, background: run.color }} />
              </dd>
            )}
          </div>
        ))}
      </dl>
      <div className="flex flex-wrap items-center justify-between gap-2.5">
        <p className="muted">
          {hm(run.start)} {run.live ? 'until now' : `to ${hm(run.end)}`}, {duration(run.end - run.start)}
          {run.job?.time_limit_s ? `, limit ${duration(run.job.time_limit_s)}` : ''}
        </p>
        {run.job
          ? <Button href={`#/jobs/${encodeURIComponent(run.job.id)}`}>Open job</Button>
          : <Button href="#/usage">Open in Usage</Button>}
      </div>
    </Card>
  )
}

function Waiting({ jobs, error, more, admin }) {
  const first = [...(jobs ?? [])].sort((a, b) => Number(a.id) - Number(b.id)).slice(0, 8)
  return (
    <Card>
      <div className="mb-1 flex items-center justify-between gap-2">
        <h2>Waiting</h2>
        {jobs?.length > 8 && <a href="#/jobs?state=queued">{jobs.length - 8}{more ? '+' : ''} more</a>}
      </div>
      {!jobs ? <p className="muted" role="status">{error ? error.message : 'Loading…'}</p>
        : !jobs.length ? <p className="muted">No jobs waiting.</p>
          : (
            <table className="waiting w-full">
              <thead><tr><th>Job</th><th>Needs</th><th>Expected start</th></tr></thead>
              <tbody>
                {first.map((j) => (
                  <tr key={j.id}>
                    <th scope="row" className="wrap">
                      <a href={`#/jobs/${encodeURIComponent(j.id)}`}>#{j.id}</a> {j.name}
                      <span className="muted block text-[13px] font-normal">{j.detail || 'waiting'}{admin ? ` · ${j.user}` : ''}</span>
                    </th>
                    <td>{vram(j) === '—' ? '' : `${vram(j)} VRAM, `}{size(j.ram_mib)} RAM</td>
                    <td>{j.estimated_start_at ? hm(j.estimated_start_at) : <span className="muted">No estimate</span>}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          )}
    </Card>
  )
}

function Services({ services }) {
  return (
    <Card>
      <h2 className="mb-1">LLM servers</h2>
      {!services.length ? (
        <p className="muted">No services configured. <a href="#/docs/llm-servers">How to add one</a>.</p>
      ) : (
        <table className="stack w-full">
          <thead>
            <tr>
              <th>Name</th><th>State</th><th>GPUs</th><th className="num">Size</th>
              <th className="num">In flight</th><th className="num">Waiting</th><th>Listen</th><th>Detail</th>
            </tr>
          </thead>
          <tbody>
            {services.map((s) => (
              <tr key={s.name}>
                <th scope="row" data-label="Name">{s.name}</th>
                <td data-label="State"><Badge state={s.state} /></td>
                <td data-label="GPUs">{s.gpus.join(', ') || '—'}</td>
                <td data-label="Size" className="num">
                  {s.current_mib > 0 && s.current_mib < s.vram_mib ? `${size(s.current_mib)} / ${size(s.vram_mib)}` : size(s.vram_mib)}
                </td>
                <td data-label="In flight" className="num">{s.in_flight}</td>
                <td data-label="Waiting" className="num">{s.waiting}</td>
                <td data-label="Listen">{s.listen}</td>
                <td data-label="Detail" className="wrap">{s.detail || '—'}</td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
    </Card>
  )
}
