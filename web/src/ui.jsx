import { Component, createContext, useContext, useEffect, useId, useState, useSyncExternalStore } from 'react'
import { clockTime, fullTime, relativeTime } from './format.js'
import { Button } from './shadcn.jsx'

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
    <span className="inline-flex items-center gap-2.5 text-base font-semibold">
      <svg width="24" height="18" viewBox="0 0 26 20" aria-hidden="true" fill="currentColor">
        <rect width="26" height="5" rx="1" /><rect y="7.5" width="17" height="5" rx="1" /><rect y="15" width="9" height="5" rx="1" />
      </svg>
      vramd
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
      <main className="mx-auto mt-12 max-w-md p-4">
        <div role="alert" className="grid justify-items-start gap-3">
          <h1>Something went wrong</h1>
          <p className="muted wrap">{this.state.error.message || 'An unexpected error occurred.'}</p>
          <Button onClick={() => location.reload()}>Reload</Button>
        </div>
      </main>
    )
  }
}

const NowCtx = createContext(Math.floor(Date.now() / 1000))
export const useNow = () => useContext(NowCtx)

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

export const Alert = ({ children }) => (children ? <p className="alert" role="alert">{children}</p> : null)

export function ConnectionBanner({ poll }) {
  if (!poll?.error || !poll?.data) return null
  const tail = poll.retrying ? ', trying again.' : '.'
  return (
    <p className="notice conn-banner" role="status">
      {poll.error.network
        ? 'Connection lost, showing data from '
        : `${poll.error.message} — showing data from `}
      <span>{clockTime(poll.updatedAt)}</span>{tail}
    </p>
  )
}

const Skeleton = () => (
  <div className="grid gap-4" aria-busy="true">
    <span className="sr-only">Loading…</span>
    <div className="skel h-64" /><div className="skel h-32" />
  </div>
)

// Loading and error states shared by every polled view.
export function Loaded({ poll, hideBanner = false, children }) {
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
      <div className="grid justify-items-start gap-2">
        <Alert>{poll.error.message}</Alert>
        <Button onClick={poll.refresh}>Retry</Button>
      </div>
    )
  }
  return <Skeleton />
}

export function Meter({ label, value, max, text, tone }) {
  const id = useId()
  const cls = tone ? `meter-${tone}` : undefined
  return (
    <div className="mt-4">
      <div className="mb-1.5 flex flex-wrap justify-between gap-2 text-[13px]"><label htmlFor={id}>{label}</label><span>{text}</span></div>
      <progress id={id} className={cls} value={Math.min(value, max)} max={max || 1}>{text}</progress>
    </div>
  )
}
