import { useCallback, useEffect, useRef, useState } from 'react'

const KEY = 'vramd-token'
let onSignedOut = () => {}
export const setSignedOutHandler = (fn) => { onSignedOut = fn }
export const hasToken = () => sessionStorage.getItem(KEY) !== null

export async function api(path, { method = 'GET', body, signal } = {}) {
  const token = sessionStorage.getItem(KEY)
  const headers = {}
  if (token) headers.Authorization = `Bearer ${token}`
  if (body) headers['Content-Type'] = 'application/json'
  let res
  try {
    res = await fetch(`/api/${path}`, { method, headers, signal, body: body && JSON.stringify(body) })
  } catch (e) {
    if (e.name === 'AbortError') throw e
    throw new Error('Cannot reach the vramd server.')
  }
  const data = await res.json().catch(() => null)
  // Ignore a late 401 for a token that has since been replaced.
  if (res.status === 401 && token && token === sessionStorage.getItem(KEY)) {
    sessionStorage.removeItem(KEY)
    onSignedOut()
  }
  if (!res.ok || data === null) {
    throw Object.assign(new Error(data?.error || `Request failed (HTTP ${res.status}).`), { status: res.status })
  }
  return data
}

// Takes the one-time code out of the address bar; returns null if there is none.
export function takeLoginCode() {
  const code = new URLSearchParams(location.hash.slice(1)).get('code')
  if (code !== null) history.replaceState(null, '', location.pathname + location.search)
  return code
}

export async function login(code) {
  sessionStorage.removeItem(KEY)
  const { token, ...session } = await api('session', { method: 'POST', body: { code } })
  sessionStorage.setItem(KEY, token)
  return session
}

export async function logout() {
  await api('session', { method: 'DELETE' }).catch(() => {})
  sessionStorage.removeItem(KEY)
}

// Fetches `path` now and then every `ms` while the page is visible; requests never overlap.
// No `path`, no request. `ms` = 0 fetches once; `done(data)` returning true stops the polling.
export function usePoll(path, ms = 0, done) {
  const [state, setState] = useState({ path, data: null, error: null })
  const [tick, setTick] = useState(0)
  const doneRef = useRef(done)
  doneRef.current = done

  useEffect(() => {
    if (!path) return undefined
    const abort = new AbortController()
    let timer
    let finished = false
    let busy = false
    const run = async () => {
      clearTimeout(timer)
      if (busy || finished) return
      busy = true
      try {
        const data = await api(path, { signal: abort.signal })
        finished = ms === 0 || Boolean(doneRef.current?.(data))
        setState({ path, data, error: null })
      } catch (error) {
        if (abort.signal.aborted) return
        finished = ms === 0 || error.status === 404
        setState((s) => ({ path, data: s.path === path ? s.data : null, error }))
      }
      busy = false
      if (!finished && !document.hidden) timer = setTimeout(run, ms)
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
  return state.path === path ? { ...state, refresh } : { data: null, error: null, refresh }
}
