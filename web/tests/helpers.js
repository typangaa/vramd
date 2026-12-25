import { test as base, expect } from '@playwright/test'
import AxeBuilder from '@axe-core/playwright'

const ORIGIN = 'http://127.0.0.1:6347'

export const test = base.extend({
  extraHTTPHeaders: async ({}, use, { parallelIndex }) => use({ 'x-mock': String(parallelIndex) }),
  guard: [async ({ page, request }, use) => {
    const res = await request.get('/api/_mock?reset=1')
    expect(res.ok()).toBeTruthy()

    const allowedHttp = new Set()
    let allowNetFail = false
    const consoleErrors = []
    const pageErrors = []
    const cspViolations = []
    const foreignRequests = []

    await page.addInitScript(() => {
      window.__vramdCsp = []
      document.addEventListener('securitypolicyviolation', (e) => {
        window.__vramdCsp.push(`${e.violatedDirective}: ${e.blockedURI}`)
      })
    })

    page.on('console', (msg) => {
      if (msg.type() !== 'error') return
      const text = msg.text()
      const m = text.match(/status of (\d{3})/)
      if (m && allowedHttp.has(Number(m[1]))) return
      if (allowNetFail && text.includes('net::ERR_FAILED')) return
      consoleErrors.push(text)
    })
    page.on('pageerror', (err) => pageErrors.push(err.message))
    page.on('request', (req) => {
      const url = req.url()
      if (url.startsWith('http://') || url.startsWith('https://')) {
        if (!url.startsWith(ORIGIN)) foreignRequests.push(url)
      }
    })

    await use({
      allowHttp: (code) => allowedHttp.add(code),
      allowNetworkError: () => { allowNetFail = true },
    })

    const csp = await page.evaluate(() => window.__vramdCsp ?? []).catch(() => [])
    cspViolations.push(...csp)

    expect(foreignRequests, 'unexpected external requests').toEqual([])
    expect(cspViolations, 'CSP violations').toEqual([])
    expect(pageErrors, 'page errors').toEqual([])
    expect(consoleErrors, 'console errors').toEqual([])
  }, { auto: true }],
})

export { expect }

export async function mock(request, params) {
  const qs = new URLSearchParams(params).toString()
  const res = await request.get(`/api/_mock?${qs}`)
  expect(res.ok()).toBeTruthy()
}

export async function login(page, code = 'admin') {
  await page.goto(`/#code=${code}`)
  await expect(page.getByRole('button', { name: 'Log out' })).toBeVisible()
}

export async function checkNoOverflow(page, width, height = 844) {
  await page.setViewportSize({ width, height })
  const overflow = await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth)
  expect(overflow, `horizontal overflow at ${width}px`).toBeLessThanOrEqual(0)
}

export async function checkAxe(page, label) {
  const results = await new AxeBuilder({ page })
    .withTags(['wcag2a', 'wcag2aa', 'wcag22aa'])
    .analyze()
  const bad = results.violations.filter((v) => v.impact === 'critical' || v.impact === 'serious')
  expect(bad, `axe violations on ${label}: ${bad.map((v) => `${v.id} (${v.impact})`).join(', ')}`).toEqual([])
}
