import { useCallback, useEffect, useRef, useState } from 'react'

const MAX_BACKOFF_MS = 15000

async function api(path, signal) {
  let res
  try {
    res = await fetch(`/api/${path}`, { signal })
  } catch (e) {
    if (e.name === 'AbortError') throw e
    throw Object.assign(new Error('Cannot reach the vramd server.'), { network: true })
  }
  const data = await res.json().catch(() => null)
  if (!res.ok || data === null) {
    throw Object.assign(new Error(data?.error || `Request failed (HTTP ${res.status}).`), { status: res.status })
  }
  return data
}

// Fetches `path` now and then every `ms` while the page is visible; requests never overlap.
// Keeps the last data on failure and backs off up to 15 s. `ms` = 0 fetches once.
export function usePoll(path, ms = 0, done) {
  const [state, setState] = useState({ path, data: null, error: null, updatedAt: null, retrying: false })
  const [tick, setTick] = useState(0)
  const doneRef = useRef(done)
  doneRef.current = done

  useEffect(() => {
    if (!path) return undefined
    const abort = new AbortController()
    let timer
    let finished = false
    let busy = false
    let failures = 0
    const run = async () => {
      clearTimeout(timer)
      if (busy || finished) return
      busy = true
      let delay = ms
      try {
        const data = await api(path, abort.signal)
        failures = 0
        finished = ms === 0 || Boolean(doneRef.current?.(data))
        setState({ path, data, error: null, updatedAt: Date.now(), retrying: false })
      } catch (error) {
        if (abort.signal.aborted) return
        failures += 1
        delay = ms > 0 ? Math.min(ms * 2 ** (failures - 1), MAX_BACKOFF_MS) : 0
        finished = ms === 0 || error.status === 404
        setState((s) => ({
          path,
          data: s.path === path ? s.data : null,
          updatedAt: s.path === path ? s.updatedAt : null,
          error,
          retrying: !finished,
        }))
      }
      busy = false
      if (!finished && !document.hidden) timer = setTimeout(run, delay)
    }
    const visible = () => { if (!document.hidden) run() }
    document.addEventListener('visibilitychange', visible)
    run()
    return () => {
      abort.abort()
      clearTimeout(timer)
      document.removeEventListener('visibilitychange', visible)
    }
  }, [path, ms, tick])

  const refresh = useCallback(() => setTick((t) => t + 1), [])
  // Never show one path's data under another.
  return state.path === path ? { ...state, refresh } : { data: null, error: null, updatedAt: null, retrying: false, refresh }
}
