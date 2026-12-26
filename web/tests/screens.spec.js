import { readFileSync, readdirSync } from 'node:fs'
import { test, expect, login, mock } from './helpers.js'

const summary = (page) => page.getByLabel('Machine summary')
const lane = (page, name) => page.locator('.lanes > div', { has: page.getByRole('heading', { name, exact: true }) })

test('overview shows a lane for each card, RAM and CPU, what waits, and the LLM servers', async ({ page }) => {
  await login(page, 'admin')
  await expect(page.getByRole('heading', { name: 'Overview' })).toBeVisible()
  await expect(summary(page)).toHaveText('No card free · 3 running, 4 waiting')
  const gpu0 = lane(page, 'GPU 0')
  await expect(gpu0.getByRole('button', { name: /^rerank, .* to now$/ })).toBeVisible()
  await expect(gpu0.getByText(/^Until \d\d:\d\d at most$/)).toBeVisible()
  await expect(lane(page, 'GPU 1')).toContainText('Drained: fan')
  await expect(lane(page, 'GPU 1')).toContainText('uses 5.0 GiB outside vramd')
  await expect(lane(page, 'RAM')).toContainText('251.5 GiB')
  await expect(lane(page, 'RAM').getByRole('img').locator('path').first()).toBeAttached()
  await expect(lane(page, 'CPU')).toContainText('6 reserved')
  await expect(page.getByRole('heading', { name: 'LLM servers' })).toBeVisible()
  await expect(page.getByRole('rowheader', { name: 'llm' })).toBeVisible()
})

test('picking a block or a legend entry shows that program', async ({ page }) => {
  await login(page, 'admin')
  const card = page.getByLabel('Selected program')
  const block = lane(page, 'GPU 0').getByRole('button', { name: /^oom-run/ })
  await block.click()
  await expect(block).toHaveAttribute('aria-pressed', 'true')
  await expect(card).toContainText('oom-run #133')
  await expect(card).toContainText('RAM peak12.8 GiB')
  await expect(card.getByRole('link', { name: 'Open job' })).toHaveAttribute('href', '#/jobs/133')
  await lane(page, 'RAM').getByRole('button', { name: /^llm/ }).click()
  await expect(card).toContainText('LLM server, GPU 1')
  await expect(card).toContainText('RAM now40.0 GiB')
  await page.getByRole('radio', { name: '24 hours' }).click()
  await expect(lane(page, 'GPU 0').locator('[title^="train-110"]')).toBeVisible()
})

test('[T1] the waiting table shows the 8 oldest by numeric id', async ({ page, request }) => {
  await mock(request, { extra_queued: '12' })
  await login(page, 'admin')
  const ids = page.locator('.waiting tbody a')
  await expect(ids).toHaveCount(8)
  const nums = (await ids.allTextContents()).map((s) => Number(s.slice(1)))
  expect(nums[0]).toBe(138)
  expect(nums).toEqual([...nums].sort((a, b) => a - b))
  await expect(page.getByRole('link', { name: '8 more' })).toBeVisible()
})

test('[T2] overview shows 200+ when there are more, and says whose jobs a user sees', async ({ page, request }) => {
  await mock(request, { extra_queued: '205', extra_running: '205' })
  await login(page, 'admin')
  await expect(summary(page)).toContainText('200+ running, 200+ waiting')
  await page.getByRole('button', { name: 'Log out' }).click()
  await login(page, 'alice')
  await expect(summary(page)).toContainText('waiting (yours)')
})

test('[T3] a card with more than 1024 MiB used outside vramd is not free', async ({ page, request }) => {
  await mock(request, { no_services: '1', no_jobs: '1', unknown_vram: '6144' })
  await login(page, 'admin')
  await expect(summary(page)).toContainText('No card free')
  await expect(lane(page, 'GPU 0').getByRole('button', { name: /^blender/ })).toBeVisible()
  await mock(request, { unknown_vram: '1024' })
  await page.reload()
  await expect(summary(page)).toContainText('1 of 2 cards free')
})

test('overview and usage work with no cards, services, jobs or measurements', async ({ page, request }) => {
  await mock(request, { no_gpus: '1', no_services: '1', no_jobs: '1', unmeasured: '1' })
  await login(page, 'admin')
  await expect(page.getByText('No GPUs detected. vramd schedules CPU and RAM only.')).toBeVisible()
  await expect(page.getByText('No services configured.')).toBeVisible()
  await expect(page.getByText('No jobs waiting.')).toBeVisible()
  await page.goto('/#/usage?tab=log')
  await expect(page.getByText('Nothing measured yet.')).toBeVisible()
  await expect(page.getByText('Nothing ran in this time.')).toBeVisible()
})

test('usage shows each program over time, now and in the history log', async ({ page }) => {
  await login(page, 'admin')
  await page.goto('/#/usage')
  const now = page.getByLabel('Programs using the machine now')
  await expect(now.locator('tr', { hasText: 'render-a' })).toContainText('GPU 018.0 GiB6.4 GiB2.4 cores')
  await expect(now.locator('tr', { hasText: 'firefox' })).toContainText('Outside vramdNo card—5.5 GiB')

  await expect(page.getByRole('heading', { name: 'RAM by program' })).toBeVisible()
  await page.getByRole('radio', { name: 'VRAM' }).click()
  await expect(page.getByText('Full height is 47.0 GiB')).toBeVisible()

  // The same values by pointer and by keyboard.
  const chart = page.getByRole('slider', { name: 'Point in time' })
  const box = await chart.boundingBox()
  await page.mouse.move(box.x + box.width - 2, box.y + 50)
  await expect(page.locator('.tip')).toContainText('render-a')
  await page.mouse.move(0, 0)
  await expect(page.locator('.tip')).toHaveCount(0)
  await chart.focus()
  await page.keyboard.press('End')
  await expect(chart).toHaveAttribute('aria-valuetext', /render-a \d+\.\d GiB/)
  await page.keyboard.press('Home')
  await expect(chart).not.toHaveAttribute('aria-valuetext', /render-a/)

  await page.getByRole('tab', { name: 'History log' }).click()
  await expect(page).toHaveURL(/tab=log/)
  const log = page.getByLabel('History log', { exact: true }).locator('tbody tr')
  await page.getByPlaceholder('Find a job or program').fill('oom')
  await expect(log).toHaveCount(1)
  await expect(log).toContainText('8.0 GiB12.8 GiB2.3failed')
  await page.getByPlaceholder('Find a job or program').fill('tts')
  await expect(log).toContainText('LLM servertts')
  await expect(log).toContainText('stopped')
  await page.goBack()
  await expect(now).toBeVisible()
})

test('[T5] banners distinguish network loss, HTTP error, and stopped polling without duplicates', async ({ page, request, guard }) => {
  guard.allowHttp(503)
  guard.allowHttp(404)
  guard.allowNetworkError()
  await login(page, 'admin')
  await expect(page.getByRole('heading', { name: 'GPU 0' })).toBeVisible()

  // Network abort on Overview -> Jobs -> Job detail
  await page.route('**/api/**', (route) => route.abort('failed'))
  await expect(page.getByText(/Connection lost, showing data from \d{2}:\d{2}:\d{2}, trying again\./)).toBeVisible()
  await expect(page.locator('.conn-banner')).toHaveCount(1)
  await page.unroute('**/api/**')
  await expect(page.locator('.conn-banner')).toHaveCount(0, { timeout: 10000 })

  // HTTP 503 shows its own message and only one banner on Jobs
  await page.goto('/#/jobs')
  await expect(page.getByRole('heading', { name: 'Jobs', exact: true })).toBeVisible()
  await mock(request, { fail: '1' })
  await expect(page.locator('.conn-banner')).toHaveCount(1)
  await expect(page.locator('.conn-banner')).toContainText('Service temporarily unavailable.')
  await expect(page.locator('.conn-banner')).toContainText('trying again.')
  await expect(page.locator('.conn-banner')).not.toContainText('Connection lost')
  await mock(request, { fail: '0' })
  await expect(page.locator('.conn-banner')).toHaveCount(0, { timeout: 10000 })

  // HTTP 404 when polling stops (job pruned) does not say "trying again" or "Connection lost"
  await page.goto('/#/jobs/135')
  await expect(page.getByRole('heading', { name: /Job 135/ })).toBeVisible()
  await mock(request, { no_jobs: '1' })
  await expect(page.locator('.conn-banner')).toHaveCount(1, { timeout: 10000 })
  await expect(page.locator('.conn-banner')).toContainText('no such job')
  await expect(page.locator('.conn-banner')).not.toContainText('trying again')
  await expect(page.locator('.conn-banner')).not.toContainText('Connection lost')
})

test('[T10] usage 90-day page height stays compact at 1440x900', async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 })
  await login(page, 'admin')
  await page.goto('/#/usage?days=90')
  await expect(page.getByRole('heading', { name: 'GPU-hours per day' })).toBeVisible()
  const scrollHeight = await page.evaluate(() => document.documentElement.scrollHeight)
  expect(scrollHeight).toBeLessThan(1500)
})

test('[T11] usage charts have one tab stop, arrow/Home/End navigation, and round axis ticks', async ({ page }) => {
  await login(page, 'admin')
  await page.goto('/#/usage?days=30')
  await expect(page.getByRole('heading', { name: 'GPU-hours per day' })).toBeVisible()
  await expect(page.getByRole('heading', { name: 'CPU-hours per day' })).toBeVisible()

  const cards = page.locator('.chart-card')
  await expect(cards).toHaveCount(2)
  await expect(cards.nth(0).locator('[tabindex="0"]')).toHaveCount(1)
  await expect(cards.nth(1).locator('[tabindex="0"]')).toHaveCount(1)

  const gpuTicks = await cards.nth(0).locator('text.chart-axis[text-anchor="end"]').allTextContents()
  const cpuTicks = await cards.nth(1).locator('text.chart-axis[text-anchor="end"]').allTextContents()
  expect(gpuTicks).toEqual(['0', '25', '50'])
  expect(cpuTicks).toEqual(['0', '50', '100'])

  const chart = cards.nth(0).locator('.bar-chart')
  const readout = cards.nth(0).locator('.chart-readout')
  await chart.focus()
  const firstText = await readout.textContent()
  expect(firstText).toMatch(/\d{4}-\d{2}-\d{2}: .* h/)
  await page.keyboard.press('ArrowRight')
  const secondText = await readout.textContent()
  expect(secondText).not.toBe(firstText)
  await page.keyboard.press('ArrowLeft')
  await expect(readout).toHaveText(firstText)
  await page.keyboard.press('End')
  const lastText = await readout.textContent()
  expect(lastText).not.toBe(firstText)
  await page.keyboard.press('Home')
  await expect(readout).toHaveText(firstText)
})

test('usage screen supports period URL navigation and admin sortable table', async ({ page }) => {
  await login(page, 'admin')
  await page.getByRole('link', { name: 'Usage' }).click()
  await expect(page.getByRole('heading', { name: 'Usage' })).toBeVisible()

  await page.getByRole('tab', { name: 'Per day' }).click()
  await page.getByRole('link', { name: 'Last 7 days' }).click()
  await expect(page).toHaveURL(/days=7/)
  await expect(page.getByText(/CPU-hours in 7 days/)).toBeVisible()

  await page.getByRole('link', { name: 'Last 90 days' }).click()
  await expect(page).toHaveURL(/days=90/)
  await page.goBack()
  await expect(page).toHaveURL(/days=7/)

  // Sortable per-user table
  const userSort = page.getByRole('button', { name: 'User' })
  await userSort.click()
  await expect(userSort.locator('..')).toHaveAttribute('aria-sort', 'ascending')
  await expect(page.getByRole('region', { name: 'Usage per user table' }).locator('tbody th[scope="row"]').first()).toHaveText('alice')
  await expect(page.getByRole('link', { name: 'More in docs' })).toHaveAttribute('href', '#/docs/limits-and-fair-share')
})

test('docs work signed out, search filters pages, and how-it-works steps work', async ({ page }) => {
  await page.goto('/#/docs')
  await expect(page.getByRole('heading', { name: 'How it works' })).toBeVisible()
  await page.getByRole('button', { name: 'Next step' }).click()
  await expect(page.getByText(/Step 2 of/)).toBeVisible()

  await page.locator('#docs-search').fill('quota')
  await expect(page.locator('.docs-nav a').first()).toBeVisible()
})

test('every link from the app into the docs has a target', async ({ page }) => {
  const src = new URL('../src/', import.meta.url)
  const code = readdirSync(src).map((f) => readFileSync(new URL(f, src), 'utf8')).join('')
  const links = new Set([...code.matchAll(/"(#\/docs\/[\w/-]+)"/g)].map((m) => m[1]))
  expect(links.size).toBeGreaterThan(3)
  for (const link of links) {
    await page.goto(`/${link}`)
    await expect(page.locator('article h1'), link).toBeVisible()
    const section = link.split('/')[3]
    if (section) await expect(page.locator(`article [id="${section}"]`), link).toBeVisible()
  }
})
