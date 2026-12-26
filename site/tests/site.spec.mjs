import { expect, test } from '@playwright/test'
import AxeBuilder from '@axe-core/playwright'
import { BASE, SIDEBAR } from '../sidebar.js'
import { checkLinks } from '../scripts/check-links.js'

const ORIGIN = 'http://127.0.0.1:6341'
const ALL_PAGES = [
  `${BASE}/`,
  ...SIDEBAR.flatMap((group) => group.items.map((item) => `${BASE}/${item.id}/`)),
]
const AXE_PAGES = [
  `${BASE}/`,
  `${BASE}/overview/`,
  `${BASE}/using-it/`,
  `${BASE}/how-it-works/`,
  `${BASE}/troubleshooting/`,
]
const NARROW_PAGES = [
  `${BASE}/`,
  `${BASE}/how-it-works/`,
  `${BASE}/overview/`,
  `${BASE}/using-it/`,
  `${BASE}/scheduling/`,
  `${BASE}/limits-and-fair-share/`,
  `${BASE}/troubleshooting/`,
  `${BASE}/web-api/`,
]

function chunk(list, parts) {
  const size = Math.ceil(list.length / parts)
  return Array.from({ length: parts }, (_, i) => list.slice(i * size, (i + 1) * size)).filter((g) => g.length)
}

function watchPage(page) {
  const consoleErrors = []
  const pageErrors = []
  const externalRequests = []

  page.on('console', (msg) => {
    if (msg.type() === 'error') consoleErrors.push(msg.text())
  })
  page.on('pageerror', (err) => {
    pageErrors.push(String(err))
  })
  page.on('request', (req) => {
    const url = req.url()
    if (/^https?:\/\//.test(url) && !url.startsWith(`${ORIGIN}/`)) {
      externalRequests.push(url)
    }
  })

  return {
    assertClean(context) {
      expect(consoleErrors, `${context}: console errors`).toEqual([])
      expect(pageErrors, `${context}: page errors`).toEqual([])
      expect(externalRequests, `${context}: external requests`).toEqual([])
    },
  }
}

test('static dist links, anchors, assets, sitemap, and 404 resolve', () => {
  const result = checkLinks()
  expect(result.files).toBeGreaterThanOrEqual(ALL_PAGES.length)
  expect(result.links).toBeGreaterThan(0)
})

for (const [idx, group] of chunk(ALL_PAGES, 4).entries()) {
  test(`sidebar pages group ${idx + 1} return 200 with one h1 and metadata`, async ({ page }) => {
    const watcher = watchPage(page)

    for (const path of group) {
      const res = await page.goto(path, { waitUntil: 'networkidle' })
      expect(res?.status(), `${path} status`).toBe(200)
      await expect(page.locator('h1'), `${path} h1 count`).toHaveCount(1)
      await expect(page.locator('link[rel="canonical"]'), `${path} canonical`).toHaveCount(1)
      await expect(page.locator('meta[property="og:title"]'), `${path} og:title`).toHaveCount(1)
      await expect(page.locator('meta[property="og:description"]'), `${path} og:description`).toHaveCount(1)
    }

    watcher.assertClean(`sidebar pages group ${idx + 1}`)
  })
}

test('search finds "grace"', async ({ page }) => {
  const watcher = watchPage(page)
  await page.goto(`${BASE}/overview/`, { waitUntil: 'networkidle' })

  const openSearch = page.locator('site-search button[data-open-modal]').first()
  await openSearch.click()
  const input = page.locator('.pagefind-ui__search-input')
  await input.waitFor({ state: 'visible' })
  await input.fill('grace')

  const results = page.locator('.pagefind-ui__result')
  await expect(results.first()).toBeVisible({ timeout: 10000 })
  // Placeholders come first.
  await expect(page.locator('.pagefind-ui__results')).toContainText(/grace/i, { timeout: 10000 })

  watcher.assertClean('search')
})

test('scenario stepping works by keyboard and announces steps', async ({ page }) => {
  const watcher = watchPage(page)
  await page.goto(`${BASE}/how-it-works/`, { waitUntil: 'networkidle' })

  const live = page.locator('[data-hiw-live]')
  await expect(live).toHaveAttribute('aria-live', 'polite')
  await expect(live).toContainText('Step 1 of 5')

  const next = page.locator('[data-hiw-next]')
  await next.focus()
  await page.keyboard.press('Enter')
  await expect(live).toContainText('Step 2 of 5')

  const back = page.locator('[data-hiw-back]')
  await back.focus()
  await page.keyboard.press('Enter')
  await expect(live).toContainText('Step 1 of 5')

  const select = page.locator('[data-hiw-select]')
  await select.focus()
  await page.keyboard.press('ArrowDown')
  await expect(select).not.toHaveValue('0')
  await expect(live).toContainText('Step 1 of ')

  watcher.assertClean('how-it-works keyboard')
})

test('how-it-works shows first scenario steps without JavaScript', async ({ browser }) => {
  const context = await browser.newContext({ javaScriptEnabled: false })
  const page = await context.newPage()
  await page.goto(`${ORIGIN}${BASE}/how-it-works/`, { waitUntil: 'domcontentloaded' })

  const steps = page.locator('[data-hiw-step][data-s="0"]')
  await expect(steps).toHaveCount(5)
  for (let i = 0; i < 5; i += 1) {
    await expect(steps.nth(i)).toBeVisible()
  }
  await expect(steps.first()).toContainText('The LLM server has GPU 0 to itself')
  await expect(steps.last()).toContainText('The render ends')
  await expect(page.locator('.hiw-js').first()).toBeHidden()

  await context.close()
})

for (const mode of ['light', 'dark']) {
  for (const path of AXE_PAGES) {
    test(`axe ${mode}: ${path}`, async ({ page }) => {
      const watcher = watchPage(page)
      await page.addInitScript((theme) => {
        window.localStorage.setItem('starlight-theme', theme)
      }, mode)

      await page.goto(path, { waitUntil: 'networkidle' })
      const applied = await page.evaluate(() => document.documentElement.getAttribute('data-theme'))
      expect(applied, `${path} theme`).toBe(mode)

      const results = await new AxeBuilder({ page }).analyze()
      const bad = results.violations.filter((v) => v.impact === 'serious' || v.impact === 'critical')
      expect(bad, `${path} (${mode}) axe violations`).toEqual([])

      watcher.assertClean(`axe ${mode} ${path}`)
    })
  }
}

test('no horizontal page scroll at 360px width', async ({ page }) => {
  const watcher = watchPage(page)
  await page.setViewportSize({ width: 360, height: 800 })

  for (const path of NARROW_PAGES) {
    await page.goto(path, { waitUntil: 'networkidle' })
    const overflow = await page.evaluate(() => ({
      scrollWidth: document.documentElement.scrollWidth,
      clientWidth: document.documentElement.clientWidth,
    }))
    expect(overflow.scrollWidth, `${path} scrollWidth at 360px`).toBeLessThanOrEqual(overflow.clientWidth)
  }

  watcher.assertClean('360px overflow')
})
