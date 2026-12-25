import { existsSync, readdirSync, readFileSync, statSync } from 'node:fs'
import { join } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { BASE } from '../sidebar.js'

const DIST = fileURLToPath(new URL('../dist/', import.meta.url))
const ORIGIN = 'http://check.invalid'
const isFile = (p) => existsSync(p) && statSync(p).isFile()
const decode = (s) => s.replace(/&amp;/g, '&').replace(/&lt;/g, '<').replace(/&gt;/g, '>').replace(/&quot;/g, '"').replace(/&#39;/g, "'")

export function checkLinks() {
  for (const name of ['sitemap-index.xml', '404.html']) {
    if (!isFile(join(DIST, name))) throw new Error(`missing required built file: ${name}`)
  }
  const files = readdirSync(DIST, { recursive: true }).filter((f) => f.endsWith('.html'))
  const htmlByRel = new Map(files.map((f) => [f, readFileSync(join(DIST, f), 'utf8')]))
  const ids = new Map()
  for (const [rel, html] of htmlByRel) {
    ids.set(join(DIST, rel), new Set([...html.matchAll(/\bid=(?:"([^"]+)"|'([^']+)')/g)].map((m) => decode(m[1] ?? m[2]))))
  }
  const errors = []
  let links = 0
  for (const [rel, html] of htmlByRel) {
    const pageUrl = new URL(`${BASE}/${rel.replace(/(^|\/)index\.html$/, '$1')}`, ORIGIN)
    for (const m of html.matchAll(/<(?:(?:a|link)\b[^>]*?\bhref|(?:script|img)\b[^>]*?\bsrc)=(?:"([^"]*)"|'([^']*)')/gi)) {
      const raw = decode(m[1] ?? m[2] ?? '')
      if (!raw) continue
      const url = new URL(raw, pageUrl)
      if (url.origin !== ORIGIN) continue
      links += 1
      if (url.pathname !== BASE && !url.pathname.startsWith(`${BASE}/`)) {
        errors.push(`${rel}: broken link "${raw}"`)
        continue
      }
      const sub = decodeURIComponent(url.pathname.slice(BASE.length)).replace(/^\/+/, '')
      const direct = join(DIST, sub)
      const target = !sub || sub.endsWith('/') ? join(direct, 'index.html') : isFile(direct) ? direct : join(direct, 'index.html')
      if (!isFile(target)) {
        errors.push(`${rel}: broken link "${raw}"`)
      } else if (url.hash && url.hash !== '#' && target.endsWith('.html')) {
        const anchor = decodeURIComponent(url.hash.slice(1))
        if (!ids.get(target)?.has(anchor)) errors.push(`${rel}: broken anchor "${raw}"`)
      }
    }
  }
  if (errors.length) throw new Error(`Found ${errors.length} broken link(s)/anchor(s):\n${errors.join('\n')}`)
  return { files: files.length, links }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const result = checkLinks()
  console.log(`Checked ${result.links} internal link(s) across ${result.files} HTML file(s): ok`)
}
