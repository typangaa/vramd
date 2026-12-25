import { useEffect, useLayoutEffect, useRef, useState } from 'react'
import { api, usePoll } from './api.js'
import { ENDED, canCancel, cleanLog, duration, size, time, vram } from './format.js'
import { Alert, Badge, CancelButton, Loaded, useAction } from './ui.jsx'

const LOG_LIMIT = 200_000

const quote = (arg) => (/^[\w@%+=:,./-]+$/.test(arg) ? arg : `'${arg.replaceAll("'", `'\\''`)}'`)

function detailLabel(state) {
  if (state === 'queued') return 'Waiting because'
  return state === 'running' ? 'Warning' : 'Ended because'
}

export default function JobDetail({ id }) {
  const path = `jobs/${encodeURIComponent(id)}`
  const poll = usePoll(path, 2000, (job) => ENDED.includes(job.state))
  const action = useAction(poll.refresh)

  return (
    <>
      <p><a href="#/jobs">← All jobs</a></p>
      <h1>Job {id}</h1>
      <Alert>{action.error}</Alert>
      <Loaded poll={poll}>
        {(job) => (
          <>
            <p className="wrap lead"><Badge state={job.state} /> {job.name}</p>
            {job.detail && (
              <p className="notice wrap">
                <strong>{detailLabel(job.state)}:</strong> {job.detail}
              </p>
            )}
            {canCancel(job) && (
              <div>
                <CancelButton job={job} action={action} />{' '}
                {job.array_id && <CancelButton job={job} action={action} array />}
              </div>
            )}
            <Facts job={job} />
            {job.kind === 'submit' && <Log path={`${path}/log`} />}
          </>
        )}
      </Loaded>
    </>
  )
}

function Facts({ job }) {
  const end = job.ended_at ?? Date.now() / 1000
  const facts = [
    ['User', job.user],
    ['Kind', `${job.kind}, ${job.class}`],
    ...(job.array_id ? [['Array', job.array_id]] : []),
    ['GPUs', job.gpus.join(', ') || '—'],
    ['VRAM', vram(job)],
    ['RAM', size(job.ram_mib)],
    ['CPUs', job.cpus],
    ['Submitted', time(job.submitted_at)],
    ...(job.estimated_start_at ? [['Expected start', time(job.estimated_start_at)]] : []),
    ['Started', time(job.started_at)],
    ['Ended', time(job.ended_at)],
    ['Run time', job.started_at ? duration(Math.max(end - job.started_at, 0)) : '—'],
    ['Time limit', job.time_limit_s ? duration(job.time_limit_s) : 'none'],
  ]
  return (
    <dl className="facts card">
      {facts.map(([name, value]) => <div key={name}><dt>{name}</dt><dd>{value}</dd></div>)}
      <div className="full"><dt>Command</dt><dd><code>{job.cmd.map(quote).join(' ') || '—'}</code></dd></div>
      <div className="full"><dt>Directory</dt><dd><code>{job.cwd || '—'}</code></dd></div>
    </dl>
  )
}

// Follows the log until eof, keeping only the newest LOG_LIMIT characters.
function useLog(path) {
  const [log, setLog] = useState({ text: '', eof: false, error: null })
  useEffect(() => {
    const abort = new AbortController()
    let timer
    let offset = null
    let text = ''
    const next = async () => {
      if (document.hidden) {
        timer = setTimeout(next, 1000)
        return
      }
      let wait = 1500
      try {
        const chunk = await api(offset === null ? path : `${path}?offset=${offset}`, { signal: abort.signal })
        if (abort.signal.aborted) return
        // A large step in bytes means there is more waiting.
        if (offset !== null && chunk.next_offset - offset >= 32768) wait = 100
        offset = chunk.next_offset
        text = (text + chunk.data).slice(-LOG_LIMIT)
        setLog({ text, eof: chunk.eof, error: null })
        if (chunk.eof) return
      } catch (e) {
        if (abort.signal.aborted) return
        setLog((l) => ({ ...l, error: e.message }))
        wait = 5000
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

function Log({ path }) {
  const { text, eof, error } = useLog(path)
  const box = useRef(null)
  const follow = useRef(true)
  // Stick to the bottom unless the reader has scrolled up.
  useLayoutEffect(() => {
    if (follow.current) box.current.scrollTop = box.current.scrollHeight
  }, [text])
  const onScroll = () => {
    const el = box.current
    follow.current = el.scrollHeight - el.scrollTop - el.clientHeight < 20
  }
  return (
    <section>
      <h2>Log</h2>
      <p className="muted" role="status">{eof ? 'End of log.' : 'Following live output…'}</p>
      <Alert>{error}</Alert>
      <pre ref={box} onScroll={onScroll} tabIndex={0} aria-label="Job log">{cleanLog(text) || 'No output.'}</pre>
    </section>
  )
}
