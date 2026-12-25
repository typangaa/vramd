import { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react'
import { api, usePoll } from './api.js'
import { ENDED, canCancel, cleanLog, duration, formatCmd, size, time, vram } from './format.js'
import { EditButton, ParkButton } from './EditJob.jsx'
import { Badge, Button, Card } from './shadcn.jsx'
import { Alert, CancelButton, CopyButton, Loaded, Meter, RelativeTime, useAction, useSecond } from './ui.jsx'

const LOG_LIMIT = 200_000
const MAX_MARKS = 200
const ENCODER = new TextEncoder()
const escapeRe = (s) => s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')

function detailLabel(state) {
  if (state === 'queued') return 'Waiting because'
  if (state === 'stopping') return 'Stopping because'
  return state === 'running' ? 'Warning' : 'Ended because'
}

export default function JobDetail({ id, hideBanner = false }) {
  const path = `jobs/${encodeURIComponent(id)}`
  const poll = usePoll(path, 2000, (job) => ENDED.includes(job.state))
  const action = useAction(poll.refresh)

  return (
    <>
      <p className="mb-3"><a href="#/jobs">← All jobs</a></p>
      <Alert>{action.error}</Alert>
      <Loaded poll={poll} hideBanner={hideBanner}>
        {(job) => (
          <>
            <header className="mb-4 flex flex-wrap items-start justify-between gap-3">
              <div>
                <h1 className="mb-1 flex flex-wrap items-center gap-2.5">Job <span>{id}</span> <Badge state={job.parked ? 'parked' : job.state} /></h1>
                <p className="wrap lead">{job.name}</p>
              </div>
              {canCancel(job) && (
                <div className="flex flex-wrap gap-2">
                  {job.state === 'queued' && (
                    <>
                      <EditButton job={job} after={poll.refresh} />
                      <ParkButton job={job} action={action} />
                      {job.array_id && <ParkButton job={job} action={action} array />}
                    </>
                  )}
                  <CancelButton job={job} action={action} />
                  {job.array_id && <CancelButton job={job} action={action} array />}
                </div>
              )}
            </header>

            {job.detail && (
              <p className="notice wrap">
                <strong>{detailLabel(job.state)}:</strong> {job.detail}
              </p>
            )}

            {job.array_id && (
              <p className="muted mb-4">
                Part of array <span>{job.array_id}</span>
                {job.id !== job.array_id && <> · <a href={`#/jobs/${encodeURIComponent(job.array_id)}`}>First task ({job.array_id})</a></>}
                . {canCancel(job) ? 'Use Cancel array to stop all unfinished tasks.' : 'Each array task has its own numeric id.'}
              </p>
            )}

            <Timeline job={job} />
            <Facts job={job} />
            {job.kind === 'submit'
              ? <Log path={`${path}/log`} jobId={job.id} />
              : <p className="muted">Logs are stored only for submitted jobs.</p>}
          </>
        )}
      </Loaded>
    </>
  )
}

function Timeline({ job }) {
  const nowSec = useSecond(Boolean(job.started_at && !job.ended_at))
  const elapsed = job.started_at ? Math.max((job.ended_at ?? nowSec) - job.started_at, 0) : 0

  return (
    <Card className="timeline-card mb-4" aria-label="Job timeline">
      <ol className="grid grid-cols-[repeat(auto-fit,minmax(min(180px,100%),1fr))] gap-4">
        <li className="grid content-start">
          <span className="text-[13px] text-muted-foreground">Submitted</span>
          <RelativeTime ts={job.submitted_at} />
          <span className="muted">{time(job.submitted_at)}</span>
        </li>
        <li className="grid content-start">
          <span className="text-[13px] text-muted-foreground">{job.started_at ? 'Started' : 'Expected start'}</span>
          {job.started_at ? (
            <>
              <RelativeTime ts={job.started_at} />
              <span className="muted">{time(job.started_at)}</span>
            </>
          ) : job.estimated_start_at ? (
            <>
              <RelativeTime ts={job.estimated_start_at} />
              <span className="muted">{time(job.estimated_start_at)}</span>
            </>
          ) : (
            <span className="muted">{ENDED.includes(job.state) ? 'Did not start' : 'No estimate'}</span>
          )}
        </li>
        <li className="grid content-start">
          <span className="text-[13px] text-muted-foreground">{job.ended_at ? 'Ended' : 'Status'}</span>
          {job.ended_at ? (
            <>
              <RelativeTime ts={job.ended_at} />
              <span className="muted">{time(job.ended_at)}</span>
            </>
          ) : (
            <span className="muted">{job.started_at ? `${job.state === 'stopping' ? 'Stopping' : 'Running'} (${duration(elapsed)})` : job.state}</span>
          )}
        </li>
      </ol>
      {job.time_limit_s ? (
        job.started_at ? (
          <Meter
            label="Time used"
            value={elapsed}
            max={job.time_limit_s}
            text={`${duration(elapsed)} of ${duration(job.time_limit_s)}`}
            tone={elapsed >= job.time_limit_s ? 'danger' : elapsed >= job.time_limit_s * 0.85 ? 'warn' : undefined}
          />
        ) : (
          <p className="muted mt-4">Time limit <span>{duration(job.time_limit_s)}</span></p>
        )
      ) : (
        <p className="muted mt-4">No time limit</p>
      )}
    </Card>
  )
}

function Facts({ job }) {
  const cmdText = formatCmd(job.cmd)
  const facts = [
    ['User', job.user],
    ['Kind', `${job.kind}, ${job.class}`],
    ...(job.array_id ? [['Array', job.array_id]] : []),
    ['Cards', job.gpus.join(', ') || '—'],
    ['VRAM', vram(job)],
    ['RAM', size(job.ram_mib)],
    ['CPUs', job.cpus],
    ['Priority', job.priority],
    ...(job.peak ? [
      ['Peak VRAM', size(job.peak.peak_vram_mib)],
      ['Peak RAM', size(job.peak.peak_ram_mib)],
      ['CPU time', duration(job.peak.cpu_ms / 1000)],
    ] : []),
  ]
  return (
    <Card><dl className="facts">
      {facts.map(([name, value]) => <div key={name}><dt>{name}</dt><dd>{value}</dd></div>)}
      <div className="full">
        <dt>Command</dt>
        <dd className="flex flex-wrap items-start justify-between gap-2">
          <code className="wrap">{cmdText || '—'}</code>
          {cmdText && <CopyButton text={cmdText} toast="Copied command" />}
        </dd>
      </div>
      <div className="full"><dt>Directory</dt><dd><code className="wrap">{job.cwd || '—'}</code></dd></div>
    </dl></Card>
  )
}

// Follows the log until eof, keeping only the newest LOG_LIMIT characters.
function useLog(path) {
  const [log, setLog] = useState({ text: '', eof: false, error: null, truncated: false })
  useEffect(() => {
    const abort = new AbortController()
    let timer
    let offset = null
    let text = ''
    let truncated = false
    let failures = 0
    const next = async () => {
      if (document.hidden) {
        timer = setTimeout(next, 1000)
        return
      }
      let wait = 1500
      try {
        const chunk = await api(offset === null ? path : `${path}?offset=${offset}`, { signal: abort.signal })
        if (abort.signal.aborted) return
        failures = 0
        if (offset === null && chunk.next_offset > ENCODER.encode(chunk.data).length) truncated = true
        // A large step in bytes means there is more waiting.
        if (offset !== null && chunk.next_offset - offset >= 32768) wait = 100
        offset = chunk.next_offset
        const combined = text + chunk.data
        if (combined.length > LOG_LIMIT) {
          truncated = true
          text = combined.slice(-LOG_LIMIT)
        } else {
          text = combined
        }
        setLog({ text, eof: chunk.eof, error: null, truncated })
        if (chunk.eof) return
      } catch (e) {
        if (abort.signal.aborted) return
        setLog((l) => ({ ...l, error: e.message }))
        if (e.status === 401 || e.status === 404) return
        failures += 1
        wait = Math.min(2000 * 2 ** (failures - 1), 15000)
      }
      timer = setTimeout(next, wait)
    }
    next()
    return () => {
      abort.abort()
      clearTimeout(timer)
    }
  }, [path])
  return log
}

function Log({ path, jobId }) {
  const { text, eof, error, truncated } = useLog(path)
  const [follow, setFollow] = useState(true)
  const [wrap, setWrap] = useState(true)
  const [search, setSearch] = useState('')
  const [active, setActive] = useState(0)
  const box = useRef(null)
  const activeRef = useRef(null)
  const followRef = useRef(true)
  followRef.current = follow

  const cleaned = useMemo(() => cleanLog(text), [text])
  const needle = search.trim()

  const matches = useMemo(() => {
    if (!needle || !cleaned) return []
    const re = new RegExp(escapeRe(needle), 'gi')
    const out = []
    let m
    while ((m = re.exec(cleaned)) !== null) {
      out.push([m.index, m[0].length])
      if (!m[0].length) re.lastIndex += 1
    }
    return out
  }, [cleaned, needle])

  const safeActive = matches.length ? active % matches.length : 0

  useEffect(() => {
    setActive(0)
  }, [needle])

  // Stick to the bottom unless the reader has scrolled up.
  useLayoutEffect(() => {
    if (followRef.current && box.current) box.current.scrollTop = box.current.scrollHeight
  }, [cleaned])

  useEffect(() => {
    if (needle && activeRef.current) {
      activeRef.current.scrollIntoView({ block: 'center' })
    }
  }, [safeActive, needle])

  const onScroll = () => {
    const el = box.current
    if (!el) return
    const atBottom = el.scrollHeight - el.scrollTop - el.clientHeight < 20
    if (!atBottom && followRef.current) setFollow(false)
    else if (atBottom && !followRef.current) setFollow(true)
  }

  const jumpEnd = () => {
    setFollow(true)
    if (box.current) box.current.scrollTop = box.current.scrollHeight
  }

  const stepMatch = (delta) => {
    if (!matches.length) return
    setFollow(false)
    setActive((i) => (i + delta + matches.length) % matches.length)
  }

  const download = () => {
    const blob = new Blob([cleaned], { type: 'text/plain;charset=utf-8' })
    const url = URL.createObjectURL(blob)
    const a = document.createElement('a')
    a.href = url
    a.download = `vramd-job-${jobId}.log`
    a.click()
    URL.revokeObjectURL(url)
  }

  const rendered = useMemo(() => {
    if (!cleaned) return 'No output.'
    if (!needle || !matches.length) return cleaned
    const half = Math.floor(MAX_MARKS / 2)
    let start = Math.max(0, safeActive - half)
    const end = Math.min(matches.length, start + MAX_MARKS)
    start = Math.max(0, end - MAX_MARKS)
    const parts = []
    let cursor = 0
    for (let i = start; i < end; i++) {
      const [pos, len] = matches[i]
      if (pos > cursor) parts.push(cleaned.slice(cursor, pos))
      const isActive = i === safeActive
      parts.push(
        <mark key={pos} ref={isActive ? activeRef : null} className={isActive ? 'match-active' : undefined}>
          {cleaned.slice(pos, pos + len)}
        </mark>,
      )
      cursor = pos + len
    }
    if (cursor < cleaned.length) parts.push(cleaned.slice(cursor))
    return parts
  }, [cleaned, needle, matches, safeActive])

  return (
    <section className="mt-6">
      <div className="mb-2 flex flex-wrap items-baseline justify-between gap-2">
        <h2>Log</h2>
        <span className="muted" role="status">
          {eof ? 'End of log.' : follow ? 'Following live output…' : 'Follow paused.'}
        </span>
      </div>

      {truncated && (
        <p className="notice">
          Showing only the last part of the log. Download includes only what is loaded.
        </p>
      )}
      <Alert>{error}</Alert>

      <div className="mb-2 flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-1.5">
          <label className="sr-only" htmlFor="log-search">Search loaded log</label>
          <input
            id="log-search"
            type="search"
            placeholder="Search log…"
            value={search}
            onChange={(e) => setSearch(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === 'Enter') {
                e.preventDefault()
                stepMatch(e.shiftKey ? -1 : 1)
              }
            }}
          />
          {needle && (
            <>
              <span className="muted match-count" role="status">
                {matches.length ? `${safeActive + 1} / ${matches.length}` : '0 matches'}
              </span>
              <Button size="sm" disabled={!matches.length} onClick={() => stepMatch(-1)}>Prev</Button>
              <Button size="sm" disabled={!matches.length} onClick={() => stepMatch(1)}>Next</Button>
            </>
          )}
        </div>
        <div className="flex flex-wrap items-center gap-1.5">
          <Button size="sm" aria-pressed={follow} onClick={() => setFollow((f) => !f)}>
            Follow: {follow ? 'On' : 'Off'}
          </Button>
          <Button size="sm" onClick={jumpEnd}>Jump to end</Button>
          <Button size="sm" aria-pressed={wrap} onClick={() => setWrap((w) => !w)}>
            Wrap: {wrap ? 'On' : 'Off'}
          </Button>
          <CopyButton text={cleaned} label="Copy" toast="Copied log" disabled={!cleaned} />
          <Button size="sm" disabled={!cleaned} onClick={download}>Download</Button>
        </div>
      </div>

      <pre
        ref={box}
        className={`log-box${wrap ? '' : ' log-nowrap'}`}
        onScroll={onScroll}
        tabIndex={0}
        aria-label="Job log"
      >
        {rendered}
      </pre>
    </section>
  )
}
