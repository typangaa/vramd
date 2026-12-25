import { mkdirSync, readFileSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { GENERATED } from '../sidebar.js'
import { assertAllPagesListed, normalizeDocLinks, stripLeadingH1 } from './docs-shared.js'

const SITE_DIR = fileURLToPath(new URL('../', import.meta.url))
const ROOT_DIR = fileURLToPath(new URL('../../', import.meta.url))
const DOCS_DIR = join(SITE_DIR, 'src/content/docs')
const REPO_EDIT = 'https://github.com/typangaa/vramd/edit/main/'

mkdirSync(DOCS_DIR, { recursive: true })

assertAllPagesListed(DOCS_DIR)

for (const [id, meta] of Object.entries(GENERATED)) {
  const raw = readFileSync(join(ROOT_DIR, meta.source), 'utf8')
  const frontmatter = [
    '---',
    `title: ${JSON.stringify(meta.title)}`,
    `description: ${JSON.stringify(meta.description)}`,
    `editUrl: ${JSON.stringify(REPO_EDIT + meta.source)}`,
    '---',
    '',
  ].join('\n')

  let body
  if (meta.kind === 'toml') {
    body = `Complete annotated example configuration from \`${meta.source}\`.\n\n\`\`\`toml\n${raw.trimEnd()}\n\`\`\`\n`
  } else {
    body = normalizeDocLinks(stripLeadingH1(raw)).trimEnd() + '\n'
  }

  writeFileSync(join(DOCS_DIR, `${id}.md`), `${frontmatter}${body}`, 'utf8')
}

console.log(`Generated ${Object.keys(GENERATED).length} page(s) in site/src/content/docs/`)
