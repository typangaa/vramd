// In-memory mock of docs/web-api.md for `npm run dev`. Never part of the build.
// Login codes: "admin" (admin user) and "alice" (non-admin); anything else is rejected.
// Test hook: GET /api/_mock?error=text sets status.error, /api/_mock?revoke drops all sessions.

const now = () => Math.floor(Date.now() / 1000)
const USERS = { admin: { user: 'root', uid: 0, admin: true }, alice: { user: 'alice', uid: 1000, admin: false } }
const ENDED = ['done', 'failed', 'cancelled', 'timeout']

export function createMock() {
  const sessions = new Map()
  const drained = [null, { reason: 'fan', by: 'root', at: now() - 3600 }]
  let statusError = null
  const jobs = makeJobs()

  return async function handle(req, res, next) {
    const url = new URL(req.url, 'http://mock')
    if (url.pathname === '/favicon.ico') return res.writeHead(204).end()
    if (!url.pathname.startsWith('/api/')) return next()
    const path = url.pathname.slice(5).split('/').map(decodeURIComponent)
    const send = (status, body) => {
      res.writeHead(status, { 'Content-Type': 'application/json', 'Cache-Control': 'no-store' })
      res.end(JSON.stringify(body))
    }
    const fail = (status, error) => send(status, { error })
    let body = {}
    if (req.method === 'POST') {
      let raw = ''
      for await (const chunk of req) raw += chunk
      try { body = JSON.parse(raw || '{}') } catch { return fail(400, 'invalid JSON') }
    }

    if (path[0] === '_mock') {
      if (url.searchParams.has('error')) statusError = url.searchParams.get('error') || null
      if (url.searchParams.has('revoke')) sessions.clear()
      return send(200, {})
    }
    const token = (req.headers.authorization || '').replace(/^Bearer /, '')
    if (path[0] === 'session' && req.method === 'POST') {
      const who = Object.hasOwn(USERS, body.code) && USERS[body.code]
      if (!who) return fail(401, 'login code is invalid or expired')
      const t = crypto.randomUUID()
      const session = { ...who, expires_at: now() + 12 * 3600 }
      sessions.set(t, session)
      return send(200, { token: t, ...session })
    }
    const me = sessions.get(token)
    if (!me) return fail(401, 'not logged in')
    const mine = (j) => me.admin || j.user === me.user

    if (path[0] === 'session') {
      if (req.method === 'DELETE') { sessions.delete(token); return send(200, {}) }
      return send(200, me)
    }
    if (path[0] === 'status') return send(200, status(me, jobs, drained, statusError))
    if (path[0] === 'usage') return send(200, usage(me, Number(url.searchParams.get('days')) || 30))

    if (path[0] === 'gpus' && req.method === 'POST') {
      if (!me.admin) return fail(403, 'admin only')
      const i = Number(path[1])
      if (!(i in drained)) return fail(404, 'no such GPU')
      if (path[2] === 'resume') {
        if (!drained[i]) return fail(409, `GPU ${i} is not drained`)
        drained[i] = null
        return send(200, {})
      }
      if (!body.reason?.trim()) return fail(400, 'reason is required')
      drained[i] = { reason: body.reason.trim(), by: me.user, at: now() }
      return send(200, {})
    }

    if (path[0] === 'jobs' && !path[1]) {
      const state = url.searchParams.get('state')
      const before = url.searchParams.get('before')
      const limit = Math.min(Number(url.searchParams.get('limit')) || 50, 500)
      let list = jobs.filter(mine)
      if (before) list = list.slice(list.findIndex((j) => j.id === before) + 1)
      if (state) list = list.filter((j) => j.state === state)
      const page = list.slice(0, limit)
      return send(200, { jobs: page.map(brief), next_before: list.length > limit ? page.at(-1).id : null })
    }
    if (path[0] === 'jobs') {
      const job = jobs.find((j) => j.id === path[1])
      if (!job || !mine(job)) return fail(404, 'no such job')
      if (path[2] === 'cancel') {
        if (ENDED.includes(job.state)) return fail(409, `job ${job.id} has already ended`)
        const array = url.searchParams.get('array') === 'true' && job.array_id
        for (const j of array ? jobs.filter((t) => t.array_id === array && !ENDED.includes(t.state)) : [job]) {
          Object.assign(j, { state: 'cancelled', ended_at: now(), detail: `cancelled by ${me.user}` })
        }
        return send(200, {})
      }
      if (path[2] === 'log') return send(200, log(job, url.searchParams.get('offset')))
      return send(200, job)
    }
    fail(404, 'not found')
  }
}

export function mockPlugin() {
  return {
    name: 'vramd-mock',
    configureServer(server) {
      server.middlewares.use(createMock())
      server.httpServer?.once('listening', () => setTimeout(() => {
        const base = server.resolvedUrls?.local[0] ?? 'http://localhost:5173/'
        console.log(`\n  mock login (admin):     ${base}#code=admin\n  mock login (non-admin): ${base}#code=alice\n`)
      }, 100))
    },
  }
}

const brief = ({ cmd, cwd, ...job }) => job

function makeJobs() {
  const t = now()
  const job = (id, extra) => ({
    id: String(id), user: ['alice', 'bob', 'carol'][Number.parseInt(id) % 3], name: `train-${id}`,
    kind: 'submit', class: 'batch', state: 'done', gpus: [0], vram_mib: 8192, ram_mib: 16384, cpus: 4,
    detail: 'exit 0', submitted_at: t - 7200, started_at: t - 7100, ended_at: t - 3600,
    time_limit_s: 14400, estimated_start_at: null,
    cmd: ['python', 'train.py', '--config', 'configs/base.yaml'], cwd: '/home/alice/project', ...extra,
  })
  const queued = (detail, extra) => ({
    state: 'queued', gpus: [], detail, started_at: null, ended_at: null, submitted_at: t - 600, ...extra,
  })
  const running = { state: 'running', detail: '', ended_at: null, started_at: t - 900 }
  const list = [
    job(142, { user: 'alice', name: 'sweep-lr', array_id: '141', ...queued('waiting for GPU memory') }),
    job(141, { user: 'alice', name: 'sweep-lr', array_id: '141', ...running, gpus: [0], vram_mib: 2048 }),
    job(140, { user: 'alice', name: '<img src=x onerror=alert(1)><b>bold</b>', ...queued('waiting for GPU memory', { estimated_start_at: t + 1800 }) }),
    job(139, { user: 'bob', ...queued('quota: max_gpus') }),
    job(138, { user: 'alice', name: 'eval-after-train', ...queued('dependency', { time_limit_s: null }) }),
    job(136, { user: 'bob', name: 'notebook', kind: 'hold', class: 'interactive', ...running, vram_mib: 1024, cmd: [] }),
    job(135, { user: 'alice', name: 'render-a', ...running, vram_mib: 18432, ram_mib: 8192 }),
    job(134, { user: 'carol', name: 'stopping-job', ...running, state: 'stopping', detail: 'time limit', gpus: [1], vram_mib: 512 }),
    job(133, { user: 'alice', name: 'oom-run', state: 'failed', detail: 'exit 3', kind: 'run' }),
    job(132, { user: 'alice', name: 'a-very-long-job-name-with-no-spaces-that-must-wrap-on-a-narrow-phone-screen-0123456789', state: 'timeout', detail: 'time limit reached' }),
    job(131, { user: 'bob', state: 'cancelled', detail: 'cancelled by bob', started_at: null, gpus: [] }),
  ]
  for (let id = 130; id > 0; id--) {
    const bad = id % 11 === 0
    list.push(job(id, {
      state: bad ? 'failed' : 'done', detail: bad ? 'exit 1' : 'exit 0',
      submitted_at: t - (140 - id) * 1800, started_at: t - (140 - id) * 1800 + 30, ended_at: t - (140 - id) * 1800 + 1200,
    }))
  }
  return list
}

function status(me, jobs, drained, error) {
  const gpus = [24084, 24067].map((total_mib, index) => {
    const allocations = jobs
      .filter((j) => ['running', 'stopping'].includes(j.state) && j.gpus.includes(index))
      .map((j) => {
        const own = me.admin || j.user === me.user
        return { job_id: own ? j.id : null, user: own ? j.user : null, label: own ? j.name : null, vram_mib: j.vram_mib }
      })
    const service = index === 0 ? 0 : 7168
    const used = 320 + service + allocations.reduce((n, a) => n + a.vram_mib, 0)
    return {
      index, name: 'NVIDIA GeForce RTX 4090', total_mib, free_mib: Math.max(total_mib - used, 0),
      util_pct: allocations.length ? 60 + (now() % 35) : 0,
      temp_c: allocations.length ? 68 : 34, power_w: allocations.length ? 320 : 22,
      drained: drained[index], allocations,
    }
  })
  const service = (name, state, gpuList, vram_mib, port, extra) => ({
    name, state, gpus: gpuList, vram_mib, current_mib: state === 'stopped' ? 0 : vram_mib, in_flight: 0, waiting: 0, listen: `127.0.0.1:${port}`, detail: '', ...extra,
  })
  return {
    version: '2.0.0', error, cpus: 48, cpus_reserved: 6, ram_total_mib: 257559, ram_available_mib: 187520, gpus,
    services: [
      service('llm', 'running', [1], 20480, 8090, { current_mib: 7168, in_flight: 1, waiting: 2 }),
      service('embed', 'starting', [1], 2048, 8091),
      service('rerank', 'draining', [0], 4096, 8092, { detail: 'evicting for job 140' }),
      service('vision', 'stopping', [0], 6144, 8093),
      service('tts', 'stopped', [], 3072, 8094, { detail: 'idle timeout' }),
    ],
  }
}

function usage(me, days) {
  return {
    days: Array.from({ length: days }, (_, i) => ({
      date: new Date(Date.now() - i * 86400000).toISOString().slice(0, 10),
      gpu_hours: ((i * 7) % 23) + 0.5, cpu_hours: ((i * 13) % 90) + 2,
    })).reverse(),
    users: [
      { user: 'alice', gpu_hours: 12.5 * days / 7, cpu_hours: 90, share: 1, fair_factor: 0.62 },
      { user: 'bob', gpu_hours: 40.2, cpu_hours: 310.5, share: 2, fair_factor: 0.31 },
      { user: 'carol', gpu_hours: 0, cpu_hours: 1.5, share: 1, fair_factor: 1 },
    ].filter((u) => me.admin || u.user === me.user),
  }
}

// Running jobs print one line every second since they started. Logs are ASCII, so chars equal bytes.
function log(job, offset) {
  const ended = ENDED.includes(job.state)
  let text = ''
  if (job.started_at) {
    const lines = Math.min((job.ended_at ?? now()) - job.started_at, 5000)
    for (let i = 1; i <= lines; i++) text += `step ${i} loss ${(2 / Math.sqrt(i)).toFixed(4)} <ok> & running\n`
    if (ended) text += `${job.detail}\n`
  }
  const from = offset === null ? Math.max(text.length - 65536, 0) : Number(offset)
  return { data: text.slice(from), next_offset: text.length, eof: ended }
}
