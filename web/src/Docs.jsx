import { createElement, useEffect, useState } from 'react'
import built from 'virtual:docs'
import { Button } from './shadcn.jsx'
import HowItWorks from './HowItWorks.jsx'

const PAGES = built
const GROUPS = [...new Set(PAGES.map((p) => p.group))]
export const docTitle = (id) => (PAGES.find((p) => p.id === id) ?? PAGES[0]).title

function Code({ text }) {
  const [copied, setCopied] = useState(false)
  // Browsers offer the clipboard only on localhost and https.
  const copy = () => navigator.clipboard.writeText(text).then(() => {
    setCopied(true)
    setTimeout(() => setCopied(false), 1800)
  }, () => {})
  return (
    <div className="code">
      <pre tabIndex={0}>{text}</pre>
      {navigator.clipboard && <Button size="sm" onClick={copy}>{copied ? 'Copied' : 'Copy'}</Button>}
    </div>
  )
}

// Nodes come from our own Markdown at build time (web/build/docs.js).
function show(node, key) {
  if (typeof node === 'string') return node
  const [tag, props, ...children] = node
  if (tag === 'pre') return <Code key={key} text={children[0]} />
  const element = createElement(tag, { ...props, key }, ...children.map(show))
  return tag === 'table' ? <div className="table-wrap" key={key} role="region" aria-label="Table" tabIndex={0}>{element}</div> : element
}

export default function Docs({ id = PAGES[0].id, section }) {
  const [search, setSearch] = useState('')
  const words = search.toLowerCase().split(/\s+/).filter(Boolean)
  const found = PAGES.filter((p) => words.every((w) => `${p.title} ${p.text}`.toLowerCase().includes(w)))
  const page = PAGES.find((p) => p.id === id)

  useEffect(() => {
    const target = section && document.getElementById(section)
    if (target) target.scrollIntoView()
    else window.scrollTo(0, 0)
  }, [id, section])

  return (
    <div className="grid gap-6 lg:grid-cols-[210px_minmax(0,1fr)] lg:gap-10">
      <nav aria-label="Documentation" className="docs-nav max-h-56 self-start overflow-y-auto rounded-xl border p-3 lg:sticky lg:top-5 lg:max-h-[calc(100vh-40px)] lg:border-0 lg:p-1">
        <label className="mb-3 grid gap-1.5 font-medium">
          Search the docs
          <input id="docs-search" className="w-full" type="search" value={search} onChange={(e) => setSearch(e.target.value)} />
        </label>
        {!found.length && <p className="muted" role="status">No page has all these words.</p>}
        {GROUPS.map((group) => {
          const list = found.filter((p) => p.group === group)
          return list.length > 0 && (
            <div key={group}>
              <h2 className="mt-4 mb-1 px-2.5 text-[13px] font-medium text-muted-foreground">{group}</h2>
              <ul>
                {list.map((p) => (
                  <li key={p.id}><a className="flex min-h-8 items-center rounded-md px-2.5 py-1 no-underline hover:bg-muted aria-[current=page]:bg-muted aria-[current=page]:font-medium" href={`#/docs/${p.id}`} aria-current={p.id === id ? 'page' : undefined}>{p.title}</a></li>
                ))}
              </ul>
            </div>
          )
        })}
      </nav>
      <article className="min-w-0">
        {!page ? <p>Page not found. <a href="#/docs">Go to the start of the docs</a>.</p> : (
          <>
            <h1>{page.title}</h1>
            {page.nodes ? page.nodes.map(show) : <HowItWorks />}
            {page.source && <p className="muted">From <a href={page.source}>{page.source.split('/main/')[1]}</a>, as of this version of vramd.</p>}
          </>
        )}
      </article>
    </div>
  )
}
