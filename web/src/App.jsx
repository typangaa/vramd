import { useEffect, useRef, useState } from 'react'
import { BookOpen, ChartNoAxesColumn, LayoutDashboard, List, Monitor, Moon, Sun } from 'lucide-react'
import { usePoll } from './api.js'
import Overview from './Overview.jsx'
import Jobs from './Jobs.jsx'
import JobDetail from './JobDetail.jsx'
import Usage from './Usage.jsx'
import Docs, { docTitle } from './Docs.jsx'
import { Button, Choice } from './shadcn.jsx'
import { Alert, ConnectionBanner, ErrorBoundary, Logo, NowProvider, applyTheme, getTheme } from './ui.jsx'

function useRoute() {
  const [hash, setHash] = useState(location.hash)
  useEffect(() => {
    const change = () => setHash(location.hash)
    window.addEventListener('hashchange', change)
    return () => window.removeEventListener('hashchange', change)
  }, [])
  const [path, query = ''] = hash.replace(/^#\/?/, '').split('?')
  const [page = '', id, section] = path.split('/')
  return { page: page || 'overview', id: id || undefined, section, query: new URLSearchParams(query) }
}

export default function App() {
  return <ErrorBoundary><NowProvider><Shell /></NowProvider></ErrorBoundary>
}

const PAGES = { overview: 'Overview', usage: 'Usage', jobs: 'Jobs', docs: 'Docs' }
const ICONS = { overview: LayoutDashboard, usage: ChartNoAxesColumn, jobs: List, docs: BookOpen }
const THEMES = [['system', 'Same theme as the system', Monitor], ['light', 'Light', Sun], ['dark', 'Dark', Moon]]

function Shell() {
  const route = useRoute()
  const [theme, setTheme] = useState(getTheme)
  const main = useRef(null)
  const before = route.page === 'jobs' ? (route.query.get('before') ?? '') : ''
  const navKey = `${route.page}/${route.id ?? ''}/${before}`
  const first = useRef(navKey)
  const status = usePoll('status', 2000)
  const shellBanner = Boolean(status.error && status.data)
  const names = status.data?.names !== false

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
  else if (route.page === 'overview') view = <Overview status={status} names={names} />
  else if (route.page === 'jobs' && names) {
    view = /^\d+$/.test(route.id)
      ? <JobDetail key={route.id} id={route.id} hideBanner={shellBanner} />
      : <Jobs query={route.query} hideBanner={shellBanner} />
  } else if (route.page === 'jobs') view = <p>This machine shows only totals here. <code>vramd status</code> lists your jobs.</p>
  else if (route.page === 'usage') view = <Usage query={route.query} hideBanner={shellBanner} status={status} />

  return (
    <div className="lg:flex">
      <Button className="absolute top-2 -left-[9999px] z-50 focus:left-2" onClick={() => main.current?.focus()}>Skip to content</Button>
      <header className="site-header flex flex-wrap items-center gap-x-3 gap-y-2 border-b px-4 py-2.5 lg:sticky lg:top-0 lg:h-screen lg:w-52 lg:shrink-0 lg:flex-col lg:flex-nowrap lg:items-stretch lg:gap-5 lg:border-r lg:border-b-0 lg:px-3 lg:py-5">
        <a href="#/" className="brand-link inline-flex min-h-8 items-center no-underline lg:px-2.5" aria-label="vramd home"><Logo /></a>
        <nav className="main-nav order-last -mx-2 flex w-full gap-0.5 lg:order-none lg:mx-0 lg:flex-col" aria-label="Main">
          {Object.entries(PAGES).map(([key, label]) => {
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
          <Choice value={theme} onChange={changeTheme} options={THEMES} aria-label="Theme" />
          <span className="hidden text-[13px] text-muted-foreground lg:block">{status.data ? `vramd ${status.data.version}` : 'vramd'}</span>
        </div>
      </header>
      <main ref={main} tabIndex={-1} className="mx-auto w-full max-w-[1440px] min-w-0 flex-1 px-4 py-5 lg:px-7">
        <ConnectionBanner poll={status} />
        <Alert>{status.data?.error && `vramd reports: ${status.data.error}`}</Alert>
        {view}
      </main>
    </div>
  )
}
