import { test, expect, login, mock } from './helpers.js'

test('signed-out page shows login instructions and docs link', async ({ page }) => {
  await page.goto('/')
  await expect(page.getByRole('heading', { name: 'Sign in to vramd' })).toBeVisible()
  await expect(page.locator('code', { hasText: 'vramd web' })).toBeVisible()
  await expect(page.getByText('works once within 5 minutes')).toBeVisible()
  await expect(page.locator('code', { hasText: 'ssh -L 8787:127.0.0.1:8787 host' })).toBeVisible()
  await expect(page.getByRole('link', { name: 'Read the documentation' })).toHaveAttribute('href', '#/docs')
})

test('valid login removes code from URL and logout returns to signed-out page', async ({ page }) => {
  await login(page, 'admin')
  expect(page.url()).not.toContain('code=')
  await expect(page.getByRole('heading', { name: 'Overview' })).toBeVisible()
  await expect(page.getByText('root (admin)')).toBeVisible()

  await page.getByRole('button', { name: 'Log out' }).click()
  await expect(page.getByRole('heading', { name: 'Sign in to vramd' })).toBeVisible()
})

test('bad login code shows an error', async ({ page, guard }) => {
  guard.allowHttp(401)
  await page.goto('/#code=wrong')
  await expect(page.getByRole('alert')).toContainText('invalid or expired')
  expect(page.url()).not.toContain('code=')
})

test('401 mid-session shows ended message and relogin returns to previous page', async ({ page, request, guard }) => {
  guard.allowHttp(401)
  await login(page, 'admin')
  await page.goto('/#/jobs/135')
  await expect(page.getByRole('heading', { name: /Job 135/ })).toBeVisible()

  await mock(request, { revoke: '1' })
  // Wait for next poll to observe 401.
  await expect(page.getByRole('alert')).toHaveText('Your session has ended.')
  await expect(page.getByRole('heading', { name: 'Sign in to vramd' })).toBeVisible()

  await page.goto('/#code=admin')
  await expect(page.getByRole('heading', { name: /Job 135/ })).toBeVisible()
  expect(page.url()).toContain('#/jobs/135')
})

test('theme switch persists across reload', async ({ page }) => {
  await login(page, 'admin')
  const select = page.getByLabel('Theme')
  await select.selectOption('dark')
  await expect(page.locator('html')).toHaveAttribute('data-theme', 'dark')

  await page.reload()
  await expect(page.locator('html')).toHaveAttribute('data-theme', 'dark')
  await expect(page.getByLabel('Theme')).toHaveValue('dark')

  await page.getByLabel('Theme').selectOption('light')
  await expect(page.locator('html')).toHaveAttribute('data-theme', 'light')
})
