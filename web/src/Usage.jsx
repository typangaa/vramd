import { useState } from 'react'
import { Search } from 'lucide-react'
import { Areas, Axis, Swatch, useWidth } from './charts.jsx'
import { cores, duration, held, hm, size } from './format.js'
import PerDay from './PerDay.jsx'
import { Badge, Card, Choice, Table, Tabs, TabsContent, TabsList } from './shadcn.jsx'
import { KINDS, isOurs, useTimeline } from './timeline.js'
import { Loaded, useNow } from './ui.jsx'

const RANGES = [['6', '6 hours'], ['24', '24 hours'], ['168', '7 days']]
const TABS = [['now', 'Using now'], ['log', 'History log'], ['days', 'Per day']]
const METRICS = [['vram', 'VRAM'], ['ram', 'RAM'], ['cpu', 'CPU']]
const TIP = 8

// The range and the tab are in the URL, so back and forward work.
export default function Usage({ admin, query, hideBanner = false, status }) {
  const hours = RANGES.find(([h]) => h === query.get('hours'))?.[0] ?? '24'
  const tab = query.has('days') ? 'days' : TABS.find(([t]) => t === query.get('tab'))?.[0] ?? 'now'
  const go = (h, t) => { location.hash = `#/usage?${new URLSearchParams({ hours: h, ...(t === 'days' ? { days: 30 } : { tab: t }) })}` }
  const timeline = useTimeline(Number(hours), useNow())
  const poll = { ...timeline, data: status.data && timeline.data, error: timeline.error ?? (status.data ? null : status.error) }

  return (
    <>
      <div className="mb-4 flex flex-wrap items-center justify-between gap-3">
        <div>
          <h1>Usage</h1>
          <p className="muted">What each program held, measured once a minute</p>
        </div>
        <Choice value={hours} onChange={(h) => go(h, tab)} options={RANGES} aria-label="Time range" />
      </div>
      <Loaded poll={poll} hideBanner={hideBanner}>
        {(t) => (
          <div className="grid gap-4">
            <ByProgram t={t} s={status.data} />
            <Card>
              <Tabs value={tab} onValueChange={(next) => go(hours, next)}>
                <TabsList tabs={TABS} aria-label="Tables" />
                <TabsContent value="now"><Now t={t} admin={admin} /></TabsContent>
                <TabsContent value="log"><Log t={t} /></TabsContent>
                <TabsContent value="days"><PerDay admin={admin} query={query} /></TabsContent>
              </Tabs>
            </Card>
          </div>
        )}
      </Loaded>
    </>
  )
}

function ByProgram({ t, s }) {
  const [metric, setMetric] = useState('ram')
  const [at, setAt] = useState(null) // the step that is pointed at
  const [ref, width] = useWidth()
  const cards = s.gpus.reduce((n, g) => n + g.total_mib, 0)
  const [max, format] = { vram: [cards, size], ram: [s.ram_total_mib, size], cpu: [s.cpus, cores] }[metric]
  const name = METRICS.find(([m]) => m === metric)[1]

  const first = Math.max(0, Math.floor((t.from - t.since) / t.step))
  const last = Math.min(t.steps - 1, Math.floor((t.nowSec - t.since) / t.step))
  const step = at == null ? null : Math.max(first, Math.min(at, last))
  const x = step == null ? 0 : Math.max(0, Math.min(((t.since + (step + 0.5) * t.step - t.from) / (t.nowSec - t.from)) * width, width))
  const point = (e) => {
    const box = e.currentTarget.getBoundingClientRect()
    setAt(Math.floor((t.from + (e.clientX - box.left) / box.width * (t.nowSec - t.from) - t.since) / t.step))
  }
  const key = (e) => {
    const by = { ArrowLeft: -1, ArrowRight: 1, PageUp: -12, PageDown: 12 }[e.key]
    if (by) setAt((step ?? last) + by)
    else if (e.key === 'Home') setAt(first)
    else if (e.key === 'End') setAt(last)
    else return
    e.preventDefault()
  }
  const here = step == null ? [] : t.bands.map((b) => ({ ...b, value: b[metric]?.[step] })).filter((b) => b.value > 0).sort((a, b) => b.value - a.value)
  const sum = here.reduce((n, b) => n + b.value, 0)
  const measured = step != null && t.bands.some((b) => b[metric]?.[step] != null)

  return (
    <Card>
      <div className="mb-3.5 flex flex-wrap items-center justify-between gap-2.5">
        <div>
          <h2>{name} by program</h2>
          <p className="muted">Full height is {metric === 'cpu' ? `${max} cores` : size(max)}</p>
        </div>
        <Choice value={metric} onChange={setMetric} options={METRICS} aria-label="Resource" />
      </div>
      <div ref={ref} role="slider" tabIndex={0} aria-label="Point in time" aria-valuemin={first} aria-valuemax={last} aria-valuenow={step ?? last}
        aria-valuetext={step == null ? 'now' : `${hm(t.since + step * t.step)}: ${format(sum)}. ${here.slice(0, TIP).map((b) => `${b.name} ${format(b.value)}`).join(', ')}`}
        className="usage-chart relative h-64 cursor-crosshair touch-pan-y border-y"
        onPointerMove={point} onPointerDown={point} onPointerLeave={(e) => e.pointerType === 'mouse' && setAt(null)} onKeyDown={key} onBlur={() => setAt(null)}>
        <div aria-hidden="true" className="absolute inset-x-0 top-1/2 border-t" />
        <Areas data={t} values={(b) => b[metric]} max={max} label={`${name} by program over time`} />
        {!t.measuredAt && <p className="muted absolute inset-0 grid place-content-center">Nothing measured yet. The first values come within a minute.</p>}
        {step != null && (
          <>
            <div aria-hidden="true" className="absolute inset-y-0 w-px bg-foreground" style={{ left: x }} />
            <div className="tip pointer-events-none absolute top-2.5 z-10 grid w-56 grid-cols-[minmax(0,1fr)] gap-0.5 rounded-lg border bg-card p-3 text-[13px] shadow-lg"
              style={{ left: x > width / 2 ? Math.max(x - 234, 0) : Math.min(x + 10, width - 224) }}>
              <strong>{hm(t.since + step * t.step)}{measured ? `, ${format(sum)}` : ''}</strong>
              {!measured && <span className="muted">Not measured</span>}
              {here.slice(0, TIP).map((b) => (
                <span key={`${b.kind} ${b.name}`} className="flex items-center gap-2">
                  <Swatch color={b.color} /><span className="truncate">{b.name}</span><span className="ml-auto font-medium whitespace-nowrap">{format(b.value)}</span>
                </span>
              ))}
              {here.length > TIP && <span className="muted">and {here.length - TIP} more</span>}
            </div>
          </>
        )}
      </div>
      <div className="pt-1.5"><Axis from={t.from} to={t.nowSec} now={t.nowSec} width={width} /></div>
    </Card>
  )
}

const Program = ({ p, sub }) => (
  <span className="flex items-center gap-2.5">
    <Swatch color={p.color} />
    <span className="min-w-0">
      <span className="wrap block max-w-72">{p.name}</span>
      {sub && <span className="muted block text-[13px] font-normal">{sub}</span>}
    </span>
  </span>
)

const gpus = (list) => (list.length ? `GPU ${list.join(', ')}` : 'No card')

function Now({ t, admin }) {
  const order = (p) => (isOurs(p.kind) ? 0 : p.kind === 'outside' ? 1 : 2)
  const list = [...t.now].sort((a, b) => order(a) - order(b) || b.vram + b.ram - a.vram - a.ram)
  const since = (p) => t.runs.find((r) => r.live && (p.job ? r.job?.id === p.job.id : r.kind === p.kind && r.name === p.name && p.kind === 'service'))
  return (
    <>
      <Table label="Programs using the machine now" className="mt-2 min-w-[680px]">
        <thead>
          <tr><th>Program</th><th>Card</th><th className="num">VRAM</th><th className="num">RAM</th><th className="num">CPU in use</th><th>Running for</th></tr>
        </thead>
        <tbody>
          {list.map((p) => {
            const run = since(p)
            const what = p.kind === 'other' && !admin ? 'Everything that is not yours' : `${KINDS[p.kind]}${p.job ? ` ${p.job.id} of ${p.job.user}` : ''}`
            return (
              <tr key={`${p.kind} ${p.name} ${p.job?.id}`}>
                <th scope="row"><Program p={p} sub={what} /></th>
                <td>{gpus(Object.keys(p.cards))}</td>
                <td className="num">{held(p.vram)}</td>
                <td className="num">{held(p.ram)}</td>
                <td className="num">{cores(p.cpu)}</td>
                <td>{run ? `${run.job || run.start > t.from ? '' : 'over '}${duration(run.end - run.start)}` : <span className="muted">Not tracked</span>}</td>
              </tr>
            )
          })}
        </tbody>
      </Table>
      <p className="muted mt-3 text-[13px]">
        {t.measuredAt ? `Measured at ${hm(t.measuredAt)}. ` : ''}RAM is what only that program holds; what programs share, and the system’s own, is under “Other programs”.
      </p>
    </>
  )
}

function Log({ t }) {
  const [find, setFind] = useState('')
  const needle = find.trim().toLowerCase()
  const list = t.runs.filter((r) => isOurs(r.kind))
    .filter((r) => `#${r.job?.id ?? ''} ${r.name} ${r.state} ${r.job?.user ?? KINDS.service} ${gpus(r.cards)}`.toLowerCase().includes(needle))
  return (
    <>
      <label className="relative mt-3 block w-72 max-w-full">
        <span className="sr-only">Find in the history log</span>
        <Search aria-hidden="true" className="absolute top-3 left-3 size-4 text-muted-foreground" />
        <input type="search" className="w-full pl-9!" placeholder="Find a job or program" value={find} onChange={(e) => setFind(e.target.value)} />
      </label>
      {!list.length ? <p className="muted mt-4" role="status">{needle ? 'Nothing matches.' : 'Nothing ran in this time.'}</p> : (
        <Table label="History log" className="mt-2 min-w-[900px]">
          <thead>
            <tr>
              <th>Job</th><th>Program</th><th>Started</th><th>Ran for</th><th>Card</th>
              <th className="num">Peak VRAM</th><th className="num">Peak RAM</th><th className="num">CPU-hours</th><th>Result</th>
            </tr>
          </thead>
          <tbody>
            {list.map((r) => (
              <tr key={r.key}>
                <td>{r.job ? <a href={`#/jobs/${encodeURIComponent(r.job.id)}`}>#{r.job.id}</a> : 'LLM server'}</td>
                <th scope="row"><Program p={r} /></th>
                <td className="nowrap">{r.job || r.start > t.from ? hm(r.start) : `before ${hm(r.start)}`}</td>
                <td className="nowrap">{duration(r.end - r.start)}</td>
                <td className="nowrap">{gpus(r.cards)}</td>
                <td className="num nowrap">{held(r.peak?.peak_vram_mib)}</td>
                <td className="num nowrap">{held(r.peak?.peak_ram_mib)}</td>
                <td className="num">{r.cpuHours?.toFixed(1) ?? '—'}</td>
                <td><Badge state={r.state} /></td>
              </tr>
            ))}
          </tbody>
        </Table>
      )}
      {t.more && <p className="muted mt-3 text-[13px]">Only the newest 200 jobs. <a href="#/jobs">All jobs</a></p>}
    </>
  )
}
