import { defineConfig } from 'vite'
import tailwindcss from '@tailwindcss/vite'
import react from '@vitejs/plugin-react'
import { mockPlugin } from './mock/api.js'
import { docsPlugin } from './build/docs.js'

// Fixed output names: the daemon embeds exactly these three files.
export default defineConfig({
  plugins: [react(), tailwindcss(), docsPlugin(), mockPlugin()],
  build: {
    modulePreload: { polyfill: false },
    rollupOptions: {
      output: { entryFileNames: 'assets/app.js', assetFileNames: 'assets/app[extname]' },
    },
  },
})
