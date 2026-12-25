import { readdirSync } from 'node:fs'
import { ALL_IDS } from '../sidebar.js'

export const stripLeadingH1 = (text) => text.replace(/^# [^\n]+\n+/, '')

export const normalizeDocLinks = (text) =>
  text.replace(/\(site\/src\/content\/docs\/([a-z0-9-]+\.md(?:#[^)]*)?)\)/g, '($1)')

export function assertAllPagesListed(docsDir) {
  for (const entry of readdirSync(docsDir)) {
    if (!entry.endsWith('.md')) continue
    const id = entry.slice(0, -3)
    if (!ALL_IDS.has(id)) {
      throw new Error(`site/src/content/docs/${entry} is not listed in site/sidebar.js`)
    }
  }
}
