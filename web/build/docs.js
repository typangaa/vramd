// Build time only: turns the repository's Markdown into the pages of the web UI's Docs, as `virtual:docs`.
// A node is a string or [tag, props, ...children]. Raw HTML is refused, so the pages are text and known tags.
import { readFileSync } from 'node:fs'
import { marked } from 'marked'

const ROOT = new URL('../../', import.meta.url)
const REPO = 'https://github.com/typangaa/vramd/blob/main/'
// Every section of README.md is in one of these; the build fails if one is missing.
const GROUPS = {
  Start: ['vramd', 'Choose a mode', 'Single-user mode', 'Multi-user mode', 'Upgrading from 1.x'],
  Use: ['Using it', 'LLM servers', 'Web interface and metrics', 'For agents'],
  Administer: ['Limits, quotas and fair share', 'Changing the configuration', 'Restarts and reboots', 'What happened',
    'Data, backup and restore', 'Security model and limits'],
  About: ['Compared with Slurm', 'Not implemented yet', 'Development', 'License'],
}
const TAGS = { paragraph: 'p', strong: 'strong', em: 'em', codespan: 'code', blockquote: 'blockquote' }

const slug = (s) => s.toLowerCase().replace(/[^\p{L}\p{N}\s_-]/gu, '').trim().replace(/\s/g, '-')
const plain = (n) => (typeof n === 'string' ? n : n.slice(2).map(plain).join(n[0] === 'table' || n[0] === 'tr' ? ' ' : ''))
const entity = (s) => s.replace(/&(lt|gt|quot|amp|#39);/g, (_, e) => ({ lt: '<', gt: '>', quot: '"', amp: '&', '#39': "'" })[e])

export function buildDocs() {
  const pages = []
  const anchors = {} // 'README.md#id' -> route
  const read = (file) => readFileSync(new URL(file, ROOT), 'utf8')
  const add = (group, title, file, tokens) => {
    const id = slug(title)
    pages.push({ id, title, group, file, tokens })
    anchors[`${file}#${id}`] = anchors[`${file}#`] ??= `#/docs/${id}`
    anchors[`${file}#${id}`] = `#/docs/${id}`
    for (const t of tokens) if (t.type === 'heading') anchors[`${file}#${slug(t.text)}`] = `#/docs/${id}/${slug(t.text)}`
  }

  const sections = [{ title: 'vramd', tokens: [] }]
  for (const t of marked.lexer(read('README.md'))) {
    if (t.type === 'heading' && t.depth === 2) sections.push({ title: t.text, tokens: [] })
    else if (t.type !== 'heading' || t.depth > 1) sections.at(-1).tokens.push(t)
  }
  for (const [group, titles] of Object.entries(GROUPS)) {
    for (const title of titles) {
      const at = sections.findIndex((s) => s.title === title)
      if (at < 0) throw new Error(`README.md has no section "${title}"`)
      add(group, title, 'README.md', sections.splice(at, 1)[0].tokens)
    }
  }
  if (sections.length) throw new Error(`web/build/docs.js does not list the README section "${sections[0].title}"`)
  const whole = (file) => marked.lexer(read(file)).filter((t) => t.type !== 'heading' || t.depth > 1)
  add('Administer', 'Security', 'SECURITY.md', whole('SECURITY.md'))
  add('Administer', 'All settings', 'examples/vramd.toml', [{ type: 'code', text: read('examples/vramd.toml').trimEnd() }])
  add('About', 'Changelog', 'CHANGELOG.md', whole('CHANGELOG.md'))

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
      case 'table': {
        const row = (cells, tag) => ['tr', null, ...cells.map((c) => [tag, null, ...kids(c.tokens)])]
        return ['table', null, ['thead', null, row(t.header, 'th')], ['tbody', null, ...t.rows.map((r) => row(r, 'td'))]]
      }
      case 'link': {
        if (/^https:/.test(t.href)) return ['a', { href: t.href }, ...kids(t.tokens)]
        const [path, id = ''] = t.href.split('#')
        const to = anchors[`${path || file}#${id}`]
        if (!to && !path) throw new Error(`${file} links to #${id}, which does not exist`)
        return ['a', { href: to ?? REPO + t.href }, ...kids(t.tokens)]
      }
      default: throw new Error(`${file}: Markdown "${t.type}" is not supported in the web docs`)
    }
  }
  return pages.map(({ tokens, file, ...page }) => {
    const nodes = tokens.map((t) => node(t, file)).filter(Boolean)
    return { ...page, source: REPO + file, nodes, text: nodes.map(plain).join(' ').replace(/\s+/g, ' ') }
  })
}

export const docsPlugin = () => ({
  name: 'vramd-docs',
  resolveId: (id) => (id === 'virtual:docs' ? '\0docs' : null),
  load(id) {
    if (id !== '\0docs') return null
    for (const f of ['README.md', 'SECURITY.md', 'CHANGELOG.md', 'examples/vramd.toml']) this.addWatchFile(new URL(f, ROOT).pathname)
    return `export default ${JSON.stringify(buildDocs())}`
  },
})
