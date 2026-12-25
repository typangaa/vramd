import { defineConfig } from '@playwright/test'
import { BASE } from './sidebar.js'

export default defineConfig({
  testDir: './tests',
  fullyParallel: true,
  workers: 4,
  retries: 0,
  reporter: 'list',
  use: {
    baseURL: 'http://127.0.0.1:6341',
    browserName: 'chromium',
  },
  webServer: {
    command: 'npm run preview',
    url: `http://127.0.0.1:6341${BASE}/`,
    reuseExistingServer: false,
    timeout: 30000,
  },
})
