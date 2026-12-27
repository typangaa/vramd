// Turns GET /api/timeline and job lists into what the lanes, charts and tables show. No React here.
import { useMemo } from 'react'
import { usePoll } from './api.js'
import { ENDED } from './format.js'

const COLORS = 7
// Less than this on a card is a desktop, not a program that needs the card.
const ON_CARD_MIB = 1024

export const isOurs = (kind) => kind === 'job' || kind === 'service'
export const KINDS = { job: 'Job', service: 'LLM server', outside: 'Outside vramd', other: 'Small programs and the system' }

// A program keeps its color for as long as the page is open. A new one gets the color that the fewest
// others have; `names` starts with what runs now, so that those differ first.
const colors = new Map()
function assignColors(names) {
  const used = new Array(COLORS).fill(0)
  const all = [...new Set(names)]
  for (const name of all) if (colors.has(name)) used[colors.get(name)] += 1
  for (const name of all) {
    if (colors.has(name)) continue
    const n = used.indexOf(Math.min(...used))
    used[n] += 1
    colors.set(name, n)
  }
}
const colorOf = (name) => `var(--p${colors.get(name)})`

const add = (a, b) => a.map((v, i) => (v == null ? null : v + (b[i] ?? 0)))
const total = (mibByCard) => Object.values(mibByCard).reduce((n, v) => n + v, 0)

// The newest step may not have been measured yet: it is still what the one before was.
function fillLast(values) {
  if (values?.length > 1 && values.at(-1) == null) return [...values.slice(0, -1), values.at(-2)]
  return values
}

// The runs of steps for which `on(step)` holds, as [first, after last].
function stretches(steps, on) {
  const out = []
  for (let i = 0; i < steps; i++) {
    if (!on(i)) continue
    if (out.at(-1)?.[1] === i) out.at(-1)[1] = i + 1
    else out.push([i, i + 1])
  }
  return out
}

export function model(t, jobs, nowSec, hours) {
  const from = nowSec - hours * 3600
  const programs = t.programs.map((p) => ({
    ...p,
    ram: fillLast(p.ram_mib),
    cpu: fillLast(p.cpu_milli)?.map((v) => v && v / 1000),
    cards: Object.fromEntries(Object.entries(p.vram_mib).map(([g, v]) => [g, fillLast(v)])),
  }))
  for (const p of programs) p.vram = Object.values(p.cards).reduce((a, b) => (a ? add(a, b) : b), null)

  assignColors([
    ...programs.filter((p) => p.kind === 'service').map((p) => p.name),
    ...t.now.filter((p) => p.kind === 'job').map((p) => p.name),
    ...programs.filter((p) => p.kind === 'job').map((p) => p.name),
    ...jobs.map((j) => j.name),
  ])
  const color = (p) => (isOurs(p.kind) ? colorOf(p.name) : p.kind === 'other' ? 'var(--other)' : 'var(--outside)')

  const now = t.now.map((p) => ({
    kind: p.kind, name: p.name, job: p.job, color: color(p), cards: p.vram_mib,
    vram: total(p.vram_mib), ram: p.ram_mib, cpu: p.cpu_milli / 1000,
  }))

  // What ran when. Jobs are known exactly, everything else by its samples.
  const runs = jobs.filter((j) => j.started_at && (j.ended_at ?? nowSec) > from).map((j) => {
    const live = !ENDED.includes(j.state)
    const seen = live ? now.find((p) => p.job?.id === j.id) : null
    return {
      key: `job ${j.id}`, kind: 'job', name: j.name, job: j, color: colorOf(j.name), cards: j.gpus, live,
      start: j.started_at, end: j.ended_at ?? nowSec, state: j.state,
      vram: seen?.vram ?? j.peak?.peak_vram_mib, ram: seen?.ram ?? j.peak?.peak_ram_mib, cpu: seen?.cpu,
      peak: j.peak, cpuHours: j.peak && j.peak.cpu_ms / 3600000,
      mustEnd: live && j.time_limit_s ? j.started_at + j.time_limit_s : null,
    }
  })
  for (const p of programs.filter((x) => x.kind !== 'job')) {
    const held = (i) => Object.keys(p.cards).filter((g) => p.cards[g][i] >= ON_CARD_MIB)
    const on = p.kind === 'service' ? (i) => p.vram?.[i] || p.ram?.[i] || p.cpu?.[i] : (i) => held(i).length
    for (const [a, b] of stretches(t.steps, on)) {
      const part = (values) => (values ?? []).slice(a, b)
      const seen = b === t.steps ? now.find((x) => x.kind === p.kind && x.name === p.name) : null
      const start = Math.max(t.since + a * t.step, from)
      const end = Math.min(t.since + b * t.step, nowSec)
      if (end <= start) continue
      const peak = { peak_vram_mib: Math.max(0, ...part(p.vram)), peak_ram_mib: Math.max(0, ...part(p.ram)) }
      runs.push({
        key: `${p.kind} ${p.name} ${b === t.steps ? 'now' : a}`, kind: p.kind, name: p.name, color: color(p), start, end, peak,
        live: Boolean(seen), state: seen ? 'running' : 'stopped',
        cards: [...new Set(Array.from({ length: b - a }, (_, i) => held(a + i)).flat())].map(Number).sort(),
        vram: seen?.vram ?? peak.peak_vram_mib, ram: seen?.ram ?? peak.peak_ram_mib,
        cpu: seen?.cpu, cpuHours: part(p.cpu).reduce((n, v) => n + v, 0) * t.step / 3600,
      })
    }
  }
  runs.sort((a, b) => b.start - a.start)

  // Bottom to top: what is outside vramd, servers, jobs.
  const order = ['other', 'outside', 'service', 'job']
  const bands = programs.map((p) => ({ ...p, color: color(p) }))
    .sort((a, b) => order.indexOf(a.kind) - order.indexOf(b.kind) || a.name.localeCompare(b.name))
  return { from, now, runs, bands, since: t.since, step: t.step, steps: t.steps, measuredAt: t.measured_at, nowSec }
}

export function useTimeline(hours, nowSec) {
  const timeline = usePoll(`timeline?hours=${hours}`, 30000)
  const recent = usePoll('jobs?limit=200', 5000)
  // A job can run for longer than the newest 200 take.
  const running = usePoll('jobs?state=running&limit=200', 3000)
  const data = useMemo(() => {
    if (!timeline.data || !recent.data || !running.data) return null
    const jobs = new Map([...recent.data.jobs, ...running.data.jobs].map((j) => [j.id, j]))
    return { ...model(timeline.data, [...jobs.values()], nowSec, hours), more: Boolean(recent.data.next_before) }
  }, [timeline.data, recent.data, running.data, nowSec, hours])
  const failed = [timeline, recent, running].find((p) => p.error)
  const refresh = () => { timeline.refresh(); recent.refresh(); running.refresh() }
  return { ...timeline, data, error: failed?.error ?? null, updatedAt: (failed ?? timeline).updatedAt, retrying: Boolean(failed?.retrying), refresh, running }
}

// Puts what overlaps in time on rows of its own.
export function rows(runs) {
  const ends = []
  const placed = [...runs].sort((a, b) => a.start - b.start).map((run) => {
    let row = ends.findIndex((end) => end <= run.start)
    if (row < 0) row = ends.length
    ends[row] = run.end
    return { run, row }
  })
  return { placed, count: Math.max(ends.length, 1) }
}

// The outlines of a stacked area chart in a box of 1000 x 100, from the back to the front: each reaches
// down to the axis, so that no gaps show between them.
export function areas(m, values, max, until = m.nowSec) {
  const x = (i) => (Math.max(0, Math.min(m.since + i * m.step, until) - m.from) / (until - m.from) * 1000).toFixed(1)
  const sum = new Array(m.steps).fill(0)
  const out = []
  for (const band of m.bands) {
    const line = values(band)
    if (!line?.some(Boolean)) continue
    let d = ''
    for (const [a, b] of stretches(m.steps, (i) => line[i] != null)) {
      const y = (i) => (100 - Math.min((sum[i] + line[i]) / max, 1) * 100).toFixed(1)
      d += `M${x(a)} 100`
      for (let i = a; i < b; i++) d += `L${x(i)} ${y(i)}`
      d += `L${x(b)} ${y(b - 1)}L${x(b)} 100Z`
    }
    line.forEach((v, i) => { sum[i] += v ?? 0 })
    out.unshift({ key: `${band.kind} ${band.name}`, d, color: band.color })
  }
  return out
}

// Whole local hours between two times, as Unix seconds.
export function hourMarks(from, to, every) {
  const at = new Date(from * 1000)
  at.setMinutes(0, 0, 0)
  const out = []
  for (at.setHours(at.getHours() - (at.getHours() % every)); at / 1000 < to; at.setHours(at.getHours() + every)) {
    if (at / 1000 > from) out.push(at / 1000)
  }
  return out
}
