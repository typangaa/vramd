import { useEffect, useRef, useState } from 'react'
import {
  api, hasToken, login, logout, restoreReturnRoute, saveReturnRoute, setSignedOutHandler, takeLoginCode, usePoll,
} from './api.js'
import Overview from './Overview.jsx'
import Jobs from './Jobs.jsx'
import JobDetail from './JobDetail.jsx'
import Usage from './Usage.jsx'
import Admin from './Admin.jsx'
import Docs, { docTitle } from './Docs.jsx'
import {
  Alert, ConnectionBanner, CopyButton, ErrorBoundary, Logo, NowProvider, ToastProvider, applyTheme, getTheme,
} from './ui.jsx'

// Module level, so the one-time code is exchanged exactly once.
let boot
function start() {
  boot ??= signIn(takeLoginCode())
  return boot
}

async function signIn(code) {
  try {
    if (code !== null) {
      const session = await login(code)
      restoreReturnRoute()
      return { session }
    }
    if (hasToken()) return { session: await api('session') }
    return { session: null }
  } catch (e) {
    return { session: null, error: e.message }
  }
}

function useRoute() {
  const [hash, setHash] = useState(location.hash)
  useEffect(() => {
    const change = () => setHash(location.hash)
    window.addEventListener('hashchange', change)
    window.addEventListener('vramd-route', change)
    return () => {
      window.removeEventListener('hashchange', change)
      window.removeEventListener('vramd-route', change)
    }
  }, [])
  const [path, query = ''] = hash.replace(/^#\/?/, '').split('?')
  const [page = '', id, section] = path.split('/')
  return { hash, page: page || 'overview', id: id || undefined, section, query: new URLSearchParams(query) }
}

export default function App() {
  const [auth, setAuth] = useState(null)

  useEffect(() => {
    setSignedOutHandler(() => {
      saveReturnRoute(location.hash)
      setAuth({ session: null, error: 'Your session has ended.' })
    })
    start().then(setAuth)
    // A new login link pasted into an open tab only changes the hash.
    const relogin = () => {
      const code = takeLoginCode()
      if (code !== null) signIn(code).then(setAuth)
    }
    window.addEventListener('hashchange', relogin)
    return () => window.removeEventListener('hashchange', relogin)
  }, [])

  return (
    <ErrorBoundary>
      <ToastProvider>
        <NowProvider>
          {!auth ? (
            <main className="signed-out">
              <Logo />
              <p className="muted" role="status">Signing in…</p>
            </main>
          ) : (
            <Shell
              session={auth.session}
              error={auth.error}
              signOut={() => logout().then(() => setAuth({ session: null }))}
            />
          )}
        </NowProvider>
      </ToastProvider>
    </ErrorBoundary>
  )
}

const PAGES = { overview: 'Overview', jobs: 'Jobs', usage: 'Usage', admin: 'Admin', docs: 'Docs' }
const LOGIN_CMD = 'vramd web'
const SSH_CMD = 'ssh -L 8787:127.0.0.1:8787 host'

function SignedOut({ error }) {
  return (
    <section className="signed-out card">
      <h1>Sign in to vramd</h1>
      <Alert>{error}</Alert>
      <p>Run this command on the machine hosting vramd to print a login link:</p>
      <div className="cmd-box">
        <code>{LOGIN_CMD}</code>
        <CopyButton text={LOGIN_CMD} toast="Copied command" />
      </div>
      <p className="muted">
        Each link works once within 5 minutes and opens a 12-hour session in this browser tab.
      </p>
      <p>Connecting from another machine? Forward the port over SSH first:</p>
      <div className="cmd-box">
        <code>{SSH_CMD}</code>
        <CopyButton text={SSH_CMD} toast="Copied SSH command" />
      </div>
      <p className="signed-out-docs">
        New here? <a href="#/docs">Read the documentation</a>.
      </p>
    </section>
  )
}

// Only the docs can be read without a session.
function Shell({ session, error, signOut }) {
  const route = useRoute()
  const [theme, setTheme] = useState(getTheme)
  const main = useRef(null)
  const before = route.page === 'jobs' ? (route.query.get('before') ?? '') : ''
  const navKey = `${route.page}/${route.id ?? ''}/${before}`
  const first = useRef(navKey)
  const status = usePoll(session && 'status', 2000)
  const shellBanner = Boolean(session && status.error && status.data)
  const pages = Object.entries(PAGES).filter(([key]) => key === 'docs' || (session && (key !== 'admin' || session.admin)))

  useEffect(() => {
    if (!session && route.page !== 'docs') saveReturnRoute(route.hash)
  }, [session, route.page, route.hash])

  useEffect(() => {
    const job = route.page === 'jobs' && route.id
    document.title = `${route.page === 'docs' ? docTitle(route.id) : job ? `Job ${job}` : PAGES[route.page] ?? 'Not found'} · vramd`
    // Move focus to the content after navigating or paging, but not on first load.
    if (first.current !== navKey) {
      first.current = null
      if (route.page !== 'docs') window.scrollTo(0, 0)
      main.current?.focus({ preventScroll: true })
    }
  }, [route.page, route.id, before, navKey])

  const changeTheme = (e) => setTheme(applyTheme(e.target.value))

  let view = <p>Page not found. <a href="#/">Go to the overview</a>.</p>
  if (route.page === 'docs') view = <Docs id={route.id} section={route.section} />
  else if (!session) view = <SignedOut error={error} />
  else if (route.page === 'overview') view = <Overview status={status} admin={session.admin} />
  else if (route.page === 'jobs') {
    view = /^\d+$/.test(route.id)
      ? <JobDetail key={route.id} id={route.id} hideBanner={shellBanner} />
      : <Jobs query={route.query} admin={session.admin} hideBanner={shellBanner} />
  } else if (route.page === 'usage') view = <Usage admin={session.admin} query={route.query} hideBanner={shellBanner} />
  else if (route.page === 'admin') view = session.admin ? <Admin status={status} /> : <p>Admins only.</p>

  return (
    <>
      <button type="button" className="skip" onClick={() => main.current?.focus()}>Skip to content</button>
      <header className="site-header">
        <a href="#/" className="brand-link" aria-label="vramd home"><Logo /></a>
        <nav className="main-nav" aria-label="Main">
          {pages.map(([key, label]) => (
            <a key={key} href={`#/${key}`} aria-current={route.page === key ? 'page' : undefined}>{label}</a>
          ))}
        </nav>
        <div className="header-tools">
          <select className="theme-select" aria-label="Theme" value={theme} onChange={changeTheme}>
            <option value="system">System</option>
            <option value="light">Light</option>
            <option value="dark">Dark</option>
          </select>
          {session && (
            <span className="who">
              <span className="who-name">{session.user}{session.admin ? ' (admin)' : ''}</span>
              <button type="button" className="btn-sm" onClick={signOut}>Log out</button>
            </span>
          )}
        </div>
      </header>
      <main ref={main} tabIndex={-1}>
        {session && <ConnectionBanner poll={status} />}
        <Alert>{status.data?.error && `vramd reports: ${status.data.error}`}</Alert>
        {view}
      </main>
      <footer className="site-footer muted">
        {status.data ? `vramd ${status.data.version}` : 'vramd'}
      </footer>
    </>
  )
}
