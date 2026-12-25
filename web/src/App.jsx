import { useEffect, useRef, useState } from 'react'
import { api, hasToken, login, logout, setSignedOutHandler, takeLoginCode, usePoll } from './api.js'
import Overview from './Overview.jsx'
import Jobs from './Jobs.jsx'
import JobDetail from './JobDetail.jsx'
import Usage from './Usage.jsx'
import Admin from './Admin.jsx'
import Docs, { docTitle } from './Docs.jsx'
import { Alert } from './ui.jsx'

// Module level, so the one-time code is exchanged exactly once.
let boot
function start() {
  boot ??= signIn(takeLoginCode())
  return boot
}
async function signIn(code) {
  try {
    if (code !== null) return { session: await login(code) }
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
    return () => window.removeEventListener('hashchange', change)
  }, [])
  const [path, query = ''] = hash.replace(/^#\/?/, '').split('?')
  const [page = '', id, section] = path.split('/')
  return { hash, page: page || 'overview', id: id || undefined, section, query: new URLSearchParams(query) }
}

export default function App() {
  const [auth, setAuth] = useState(null)

  useEffect(() => {
    setSignedOutHandler(() => setAuth({ session: null, error: 'Your session has ended.' }))
    start().then(setAuth)
    // A new login link pasted into an open tab only changes the hash.
    const relogin = () => {
      const code = takeLoginCode()
      if (code !== null) signIn(code).then(setAuth)
    }
    window.addEventListener('hashchange', relogin)
    return () => window.removeEventListener('hashchange', relogin)
  }, [])

  if (!auth) return <p className="signed-out" role="status">Signing in…</p>
  const signOut = () => logout().then(() => setAuth({ session: null }))
  return <Shell session={auth.session} error={auth.error} signOut={signOut} />
}

const PAGES = { overview: 'Overview', jobs: 'Jobs', usage: 'Usage', admin: 'Admin', docs: 'Docs' }

const SignedOut = ({ error }) => (
  <div className="signed-out">
    <h1>vramd</h1>
    <Alert>{error}</Alert>
    <p>Run <code>vramd web</code> to get a login link.</p>
    <p>New here? <a href="#/docs">Read how vramd works</a>.</p>
  </div>
)

// Only the docs can be read without a session.
function Shell({ session, error, signOut }) {
  const route = useRoute()
  const main = useRef(null)
  const first = useRef(route.page + route.id)
  const status = usePoll(session && 'status', 2000)
  const pages = Object.entries(PAGES).filter(([key]) => key === 'docs' || (session && (key !== 'admin' || session.admin)))

  useEffect(() => {
    const job = route.page === 'jobs' && route.id
    document.title = `${route.page === 'docs' ? docTitle(route.id) : job ? `Job ${job}` : PAGES[route.page] ?? 'Not found'} · vramd`
    // Move focus to the content after navigating, but not on first load.
    if (first.current !== route.page + route.id) {
      first.current = null
      main.current.focus({ preventScroll: route.page === 'docs' })
    }
  }, [route.page, route.id])

  let view = <p>Page not found. <a href="#/">Go to the overview</a>.</p>
  if (route.page === 'docs') view = <Docs id={route.id} section={route.section} />
  else if (!session) view = <SignedOut error={error} />
  else if (route.page === 'overview') view = <Overview status={status} />
  else if (route.page === 'jobs') {
    view = /^\d+$/.test(route.id)
      ? <JobDetail key={route.id} id={route.id} />
      : <Jobs key={route.hash} query={route.query} />
  } else if (route.page === 'usage') view = <Usage admin={session.admin} />
  else if (route.page === 'admin') view = session.admin ? <Admin status={status} /> : <p>Admins only.</p>

  return (
    <>
      <button type="button" className="skip" onClick={() => main.current.focus()}>Skip to content</button>
      <header>
        <strong>vramd</strong>
        <nav aria-label="Main">
          {pages.map(([key, label]) => (
            <a key={key} href={`#/${key}`} aria-current={route.page === key ? 'page' : undefined}>{label}</a>
          ))}
        </nav>
        {session && (
          <span className="who">
            {session.user}{session.admin && ' (admin)'}
            <button type="button" onClick={signOut}>Log out</button>
          </span>
        )}
      </header>
      <main ref={main} tabIndex={-1}>
        <Alert>{status.data?.error && `vramd reports: ${status.data.error}`}</Alert>
        {view}
      </main>
      {status.data && <footer className="muted">vramd {status.data.version}</footer>}
    </>
  )
}
