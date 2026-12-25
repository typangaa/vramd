// Build time only: turns the shared docs Markdown into the web UI's Docs pages, as `virtual:docs`.
// A node is a string or [tag, props, ...children]. Raw HTML is refused, so the pages are text and known tags.
import { existsSync, readdirSync, readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { Marked } from 'marked'
import { GENERATED, SIDEBAR } from '../../site/sidebar.js'
import { assertAllPagesListed, normalizeDocLinks, stripLeadingH1 } from '../../site/scripts/docs-shared.js'

const ROOT = new URL('../../', import.meta.url)
const DOCS_DIR = new URL('../../site/src/content/docs/', import.meta.url)
const REPO = 'https://github.com/typangaa/vramd/blob/main/'
const TAGS = { paragraph: 'p', strong: 'strong', em: 'em', codespan: 'code', blockquote: 'blockquote' }
const ASIDE_TITLES = { note: 'Note', tip: 'Tip', caution: 'Caution', danger: 'Danger' }

const slug = (s) => s.toLowerCase().replace(/[^\p{L}\p{N}\s_-]/gu, '').trim().replace(/\s/g, '-')
const plain = (n) => (typeof n === 'string' ? n : n.slice(2).map(plain).join(n[0] === 'table' || n[0] === 'tr' ? ' ' : ''))
const entity = (s) => s.replace(/&(lt|gt|quot|amp|#39);/g, (_, e) => ({ lt: '<', gt: '>', quot: '"', amp: '&', '#39': "'" })[e])

function parseFrontmatter(raw, file) {
  const match = raw.match(/^---\r?\n([\s\S]*?)\r?\n---\r?\n([\s\S]*)$/)
  if (!match) throw new Error(`${file}: missing YAML frontmatter`)
  const meta = {}
  for (const line of match[1].split(/\r?\n/)) {
    const at = line.indexOf(':')
    if (at < 0) continue
    const key = line.slice(0, at).trim()
    let val = line.slice(at + 1).trim()
    if ((val.startsWith('"') && val.endsWith('"')) || (val.startsWith("'") && val.endsWith("'"))) {
      val = val.slice(1, -1)
    }
    meta[key] = val
  }
  return { meta, body: match[2] }
}

function createMarked() {
  const parser = new Marked()
  parser.use({
    extensions: [{
      name: 'aside',
      level: 'block',
      start: (src) => src.match(/^:::/m)?.index,
      tokenizer(src) {
        const match = /^:::(note|tip|caution|danger)(?:\[([^\]]+)\])?\r?\n([\s\S]*?)\r?\n:::(?:\r?\n|$)/.exec(src)
        if (!match) return
        const [, kind, label, inner] = match
        return {
          type: 'aside',
          raw: match[0],
          kind,
          title: label || ASIDE_TITLES[kind],
          tokens: this.lexer.blockTokens(inner),
        }
      },
    }],
  })
  return parser
}

export function buildDocs() {
  const parser = createMarked()
  const read = (url) => readFileSync(url, 'utf8')
  assertAllPagesListed(DOCS_DIR)

  const pages = []
  const anchors = { 'how-it-works.md#': '#/docs/how-it-works' }

  const registerAnchors = (id, file, tokens) => {
    anchors[`${id}.md#`] = `#/docs/${id}`
    if (file !== `${id}.md`) anchors[`${file}#`] = `#/docs/${id}`
    for (const t of tokens) {
      if (t.type === 'heading') {
        const s = slug(t.text)
        anchors[`${id}.md#${s}`] = `#/docs/${id}/${s}`
        if (file !== `${id}.md`) anchors[`${file}#${s}`] = `#/docs/${id}/${s}`
      } else if (t.type === 'aside' && t.tokens) {
        registerAnchors(id, file, t.tokens)
      }
    }
  }

  for (const group of SIDEBAR) {
    for (const item of group.items) {
      const { id } = item
      if (item.interactive) {
        pages.push({ id, title: item.label, group: group.label, file: null, source: null, tokens: null })
        continue
      }
      if (item.generated) {
        const meta = GENERATED[id]
        if (!meta) throw new Error(`site/sidebar.js marks "${id}" generated, but GENERATED has no entry`)
        const raw = read(new URL(meta.source, ROOT))
        let tokens
        if (meta.kind === 'toml') {
          tokens = [{ type: 'code', text: raw.trimEnd() }]
        } else {
          tokens = parser.lexer(normalizeDocLinks(stripLeadingH1(raw)))
        }
        pages.push({ id, title: meta.title, group: group.label, file: `${id}.md`, source: REPO + meta.source, tokens })
        registerAnchors(id, meta.source, tokens)
        continue
      }
      const mdUrl = new URL(`${id}.md`, DOCS_DIR)
      if (!existsSync(mdUrl)) {
        throw new Error(`site/sidebar.js lists "${id}", but site/src/content/docs/${id}.md does not exist`)
      }
      const { meta, body } = parseFrontmatter(read(mdUrl), `site/src/content/docs/${id}.md`)
      const tokens = parser.lexer(body)
      const file = `site/src/content/docs/${id}.md`
      pages.push({
        id,
        title: meta.title || item.label,
        group: group.label,
        file: `${id}.md`,
        source: REPO + file,
        tokens,
      })
      registerAnchors(id, `${id}.md`, tokens)
    }
  }

  const node = (t, file) => {
    const kids = (list = []) => list.map((k) => node(k, file)).filter((k) => k !== null)
    if (TAGS[t.type]) return [TAGS[t.type], null, ...(t.tokens ? kids(t.tokens) : [entity(t.text)])]
    switch (t.type) {
      case 'space': return null
      case 'br': return ['br', null]
      case 'text': case 'escape': return t.tokens ? ['span', null, ...kids(t.tokens)] : entity(t.text)
      case 'heading': return [`h${t.depth}`, { id: slug(t.text) }, ...kids(t.tokens)]
      case 'code': return ['pre', null, t.text]
      case 'list': return [t.ordered ? 'ol' : 'ul', null, ...t.items.map((i) => ['li', null, ...kids(i.tokens)])]
      case 'aside': return ['aside', { className: t.kind === 'danger' ? 'alert' : 'notice' }, ['p', null, ['strong', null, t.title]], ...kids(t.tokens)]
      case 'table': {
        const row = (cells, tag) => ['tr', null, ...cells.map((c) => [tag, null, ...kids(c.tokens)])]
        return ['table', null, ['thead', null, row(t.header, 'th')], ['tbody', null, ...t.rows.map((r) => row(r, 'td'))]]
      }
      case 'link': {
        if (/^https?:\/\//.test(t.href)) return ['a', { href: t.href }, ...kids(t.tokens)]
        const [path, id = ''] = t.href.split('#')
        const key = `${path || file}#${id}`
        const to = anchors[key]
        if (!to) throw new Error(`${file} links to "${t.href}", which does not resolve to any docs page or anchor`)
        return ['a', { href: to }, ...kids(t.tokens)]
      }
      default: throw new Error(`${file}: Markdown "${t.type}" is not supported in the web docs`)
    }
  }

  return pages.map(({ tokens, file, ...page }) => {
    if (!tokens) return { ...page, nodes: null, text: '' }
    const nodes = tokens.map((t) => node(t, file)).filter(Boolean)
    return { ...page, nodes, text: nodes.map(plain).join(' ').replace(/\s+/g, ' ') }
  })
}

export const docsPlugin = () => ({
  name: 'vramd-docs',
  resolveId: (id) => (id === 'virtual:docs' ? '\0docs' : null),
  load(id) {
    if (id !== '\0docs') return null
    this.addWatchFile(fileURLToPath(new URL('../../site/sidebar.js', import.meta.url)))
    for (const meta of Object.values(GENERATED)) {
      this.addWatchFile(fileURLToPath(new URL(meta.source, ROOT)))
    }
    for (const entry of readdirSync(DOCS_DIR)) {
      if (entry.endsWith('.md')) this.addWatchFile(fileURLToPath(new URL(entry, DOCS_DIR)))
    }
    return `export default ${JSON.stringify(buildDocs())}`
  },
})
