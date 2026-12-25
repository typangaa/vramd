import { defineConfig } from 'astro/config'
import { satteri } from '@astrojs/markdown-satteri'
import starlight from '@astrojs/starlight'
import { BASE, SIDEBAR } from './sidebar.js'
import { satteriDocsLinks } from './scripts/docs-links.js'

const sidebar = SIDEBAR.map((group) => ({
  label: group.label,
  items: group.items.map((item) =>
    item.interactive
      ? { label: item.label, link: `/${item.id}/` }
      : { label: item.label, slug: item.id },
  ),
}))

export default defineConfig({
  site: 'https://typangaa.github.io',
  base: BASE,
  markdown: {
    processor: satteri({
      mdastPlugins: [satteriDocsLinks()],
    }),
  },
  integrations: [
    starlight({
      title: 'vramd',
      description: 'Single-machine GPU, CPU and RAM scheduler that makes local LLM servers yield to renders and training.',
      favicon: '/favicon.svg',
      components: {
        SiteTitle: './src/components/SiteTitle.astro',
        Hero: './src/components/Hero.astro',
      },
      expressiveCode: {
        defaultProps: {
          frame: 'none',
        },
        styleOverrides: {
          borderRadius: '8px',
          borderColor: 'var(--vramd-line)',
          frames: {
            editorBackground: 'var(--vramd-surface)',
            terminalBackground: 'var(--vramd-surface)',
            frameBoxShadowCssValue: 'none',
          },
        },
      },
      social: [
        { icon: 'github', label: 'GitHub', href: 'https://github.com/typangaa/vramd' },
      ],
      editLink: {
        baseUrl: 'https://github.com/typangaa/vramd/edit/main/site/',
      },
      lastUpdated: true,
      tableOfContents: true,
      pagination: true,
      pagefind: true,
      customCss: ['./src/styles/theme.css'],
      sidebar,
    }),
  ],
})
