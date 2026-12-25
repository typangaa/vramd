import { useEffect, useRef, useState } from 'react'
import { BookOpen, ChartNoAxesColumn, LayoutDashboard, List, Monitor, Moon, Shield, Sun } from 'lucide-react'
import {
  api, hasToken, login, logout, restoreReturnRoute, saveReturnRoute, setSignedOutHandler, takeLoginCode, usePoll,
} from './api.js'
import Overview from './Overview.jsx'
import Jobs from './Jobs.jsx'
import JobDetail from './JobDetail.jsx'
import Usage from './Usage.jsx'
import Admin from './Admin.jsx'
import Docs, { docTitle } from './Docs.jsx'
import { Button, Card, Choice } from './shadcn.jsx'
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
            <main className="mx-auto mt-12 grid max-w-md gap-3 p-4">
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

const PAGES = { overview: 'Overview', usage: 'Usage', jobs: 'Jobs', admin: 'Admin', docs: 'Docs' }
const ICONS = { overview: LayoutDashboard, usage: ChartNoAxesColumn, jobs: List, admin: Shield, docs: BookOpen }
const THEMES = [['system', 'Same theme as the system', Monitor], ['light', 'Light', Sun], ['dark', 'Dark', Moon]]
const LOGIN_CMD = 'vramd web'
const SSH_CMD = 'ssh -L 8787:127.0.0.1:8787 host'

function SignedOut({ error }) {
  return (
    <Card className="mx-auto mt-4 max-w-lg p-6 lg:mt-12">
      <h1 className="mb-4">Sign in to vramd</h1>
      <Alert>{error}</Alert>
      <p>Run this command on the machine hosting vramd to print a login link:</p>
      <div className="cmd-box">
        <code>{LOGIN_CMD}</code>
        <CopyButton text={LOGIN_CMD} toast="Copied command" />
      </div>
      <p className="muted mb-4">
        Each link works once within 5 minutes and opens a 12-hour session in this browser tab.
      </p>
      <p>Connecting from another machine? Forward the port over SSH first:</p>
      <div className="cmd-box">
        <code>{SSH_CMD}</code>
        <CopyButton text={SSH_CMD} toast="Copied SSH command" />
      </div>
      <p>
        New here? <a href="#/docs">Read the documentation</a>.
      </p>
    </Card>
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

  const changeTheme = (mode) => setTheme(applyTheme(mode))

  let view = <p>Page not found. <a href="#/">Go to the overview</a>.</p>
  if (route.page === 'docs') view = <Docs id={route.id} section={route.section} />
  else if (!session) view = <SignedOut error={error} />
  else if (route.page === 'overview') view = <Overview status={status} admin={session.admin} />
  else if (route.page === 'jobs') {
    view = /^\d+$/.test(route.id)
      ? <JobDetail key={route.id} id={route.id} hideBanner={shellBanner} />
      : <Jobs query={route.query} admin={session.admin} hideBanner={shellBanner} />
  } else if (route.page === 'usage') view = <Usage admin={session.admin} query={route.query} hideBanner={shellBanner} status={status} />
  else if (route.page === 'admin') view = session.admin ? <Admin status={status} /> : <p>Admins only.</p>

  return (
    <div className="lg:flex">
      <Button className="absolute top-2 -left-[9999px] z-50 focus:left-2" onClick={() => main.current?.focus()}>Skip to content</Button>
      <header className="site-header flex flex-wrap items-center gap-x-3 gap-y-2 border-b px-4 py-2.5 lg:sticky lg:top-0 lg:h-screen lg:w-52 lg:shrink-0 lg:flex-col lg:flex-nowrap lg:items-stretch lg:gap-5 lg:border-r lg:border-b-0 lg:px-3 lg:py-5">
        <a href="#/" className="brand-link inline-flex min-h-8 items-center no-underline lg:px-2.5" aria-label="vramd home"><Logo /></a>
        <nav className="main-nav order-last -mx-2 flex w-full gap-0.5 lg:order-none lg:mx-0 lg:flex-col" aria-label="Main">
          {pages.map(([key, label]) => {
            const Icon = ICONS[key]
            return (
              <a key={key} href={`#/${key}`} aria-current={route.page === key ? 'page' : undefined}
                className="flex min-h-9 items-center gap-2.5 rounded-md px-2 font-medium no-underline hover:bg-muted aria-[current=page]:bg-muted sm:px-2.5 lg:min-h-10">
                <Icon aria-hidden="true" className="hidden size-4 sm:block" />{label}
              </a>
            )
          })}
        </nav>
        <div className="header-tools ml-auto flex min-w-0 items-center gap-2 lg:mt-auto lg:ml-0 lg:flex-col lg:items-start lg:gap-3 lg:px-2.5">
          {session && (
            <div className="flex min-w-0 items-center gap-2 lg:w-full lg:flex-wrap lg:justify-between">
              <span className="hidden truncate text-[13px] text-muted-foreground sm:block">{session.user}{session.admin ? ' (admin)' : ''}</span>
              <Button size="sm" onClick={signOut}>Log out</Button>
            </div>
          )}
          <Choice value={theme} onChange={changeTheme} options={THEMES} aria-label="Theme" />
          <span className="hidden text-[13px] text-muted-foreground lg:block">{status.data ? `vramd ${status.data.version}` : 'vramd'}</span>
        </div>
      </header>
      <main ref={main} tabIndex={-1} className="mx-auto w-full max-w-[1440px] min-w-0 flex-1 px-4 py-5 lg:px-7">
        {session && <ConnectionBanner poll={status} />}
        <Alert>{status.data?.error && `vramd reports: ${status.data.error}`}</Alert>
        {view}
      </main>
    </div>
  )
}
