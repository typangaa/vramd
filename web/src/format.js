export const ENDED = ['done', 'failed', 'cancelled', 'timeout']
export const STATES = ['queued', 'running', 'stopping', ...ENDED]
export const canCancel = (job) => job.state === 'queued' || job.state === 'running'

// A job that asks for cards without a VRAM amount gets them whole.
export const vram = (job) => (job.vram_mib ? size(job.vram_mib) : job.gpus.length ? 'whole card' : '—')

export const size = (mib) => (mib >= 1024 ? `${(mib / 1024).toFixed(1)} GiB` : `${mib} MiB`)

export const time = (s) => (s == null ? '—' : new Date(s * 1000).toLocaleString(undefined, {
  month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit',
}))

export function duration(s) {
  if (s == null) return '—'
  const d = Math.floor(s / 86400)
  const h = Math.floor((s % 86400) / 3600)
  const m = Math.floor((s % 3600) / 60)
  if (d) return `${d}d ${h}h`
  if (h) return `${h}h ${m}m`
  return m ? `${m}m ${Math.floor(s % 60)}s` : `${Math.floor(s)}s`
}

// Strips terminal escapes and keeps only the last overwrite of each "\r" progress line.
export const cleanLog = (text) => text
  // eslint-disable-next-line no-control-regex
  .replace(/\x1b\[[0-9;?]*[A-Za-z]/g, '')
  .replace(/\r\n/g, '\n')
  .split('\n')
  .map((line) => line.replace(/\r+$/, '').split('\r').pop())
  .join('\n')
