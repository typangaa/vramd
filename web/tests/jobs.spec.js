import { test, expect, login } from './helpers.js'

test('state filter, paging via URL, back button, and text filter work', async ({ page }) => {
  await login(page, 'admin')
  await page.getByRole('link', { name: 'Jobs' }).click()
  await expect(page.getByRole('heading', { name: 'Jobs', exact: true })).toBeVisible()

  await page.getByRole('link', { name: 'Older →' }).click()
  await expect(page).toHaveURL(/before=/)
  await page.goBack()
  await expect(page).not.toHaveURL(/before=/)

  await page.getByRole('navigation', { name: 'Job state filter' }).getByRole('link', { name: 'queued' }).click()
  await expect(page).toHaveURL(/state=queued/)
  await expect(page.locator('tbody tr')).toHaveCount(4)

  await page.getByLabel('Filter loaded page').fill('eval-after')
  await expect(page.getByText('Showing 1 of 4 loaded jobs')).toBeVisible()
  await expect(page.locator('tbody tr')).toHaveCount(1)
  await page.getByRole('button', { name: 'Clear' }).click()
  await expect(page.locator('tbody tr')).toHaveCount(4)
})

test('cancel single job and cancel array from detail show toasts', async ({ page }) => {
  await login(page, 'admin')
  await page.goto('/#/jobs')

  const cancelBtn = page.getByRole('button', { name: 'Cancel job 140' })
  await cancelBtn.click()
  await expect(page.getByRole('dialog')).toContainText('Cancel job 140?')
  await page.getByRole('dialog').getByRole('button', { name: 'Cancel job', exact: true }).click()
  await expect(page.getByText('Cancelled job 140')).toBeVisible()

  await page.goto('/#/jobs/141')
  await expect(page.getByRole('heading', { name: /Job 141/ })).toBeVisible()
  await expect(page.getByText('Part of array 141')).toBeVisible()
  await page.getByRole('button', { name: 'Cancel array 141' }).click()
  await expect(page.getByRole('dialog')).toContainText('Cancel array 141?')
  await page.getByRole('button', { name: 'Cancel all tasks' }).click()
  await expect(page.getByText('Cancelled array 141')).toBeVisible()
})

test('[T12] following Older scrolls to top and focuses main', async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 })
  await login(page, 'admin')
  await page.getByRole('link', { name: 'Jobs' }).click()
  await expect(page.getByRole('heading', { name: 'Jobs', exact: true })).toBeVisible()
  const older = page.getByRole('link', { name: 'Older →' })
  await older.scrollIntoViewIfNeeded()
  const beforeScroll = await page.evaluate(() => window.scrollY)
  expect(beforeScroll).toBeGreaterThan(0)
  await older.click()
  await expect(page).toHaveURL(/before=/)
  await expect.poll(() => page.evaluate(() => window.scrollY)).toBe(0)
  await expect(page.locator('main')).toBeFocused()
})

test('job detail shows stopping state and queued time limit without bar', async ({ page }) => {
  await login(page, 'admin')
  await page.goto('/#/jobs/134')
  await expect(page.locator('.timeline-card')).toContainText('Stopping (')
  await expect(page.getByText('Stopping because:')).toBeVisible()

  await page.goto('/#/jobs/140')
  await expect(page.locator('.timeline-card')).toContainText('Time limit 4h')
  await expect(page.locator('.timeline-card progress')).toHaveCount(0)
})

test('job detail renders untrusted HTML names strictly as text', async ({ page }) => {
  await login(page, 'admin')
  await page.goto('/#/jobs/140')
  await expect(page.getByText('<img src=x onerror=alert(1)><b>bold</b>')).toBeVisible()
  expect(await page.locator('main img').count()).toBe(0)
  expect(await page.locator('main b').count()).toBe(0)
})

test('non-admin sees no admin page, no user column, and no foreign names', async ({ page }) => {
  await login(page, 'alice')
  await expect(page.getByRole('link', { name: 'Admin' })).toHaveCount(0)
  await expect(page.getByRole('heading', { name: 'GPU 0' })).toBeVisible()
  const seen = async () => (await page.locator('main').innerHTML()).toLowerCase()
  for (const secret of ['bob', 'carol', 'notebook', 'firefox']) expect(await seen()).not.toContain(secret)

  await page.getByRole('link', { name: 'Jobs' }).click()
  await expect(page.getByRole('heading', { name: 'Jobs', exact: true })).toBeVisible()
  await expect(page.getByRole('columnheader', { name: 'User' })).toHaveCount(0)
  await expect(page.locator('tbody')).not.toContainText('bob')
  await expect(page.locator('tbody')).not.toContainText('carol')

  await page.getByRole('link', { name: 'Usage' }).click()
  await expect(page.getByText('Everything that is not yours')).toBeVisible()
  for (const secret of ['bob', 'carol', 'notebook', 'firefox']) expect(await seen()).not.toContain(secret)
  await page.getByRole('tab', { name: 'Per day' }).click()
  await expect(page.getByRole('heading', { name: 'GPU-hours per day' })).toBeVisible()
  await expect(page.getByRole('heading', { name: 'Per user' })).toHaveCount(0)
})
