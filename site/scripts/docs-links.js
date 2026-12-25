import { ALL_IDS, BASE } from '../sidebar.js'

const DOC_LINK_RE = /^([a-z0-9-]+)\.md(#.*)?$/

export function satteriDocsLinks() {
  return (doc) => {
    const filePath = doc?.fileURL?.pathname || 'unknown markdown file'
    return {
      name: 'vramd-docs-links',
      link(node, ctx) {
        const url = node?.url
        if (typeof url !== 'string') return
        if (/^https?:\/\//.test(url) || /^mailto:/.test(url) || url.startsWith('#')) return
        const match = DOC_LINK_RE.exec(url)
        if (!match) {
          throw new Error(`${filePath}: unexpected relative link "${url}" (use <id>.md or a GitHub URL)`)
        }
        const [, id, hash = ''] = match
        if (!ALL_IDS.has(id)) {
          throw new Error(`${filePath}: link to unknown docs page "${url}"`)
        }
        ctx.setProperty(node, 'url', `${BASE}/${id}/${hash}`)
      },
    }
  }
}
