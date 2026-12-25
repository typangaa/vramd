import { readFileSync, readdirSync } from 'node:fs'
import { test, expect, login, mock } from './helpers.js'

test('overview displays summary, segmented bars, holders, services, and jobs', async ({ page }) => {
  await login(page, 'admin')
  await expect(page.getByRole('heading', { name: 'Overview' })).toBeVisible()
  await expect(page.getByText('Cards free')).toBeVisible()
  await expect(page.getByText('Jobs running')).toBeVisible()
  await expect(page.getByText('Jobs waiting')).toBeVisible()
  await expect(page.getByText('LLM servers up')).toBeVisible()

  await expect(page.getByRole('heading', { name: 'GPU 0' })).toBeVisible()
  await expect(page.getByRole('heading', { name: 'GPU 1' })).toBeVisible()
  await expect(page.getByText('Drained: fan')).toBeVisible()
  await expect(page.locator('.vram-bar')).toHaveCount(2)
  await expect(page.getByRole('heading', { name: 'Host' })).toBeVisible()
  await expect(page.getByRole('heading', { name: 'LLM services' })).toBeVisible()
  await expect(page.getByRole('rowheader', { name: 'llm' })).toBeVisible()
  await expect(page.getByRole('heading', { name: 'Running jobs' })).toBeVisible()
  await expect(page.getByRole('heading', { name: 'Waiting jobs, oldest first' })).toBeVisible()
  await expect(page.getByLabel('Machine summary')).toBeVisible()
})

test('[T1] overview waiting jobs panel shows 8 oldest by numeric id', async ({ page, request }) => {
  await mock(request, { extra_queued: '12' })
  await login(page, 'admin')
  const panel = page.locator('section.card', { has: page.getByRole('heading', { name: 'Waiting jobs, oldest first' }) })
  const ids = await panel.locator('.job-list-main a.mono').allTextContents()
  expect(ids).toHaveLength(8)
  expect(ids[0]).toBe('#138')
  const nums = ids.map((s) => Number(s.slice(1)))
  expect(nums).toEqual([...nums].sort((a, b) => a - b))
  expect(ids).not.toContain('#212')
})

test('[T2] overview shows 200+ when next_before is non-null and personal labels for non-admin', async ({ page, request }) => {
  await mock(request, { extra_queued: '205', extra_running: '205' })
  await login(page, 'admin')
  const summary = page.getByLabel('Machine summary')
  await expect(summary.locator('.summary-item', { hasText: 'Jobs running' }).locator('dd')).toHaveText('200+')
  await expect(summary.locator('.summary-item', { hasText: 'Jobs waiting' }).locator('dd')).toHaveText('200+')

  await page.getByRole('button', { name: 'Log out' }).click()
  await login(page, 'alice')
  await expect(summary.getByText('Your jobs running')).toBeVisible()
  await expect(summary.getByText('Your jobs waiting')).toBeVisible()
  await expect(page.getByRole('heading', { name: 'Your running jobs' })).toBeVisible()
  await expect(page.getByRole('heading', { name: 'Your waiting jobs, oldest first' })).toBeVisible()
})

test('[T3] cards free excludes cards with > 1024 MiB used outside vramd', async ({ page, request }) => {
  await mock(request, { no_services: '1', no_jobs: '1', unknown_vram: '6144' })
  await login(page, 'admin')
  const freeItem = page.getByLabel('Machine summary').locator('.summary-item', { hasText: 'Cards free' }).locator('dd')
  await expect(freeItem).toHaveText('0 / 2')

  await mock(request, { no_services: '1', no_jobs: '1', unknown_vram: '1024' })
  await page.reload()
  await expect(freeItem).toHaveText('1 / 2')
})

test('overview handles empty states, unknown VRAM, whole-card jobs, and non-admin bar legend', async ({ page, request }) => {
  await mock(request, { no_gpus: '1', no_services: '1', no_jobs: '1' })
  await login(page, 'admin')
  await expect(page.getByText('No GPUs detected. vramd schedules CPU and RAM only.')).toBeVisible()
  await expect(page.getByText('No services configured.')).toBeVisible()
  await expect(page.getByText('No jobs running.')).toBeVisible()
  await expect(page.getByText('No jobs waiting.')).toBeVisible()

  await mock(request, { no_gpus: '0', no_services: '1', no_jobs: '1', unknown_vram: '6144' })
  await page.reload()
  await expect(page.locator('.holders').first()).toContainText('Outside vramd')

  await mock(request, { no_services: '0', no_jobs: '0', unknown_vram: '320', whole_card: '1' })
  await page.reload()
  await expect(page.locator('.holders').first()).toContainText('whole card')

  await page.getByRole('button', { name: 'Log out' }).click()
  await login(page, 'alice')
  const gpu0 = page.locator('section.gpu-card').first()
  const gpu1 = page.locator('section.gpu-card').nth(1)
  await expect(gpu0.locator('.key')).toContainText('Job')
  await expect(gpu1.locator('.key')).toContainText('Not reserved')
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
  expect(scrollHeight).toBeLessThan(1400)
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

  await page.getByRole('link', { name: 'Last 7 days' }).click()
  await expect(page).toHaveURL(/days=7/)
  await expect(page.getByText('7 days')).toBeVisible()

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
  await expect(page.locator('.docs nav a').first()).toBeVisible()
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
