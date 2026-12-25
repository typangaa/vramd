import { test, expect, login, checkAxe, checkNoOverflow } from './helpers.js'

const SCREENS = [
  ['overview', '/#/', 'Overview'],
  ['jobs', '/#/jobs', 'Jobs'],
  ['job-detail', '/#/jobs/135', /Job 135/],
  ['usage', '/#/usage', 'Usage'],
  ['history', '/#/usage?hours=168&tab=log', 'Usage'],
  ['per-day', '/#/usage?days=30', 'Usage'],
  ['admin', '/#/admin', 'Admin'],
  ['docs', '/#/docs', 'How it works'],
]

test('keyboard path works across skip link, nav, job detail, and cancel dialog escape', async ({ page }) => {
  await login(page, 'admin')
  await page.keyboard.press('Tab')
  const skip = page.getByRole('button', { name: 'Skip to content' })
  await expect(skip).toBeFocused()
  await page.keyboard.press('Enter')
  await expect(page.locator('main')).toBeFocused()

  const jobsLink = page.getByRole('link', { name: 'Jobs' })
  await jobsLink.focus()
  await page.keyboard.press('Enter')
  await expect(page.getByRole('heading', { name: 'Jobs', exact: true })).toBeVisible()

  const jobLink = page.getByRole('link', { name: 'Job 135' }).first()
  await jobLink.focus()
  await page.keyboard.press('Enter')
  await expect(page.getByRole('heading', { name: /Job 135/ })).toBeVisible()

  const cancelBtn = page.getByRole('button', { name: 'Cancel job 135' })
  await cancelBtn.focus()
  await page.keyboard.press('Enter')
  await expect(page.getByRole('dialog')).toBeVisible()
  await page.keyboard.press('Escape')
  await expect(page.getByRole('dialog')).toHaveCount(0)
})

for (const theme of ['light', 'dark']) {
  test(`no serious/critical axe violations on every screen (${theme})`, async ({ page }) => {
    await page.goto('/')
    await page.getByRole('radio', { name: theme === 'dark' ? 'Dark' : 'Light' }).click()
    await expect(page.getByRole('heading', { name: 'Sign in to vramd' })).toBeVisible()
    await checkAxe(page, `signed-out (${theme})`)

    await login(page, 'admin')
    for (const [name, hash, heading] of SCREENS) {
      await page.goto(hash)
      await expect(page.getByRole('heading', { name: heading })).toBeVisible()
      await expect(page.locator('[aria-busy]')).toHaveCount(0)
      await checkAxe(page, `${name} (${theme})`)
    }
  })
}

for (const width of [360, 768, 1440]) {
  test(`no horizontal overflow at ${width}px on every screen`, async ({ page }) => {
    await page.setViewportSize({ width, height: 844 })
    await page.goto('/')
    await expect(page.getByRole('heading', { name: 'Sign in to vramd' })).toBeVisible()
    await checkNoOverflow(page, width)

    await login(page, 'admin')
    for (const [, hash, heading] of SCREENS) {
      await page.goto(hash)
      await expect(page.getByRole('heading', { name: heading })).toBeVisible()
      await expect(page.locator('[aria-busy]')).toHaveCount(0)
      await checkNoOverflow(page, width)
    }
  })
}

test('phone header fits in two rows at 360px', async ({ page }) => {
  await page.setViewportSize({ width: 360, height: 900 })
  await login(page, 'admin')
  const rows = await page.evaluate(() => {
    const header = document.querySelector('.site-header')
    const centers = [
      ...header.querySelectorAll('.brand-link, .header-tools, .main-nav a'),
    ].map((el) => {
      const r = el.getBoundingClientRect()
      return Math.round((r.top + r.bottom) / 2)
    })
    const buckets = []
    for (const c of centers) {
      if (!buckets.some((b) => Math.abs(b - c) <= 4)) buckets.push(c)
    }
    return buckets.length
  })
  expect(rows).toBeLessThanOrEqual(2)
})
