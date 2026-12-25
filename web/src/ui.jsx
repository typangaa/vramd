import { Component, createContext, useCallback, useContext, useEffect, useId, useRef, useState, useSyncExternalStore } from 'react'
import { api } from './api.js'
import { clockTime, fullTime, relativeTime, size } from './format.js'

const THEME_KEY = 'vramd-theme'
const THEMES = ['system', 'light', 'dark']

export function getTheme() {
  try {
    const saved = localStorage.getItem(THEME_KEY)
    return THEMES.includes(saved) ? saved : 'system'
  } catch {
    return 'system'
  }
}

export function applyTheme(mode) {
  const next = THEMES.includes(mode) ? mode : 'system'
  document.documentElement.dataset.theme = next
  try { localStorage.setItem(THEME_KEY, next) } catch { /* ignore storage errors */ }
  return next
}

export function initTheme() {
  document.documentElement.dataset.theme = getTheme()
}

export function Logo() {
  return (
    <span className="brand">
      <svg className="logo-mark" width="22" height="16" viewBox="0 0 22 16" aria-hidden="true">
        <rect x="0" y="1" width="22" height="6" rx="1.5" fill="currentColor" />
        <rect x="0" y="9" width="12" height="6" rx="1.5" className="logo-accent" />
        <rect x="14" y="9" width="8" height="6" rx="1.5" fill="currentColor" opacity="0.45" />
      </svg>
      <span>vramd</span>
    </span>
  )
}

export class ErrorBoundary extends Component {
  constructor(props) {
    super(props)
    this.state = { error: null }
  }

  static getDerivedStateFromError(error) {
    return { error }
  }

  render() {
    if (!this.state.error) return this.props.children
    return (
      <main className="signed-out">
        <div role="alert">
          <h1>Something went wrong</h1>
          <p className="muted wrap">{this.state.error.message || 'An unexpected error occurred.'}</p>
          <button type="button" onClick={() => location.reload()}>Reload</button>
        </div>
      </main>
    )
  }
}

const ToastCtx = createContext(() => {})
const useToast = () => useContext(ToastCtx)

export function ToastProvider({ children }) {
  const [items, setItems] = useState([])
  const seq = useRef(0)
  const timers = useRef(new Map())

  const dismiss = useCallback((id) => {
    clearTimeout(timers.current.get(id))
    timers.current.delete(id)
    setItems((list) => list.filter((item) => item.id !== id))
  }, [])

  const push = useCallback((text, tone = 'ok') => {
    const id = ++seq.current
    setItems((list) => [...list.slice(-3), { id, text, tone }])
    timers.current.set(id, setTimeout(() => dismiss(id), 4500))
  }, [dismiss])

  useEffect(() => () => {
    for (const t of timers.current.values()) clearTimeout(t)
  }, [])

  return (
    <ToastCtx.Provider value={push}>
      {children}
      <div className="toasts" role="status" aria-live="polite" aria-atomic="false">
        {items.map((t) => (
          <div key={t.id} className={`toast toast-${t.tone}`}>
            <span className="wrap">{t.text}</span>
            <button type="button" className="toast-close" aria-label="Dismiss notification" onClick={() => dismiss(t.id)}>×</button>
          </div>
        ))}
      </div>
    </ToastCtx.Provider>
  )
}

const NowCtx = createContext(Math.floor(Date.now() / 1000))
const useNow = () => useContext(NowCtx)

let secNow = Math.floor(Date.now() / 1000)
let secTimer = null
const secListeners = new Set()
const emitSec = () => {
  if (document.hidden) return
  secNow = Math.floor(Date.now() / 1000)
  for (const fn of secListeners) fn()
}
const subscribeSec = (fn) => {
  if (!secListeners.size) {
    secNow = Math.floor(Date.now() / 1000)
    secTimer = setInterval(emitSec, 1000)
    document.addEventListener('visibilitychange', emitSec)
  }
  secListeners.add(fn)
  return () => {
    secListeners.delete(fn)
    if (!secListeners.size) {
      clearInterval(secTimer)
      secTimer = null
      document.removeEventListener('visibilitychange', emitSec)
    }
  }
}
const noop = () => () => {}
const getSec = () => secNow
export const useSecond = (active = true) => useSyncExternalStore(active ? subscribeSec : noop, getSec)

export function NowProvider({ children }) {
  const [nowSec, setNowSec] = useState(() => Math.floor(Date.now() / 1000))
  useEffect(() => {
    const tick = () => { if (!document.hidden) setNowSec(Math.floor(Date.now() / 1000)) }
    const timer = setInterval(tick, 15000)
    document.addEventListener('visibilitychange', tick)
    return () => {
      clearInterval(timer)
      document.removeEventListener('visibilitychange', tick)
    }
  }, [])
  return <NowCtx.Provider value={nowSec}>{children}</NowCtx.Provider>
}

export function RelativeTime({ ts }) {
  const nowSec = useNow()
  if (ts == null) return '—'
  return <time dateTime={new Date(ts * 1000).toISOString()} title={fullTime(ts)}>{relativeTime(ts, nowSec)}</time>
}

export const Badge = ({ state, label = state }) => <span className={`badge badge-${state}`}>{label}</span>

export const Alert = ({ children }) => (children ? <p className="alert" role="alert">{children}</p> : null)

export function ConnectionBanner({ poll }) {
  if (!poll?.error || !poll?.data) return null
  const tail = poll.retrying ? ', trying again.' : '.'
  return (
    <p className="notice conn-banner" role="status">
      {poll.error.network
        ? 'Connection lost, showing data from '
        : `${poll.error.message} — showing data from `}
      <span className="mono">{clockTime(poll.updatedAt)}</span>{tail}
    </p>
  )
}

function Skeleton({ cards = 0, rows = 4 }) {
  return (
    <div className="skel-wrap" aria-busy="true">
      <span className="sr-only">Loading…</span>
      {cards > 0 ? (
        <div className="cards">
          {Array.from({ length: cards }, (_, i) => (
            <div key={i} className="card skel-card"><div className="skel skel-title" /><div className="skel skel-line" /></div>
          ))}
        </div>
      ) : Array.from({ length: rows }, (_, i) => <div key={i} className="skel skel-row" />)}
    </div>
  )
}

// Loading and error states shared by every polled view.
export function Loaded({ poll, cards = 0, rows = 4, hideBanner = false, children }) {
  if (poll.data) {
    return (
      <>
        {!hideBanner && <ConnectionBanner poll={poll} />}
        {children(poll.data)}
      </>
    )
  }
  if (poll.error) {
    return (
      <div className="load-error">
        <Alert>{poll.error.message}</Alert>
        <button type="button" onClick={poll.refresh}>Retry</button>
      </div>
    )
  }
  return <Skeleton cards={cards} rows={rows} />
}

export function Meter({ label, value, max, text, tone }) {
  const id = useId()
  const cls = tone ? `meter-${tone}` : undefined
  return (
    <div className="meter">
      <div className="meter-head"><label htmlFor={id}>{label}</label><span className="mono">{text}</span></div>
      <progress id={id} className={cls} value={Math.min(value, max)} max={max || 1}>{text}</progress>
    </div>
  )
}

export const MemoryMeter = ({ label, used, total }) => (
  <Meter label={label} value={used} max={total} text={`${size(used)} of ${size(total)}`} />
)

export function CopyButton({ text, label = 'Copy', toast: toastMsg, disabled = false }) {
  const [copied, setCopied] = useState(false)
  const toast = useToast()
  const timer = useRef(null)
  useEffect(() => () => clearTimeout(timer.current), [])

  if (!navigator.clipboard) return null
  const onCopy = () => {
    navigator.clipboard.writeText(text).then(() => {
      setCopied(true)
      if (toastMsg) toast(toastMsg)
      clearTimeout(timer.current)
      timer.current = setTimeout(() => setCopied(false), 1800)
    }, () => {
      toast('Could not copy to clipboard.', 'danger')
    })
  }
  return (
    <button type="button" className="btn-sm" disabled={disabled} onClick={onCopy}>
      {copied ? 'Copied' : label}
    </button>
  )
}

export function Confirm({ title, action, tone = 'danger', onConfirm, onClose, children }) {
  const ref = useRef(null)
  const titleId = useId()
  useEffect(() => { if (!ref.current.open) ref.current.showModal() }, [])
  return (
    <dialog ref={ref} aria-labelledby={titleId} onClose={onClose}>
      <h2 id={titleId}>{title}</h2>
      <div>{children}</div>
      <div className="actions">
        <button type="button" autoFocus onClick={() => ref.current.close()}>Back</button>
        <button type="button" className={tone === 'danger' ? 'danger' : 'primary'} onClick={() => { ref.current.close(); onConfirm() }}>{action}</button>
      </div>
    </dialog>
  )
}

// Runs a POST, keeping its error for display and firing an optional toast on success.
export function useAction(after) {
  const [error, setError] = useState(null)
  const [busy, setBusy] = useState(false)
  const toast = useToast()
  const run = async (path, body, opts = {}) => {
    setBusy(true)
    setError(null)
    let result = { ok: false, data: null }
    try {
      const data = await api(path, { method: 'POST', body })
      result = { ok: true, data }
      if (opts.toast) toast(opts.toast)
    } catch (e) {
      setError(e.message)
    }
    setBusy(false)
    after?.()
    return result
  }
  return { run, error, busy }
}

// With `array`, every unfinished task of the job's array.
export function CancelButton({ job, action, array = false }) {
  const [asking, setAsking] = useState(false)
  const what = array ? `array ${job.array_id}` : `job ${job.id}`
  const label = action.busy ? 'Cancelling…' : (array ? 'Cancel array' : 'Cancel')
  return (
    <>
      <button type="button" className="danger btn-sm" disabled={action.busy} aria-busy={action.busy || undefined}
        onClick={() => setAsking(true)} aria-label={`Cancel ${what}`}>{label}</button>
      {asking && (
        <Confirm title={`Cancel ${what}?`} action={array ? 'Cancel all tasks' : 'Cancel job'} onClose={() => setAsking(false)}
          onConfirm={() => action.run(
            `jobs/${encodeURIComponent(job.id)}/cancel${array ? '?array=true' : ''}`,
            undefined,
            { toast: `Cancelled ${what}` },
          )}>
          <p className="wrap">{job.name}</p>
        </Confirm>
      )}
    </>
  )
}
