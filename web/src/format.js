export const ENDED = ['done', 'failed', 'cancelled', 'timeout']
export const STATES = ['queued', 'running', 'stopping', ...ENDED]
export const canCancel = (job) => job.state === 'queued' || job.state === 'running'

// A job that asks for cards without a VRAM amount gets them whole.
export const vram = (job) => (job.vram_mib ? size(job.vram_mib) : job.gpus.length ? 'whole card' : '—')

export const size = (mib) => (mib >= 1024 ? `${(mib / 1024).toFixed(1)} GiB` : `${mib} MiB`)

export const time = (s) => (s == null ? '—' : new Date(s * 1000).toLocaleString(undefined, {
  month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit',
}))

export const fullTime = (s) => (s == null ? '' : new Date(s * 1000).toLocaleString(undefined, {
  year: 'numeric', month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit', second: '2-digit',
}))

export const clockTime = (ms) => new Date(ms).toLocaleTimeString(undefined, {
  hour12: false, hour: '2-digit', minute: '2-digit', second: '2-digit',
})

// The time of day, with the day where it is not today's.
export function hm(s) {
  const at = new Date(s * 1000)
  const text = at.toLocaleTimeString(undefined, { hour: '2-digit', minute: '2-digit', hourCycle: 'h23' })
  return at.toDateString() === new Date().toDateString() || Math.abs(Date.now() - at) < 43200000
    ? text
    : `${at.toLocaleDateString(undefined, { weekday: 'short' })} ${text}`
}

// Nothing measured is not zero.
export const held = (mib) => (mib ? size(mib) : '—')
export const cores = (n) => (n == null ? '—' : `${n.toFixed(1)} cores`)

export function relativeTime(s, nowSec = Math.floor(Date.now() / 1000)) {
  if (s == null) return '—'
  const diff = Math.round(nowSec - s)
  if (diff >= 0) {
    if (diff < 10) return 'just now'
    if (diff < 60) return `${diff}s ago`
    if (diff < 3600) return `${Math.floor(diff / 60)}m ago`
    if (diff < 86400) return `${Math.floor(diff / 3600)}h ago`
    return `${Math.floor(diff / 86400)}d ago`
  }
  const ahead = -diff
  if (ahead < 60) return 'in <1m'
  if (ahead < 3600) return `in ${Math.floor(ahead / 60)}m`
  if (ahead < 86400) {
    const h = Math.floor(ahead / 3600)
    const m = Math.floor((ahead % 3600) / 60)
    return m ? `in ${h}h ${m}m` : `in ${h}h`
  }
  return `in ${Math.floor(ahead / 86400)}d`
}

export function duration(s) {
  if (s == null) return '—'
  const d = Math.floor(s / 86400)
  const h = Math.floor((s % 86400) / 3600)
  const m = Math.floor((s % 3600) / 60)
  const sec = Math.floor(s % 60)
  if (d) return h ? `${d}d ${h}h` : `${d}d`
  if (h) return m ? `${h}h ${m}m` : `${h}h`
  if (m) return sec ? `${m}m ${sec}s` : `${m}m`
  return `${sec}s`
}

const quoteArg = (arg) => (/^[\w@%+=:,./-]+$/.test(arg) ? arg : `'${arg.replaceAll("'", `'\\''`)}'`)
export const formatCmd = (cmd) => (cmd?.length ? cmd.map(quoteArg).join(' ') : '')

// Strips terminal escapes and keeps only the last overwrite of each "\r" progress line.
export const cleanLog = (text) => text
  // eslint-disable-next-line no-control-regex
  .replace(/\x1b\[[0-9;?]*[A-Za-z]/g, '')
  .replace(/\r\n/g, '\n')
  .split('\n')
  .map((line) => line.replace(/\r+$/, '').split('\r').pop())
  .join('\n')
