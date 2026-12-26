import { test, expect, open, mock } from './helpers.js'

test('the page opens without a login, stays open, and sends only GET', async ({ page }) => {
  const methods = new Set()
  page.on('request', (r) => methods.add(r.method()))
  await open(page)
  await page.reload()
  await expect(page.getByRole('heading', { name: 'GPU 0' })).toBeVisible()
  for (const path of ['jobs', 'jobs/135', 'jobs/140', 'usage']) {
    await page.goto(`/#/${path}`)
    await expect(page.getByRole('heading', { level: 1 })).toBeVisible()
    await expect(page.getByRole('button', { name: /cancel|park|edit|drain|resume|log out/i })).toHaveCount(0)
  }
  expect([...methods]).toEqual(['GET'])
})

test('with web_names off there are totals but no names', async ({ page, request }) => {
  await mock(request, { names: '0' })
  await open(page)
  await expect(page.getByLabel('Machine summary')).toContainText('3 running, 4 waiting')
  await expect(page.getByRole('heading', { name: 'Waiting', exact: true })).toHaveCount(0)
  const clean = async () => {
    const seen = (await page.locator('main').innerHTML()).toLowerCase()
    for (const secret of ['alice', 'bob', 'carol', 'notebook', 'render-a', 'firefox', 'blender']) expect(seen).not.toContain(secret)
  }
  await clean()
  await page.goto('/#/jobs')
  await expect(page.getByText('This machine shows only totals here.')).toBeVisible()
  await page.goto('/#/usage?days=30')
  await expect(page.getByRole('heading', { name: 'GPU-hours per day' })).toBeVisible()
  await expect(page.getByRole('heading', { name: 'Per user' })).toHaveCount(0)
  await clean()
})

test('theme switch persists across reload', async ({ page }) => {
  await open(page)
  await page.getByRole('radio', { name: 'Dark' }).click()
  await expect(page.locator('html')).toHaveAttribute('data-theme', 'dark')

  await page.reload()
  await expect(page.locator('html')).toHaveAttribute('data-theme', 'dark')
  await expect(page.getByRole('radio', { name: 'Dark' })).toBeChecked()
  await expect(page.locator('body')).toHaveCSS('background-color', 'rgb(10, 10, 10)')

  await page.getByRole('radio', { name: 'Light' }).click()
  await expect(page.locator('html')).toHaveAttribute('data-theme', 'light')
  await expect(page.locator('body')).toHaveCSS('background-color', 'rgb(255, 255, 255)')
})

test('the theme follows the system until one is chosen', async ({ page }) => {
  await page.emulateMedia({ colorScheme: 'dark' })
  await page.goto('/')
  await expect(page.locator('body')).toHaveCSS('background-color', 'rgb(10, 10, 10)')
  await page.emulateMedia({ colorScheme: 'light' })
  await expect(page.locator('body')).toHaveCSS('background-color', 'rgb(255, 255, 255)')
})
