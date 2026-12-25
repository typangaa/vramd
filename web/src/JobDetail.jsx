import { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react'
import { api, usePoll } from './api.js'
import { ENDED, canCancel, cleanLog, duration, formatCmd, size, time, vram } from './format.js'
import { Alert, Badge, CancelButton, CopyButton, Loaded, Meter, RelativeTime, useAction, useSecond } from './ui.jsx'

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
      <p className="back-link"><a href="#/jobs">← All jobs</a></p>
      <Alert>{action.error}</Alert>
      <Loaded poll={poll} cards={1} hideBanner={hideBanner}>
        {(job) => (
          <>
            <header className="detail-head">
              <div>
                <h1 className="detail-title">Job <span className="mono">{id}</span> <Badge state={job.state} /></h1>
                <p className="wrap lead">{job.name}</p>
              </div>
              {canCancel(job) && (
                <div className="detail-actions">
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
              <p className="muted">
                Part of array <span className="mono">{job.array_id}</span>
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
    <section className="card timeline-card" aria-label="Job timeline">
      <ol className="timeline">
        <li className="timeline-step">
          <span className="timeline-label">Submitted</span>
          <RelativeTime ts={job.submitted_at} />
          <span className="muted">{time(job.submitted_at)}</span>
        </li>
        <li className="timeline-step">
          <span className="timeline-label">{job.started_at ? 'Started' : 'Expected start'}</span>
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
        <li className="timeline-step">
          <span className="timeline-label">{job.ended_at ? 'Ended' : 'Status'}</span>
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
          <p className="muted time-limit-none">Time limit <span className="mono">{duration(job.time_limit_s)}</span></p>
        )
      ) : (
        <p className="muted time-limit-none">No time limit</p>
      )}
    </section>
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
  ]
  return (
    <dl className="facts card">
      {facts.map(([name, value]) => <div key={name}><dt>{name}</dt><dd className="mono">{value}</dd></div>)}
      <div className="full">
        <dt>Command</dt>
        <dd className="cmd-row">
          <code className="wrap">{cmdText || '—'}</code>
          {cmdText && <CopyButton text={cmdText} toast="Copied command" />}
        </dd>
      </div>
      <div className="full"><dt>Directory</dt><dd><code className="wrap">{job.cwd || '—'}</code></dd></div>
    </dl>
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
    <section className="log-section">
      <div className="log-head">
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

      <div className="log-toolbar">
        <div className="log-search">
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
              <span className="muted mono match-count" role="status">
                {matches.length ? `${safeActive + 1} / ${matches.length}` : '0 matches'}
              </span>
              <button type="button" className="btn-sm" disabled={!matches.length} onClick={() => stepMatch(-1)}>Prev</button>
              <button type="button" className="btn-sm" disabled={!matches.length} onClick={() => stepMatch(1)}>Next</button>
            </>
          )}
        </div>
        <div className="log-actions">
          <button type="button" className="btn-sm" aria-pressed={follow} onClick={() => setFollow((f) => !f)}>
            Follow: {follow ? 'On' : 'Off'}
          </button>
          <button type="button" className="btn-sm" onClick={jumpEnd}>Jump to end</button>
          <button type="button" className="btn-sm" aria-pressed={wrap} onClick={() => setWrap((w) => !w)}>
            Wrap: {wrap ? 'On' : 'Off'}
          </button>
          <CopyButton text={cleaned} label="Copy" toast="Copied log" disabled={!cleaned} />
          <button type="button" className="btn-sm" disabled={!cleaned} onClick={download}>Download</button>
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
