import { test, expect, login, mock } from './helpers.js'

test('log viewer supports follow, search, wrap, and download with truncation notice', async ({ page, request }) => {
  await mock(request, { long_log: '1' })
  await login(page, 'admin')
  await page.goto('/#/jobs/135')

  await expect(page.getByText('Showing only the last part of the log.')).toBeVisible()
  const logBox = page.getByLabel('Job log')
  await expect(logBox).toContainText('CHECKPOINT_OMEGA')

  // Scroll up pauses follow; jump to end turns it back on.
  await logBox.evaluate((el) => { el.scrollTop = 0; el.dispatchEvent(new Event('scroll')) })
  await expect(page.getByRole('button', { name: 'Follow: Off' })).toBeVisible()
  await page.getByRole('button', { name: 'Jump to end' }).click()
  await expect(page.getByRole('button', { name: 'Follow: On' })).toBeVisible()

  // Wrap toggle
  const wrapBtn = page.getByRole('button', { name: 'Wrap: On' })
  await wrapBtn.click()
  await expect(page.getByRole('button', { name: 'Wrap: Off' })).toBeVisible()

  // Search with match count and next/prev
  await page.getByLabel('Search loaded log').fill('CHECKPOINT_OMEGA')
  await expect(page.locator('.match-count')).toContainText('1 / 2')
  await page.getByRole('button', { name: 'Next' }).click()
  await expect(page.locator('.match-count')).toContainText('2 / 2')
  await page.getByRole('button', { name: 'Prev' }).click()
  await expect(page.locator('.match-count')).toContainText('1 / 2')

  // Download
  const [download] = await Promise.all([
    page.waitForEvent('download'),
    page.getByRole('button', { name: 'Download' }).click(),
  ])
  expect(download.suggestedFilename()).toBe('vramd-job-135.log')
})

test('[T4] non-ASCII UTF-8 log is not falsely marked as truncated', async ({ page, request }) => {
  await mock(request, { long_log: 'utf8' })
  await login(page, 'admin')
  await page.goto('/#/jobs/135')
  await expect(page.getByLabel('Job log')).toContainText('██████████')
  await expect(page.getByText('Showing only the last part of the log.')).toHaveCount(0)
})

test('log viewer stays responsive with 200,000-character log', async ({ page, request }) => {
  await mock(request, { long_log: '200k' })
  await login(page, 'admin')
  await page.goto('/#/jobs/141')

  await expect(page.getByText('Showing only the last part of the log.')).toBeVisible({ timeout: 10000 })
  const len = await page.getByLabel('Job log').evaluate((el) => el.textContent.length)
  expect(len).toBeLessThanOrEqual(200000)

  await page.getByLabel('Search loaded log').fill('CHECKPOINT_ALPHA')
  await expect(page.locator('.match-count')).toContainText('/')
})

test('admin drain with preempt shows left jobs and resume restores GPU', async ({ page }) => {
  await login(page, 'admin')
  await page.getByRole('link', { name: 'Admin' }).click()
  await expect(page.getByRole('heading', { name: 'Admin' })).toBeVisible()

  const gpu0 = page.locator('section.card', { hasText: 'GPU 0' })
  await gpu0.getByLabel('Reason').fill('maintenance')
  await gpu0.getByLabel(/Also stop its LLM servers/).check()
  await gpu0.getByRole('button', { name: 'Drain GPU 0' }).click()
  await expect(page.getByRole('dialog')).toContainText('Drain GPU 0?')
  await page.getByRole('dialog').getByRole('button', { name: 'Drain' }).click()

  await expect(page.getByText('Drained GPU 0')).toBeVisible()
  await expect(gpu0.getByText('Jobs remaining on GPU 0')).toBeVisible()
  await expect(gpu0.getByText('Job 135')).toBeVisible()

  await gpu0.getByRole('button', { name: 'Resume GPU 0' }).click()
  await expect(page.getByRole('dialog')).toContainText('Resume GPU 0?')
  await page.getByRole('dialog').getByRole('button', { name: 'Resume' }).click()
  await expect(page.getByText('Resumed GPU 0')).toBeVisible()
  await expect(gpu0.getByText('accepts jobs')).toBeVisible()
})
