// In-memory mock of site/src/content/docs/web-api.md for `npm run dev` and `vite preview`. Never part of the build.
// Login codes: "admin" (admin user) and "alice" (non-admin); anything else is rejected.
// Test hook: GET /api/_mock accepts reset, error, revoke, fail, no_gpus, no_services, no_jobs, no_usage, unmeasured,
// unknown_vram, whole_card, long_log (1 | 200k | utf8 | 0), extra_queued, extra_running.

const now = () => Math.floor(Date.now() / 1000)
const USERS = { admin: { user: 'root', uid: 0, admin: true }, alice: { user: 'alice', uid: 1000, admin: false } }
const ENDED = ['done', 'failed', 'cancelled', 'timeout']
const CHUNK_200K = 61440

const SECURITY_HEADERS = {
  'Content-Security-Policy': "default-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'",
  'X-Content-Type-Options': 'nosniff',
  'Referrer-Policy': 'no-referrer',
  'Cache-Control': 'no-store',
}

function initialState() {
  return {
    sessions: new Map(),
    drained: [null, { reason: 'fan', by: 'root', at: now() - 3600 }],
    jobs: makeJobs(),
    services: makeServices(),
    statusError: null,
    failMode: false,
    noGpus: false,
    noServices: false,
    noJobs: false,
    noUsage: false,
    unmeasured: false,
    unknownVram: 320,
    wholeCard: false,
    longLog: null,
  }
}

export function createMock() {
  let st = initialState()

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
      const sp = url.searchParams
      if (sp.get('reset') === '1') {
        st = initialState()
        return send(200, {})
      }
      if (sp.has('error')) st.statusError = sp.get('error') || null
      if (sp.has('revoke')) st.sessions.clear()
      if (sp.has('fail')) st.failMode = sp.get('fail') === '1'
      if (sp.has('no_gpus')) st.noGpus = sp.get('no_gpus') === '1'
      if (sp.has('no_services')) st.noServices = sp.get('no_services') === '1'
      if (sp.has('no_jobs')) st.noJobs = sp.get('no_jobs') === '1'
      if (sp.has('no_usage')) st.noUsage = sp.get('no_usage') === '1'
      if (sp.has('unmeasured')) st.unmeasured = sp.get('unmeasured') === '1'
      if (sp.has('unknown_vram')) st.unknownVram = Math.max(0, Number(sp.get('unknown_vram')) || 0)
      if (sp.has('whole_card')) {
        st.wholeCard = sp.get('whole_card') === '1'
        const target = st.jobs.find((j) => j.id === '135')
        if (target) target.vram_mib = st.wholeCard ? 0 : 18432
      }
      if (sp.has('long_log')) {
        const val = sp.get('long_log')
        st.longLog = val === '0' || val === '' ? null : val
      }
      if (sp.has('extra_queued')) {
        const n = Math.max(0, Number(sp.get('extra_queued')) || 0)
        const t = now()
        const extra = []
        for (let i = n; i >= 1; i--) {
          const id = String(200 + i)
          extra.push({
            id, user: 'alice', name: `queued-${id}`, kind: 'submit', class: 'batch', state: 'queued',
            gpus: [], vram_mib: 4096, ram_mib: 8192, cpus: 2, detail: 'waiting for GPU memory',
            submitted_at: t - 300 + i, started_at: null, ended_at: null, time_limit_s: 3600,
            estimated_start_at: null, array_id: null, preemptible: false, priority: 0, parked: false, uses_gpu: true,
            cmd: ['python', 'train.py'], cwd: '/home/alice/project',
          })
        }
        st.jobs = [...extra, ...st.jobs.filter((j) => Number(j.id) <= 200 || Number(j.id) > 500)]
      }
      if (sp.has('extra_running')) {
        const n = Math.max(0, Number(sp.get('extra_running')) || 0)
        const t = now()
        const extra = []
        for (let i = n; i >= 1; i--) {
          const id = String(500 + i)
          extra.push({
            id, user: 'alice', name: `running-${id}`, kind: 'submit', class: 'batch', state: 'running',
            gpus: [], vram_mib: 0, ram_mib: 1024, cpus: 1, detail: '',
            submitted_at: t - 600 + i, started_at: t - 300 + i, ended_at: null, time_limit_s: 3600,
            estimated_start_at: null, array_id: null, preemptible: false, priority: 0, parked: false, uses_gpu: true,
            cmd: ['python', 'run.py'], cwd: '/home/alice/project',
          })
        }
        st.jobs = [...extra, ...st.jobs.filter((j) => Number(j.id) <= 500)]
      }
      return send(200, {})
    }

    if (st.failMode) return fail(503, 'Service temporarily unavailable.')

    const token = (req.headers.authorization || '').replace(/^Bearer /, '')
    if (path[0] === 'session' && req.method === 'POST') {
      const who = Object.hasOwn(USERS, body.code) && USERS[body.code]
      if (!who) return fail(401, 'login code is invalid or expired')
      const t = crypto.randomUUID()
      const session = { ...who, expires_at: now() + 12 * 3600 }
      st.sessions.set(t, session)
      return send(200, { token: t, ...session })
    }
    const me = st.sessions.get(token)
    if (!me) return fail(401, 'not logged in')
    const mine = (j) => me.admin || j.user === me.user

    if (path[0] === 'session') {
      if (req.method === 'DELETE') { st.sessions.delete(token); return send(200, {}) }
      return send(200, me)
    }
    if (path[0] === 'status') return send(200, buildStatus(me, st))
    if (path[0] === 'timeline') return send(200, buildTimeline(me, st, Number(url.searchParams.get('hours'))))
    if (path[0] === 'usage') return send(200, buildUsage(me, Number(url.searchParams.get('days')) || 30, st.noUsage))

    if (path[0] === 'gpus' && req.method === 'POST') {
      if (!me.admin) return fail(403, 'admin only')
      const i = Number(path[1])
      if (st.noGpus || !(i in st.drained)) return fail(404, 'no such GPU')
      if (path[2] === 'resume') {
        if (!st.drained[i]) return fail(409, `GPU ${i} is not drained`)
        st.drained[i] = null
        return send(200, {})
      }
      if (path[2] === 'drain') {
        const trimmed = (body.reason || '').trim()
        if (!trimmed && !st.drained[i]) return fail(400, 'reason is required')
        const reason = trimmed || st.drained[i].reason
        st.drained[i] = { reason, by: me.user, at: now() }
        if (body.preempt === true) {
          for (const svc of st.services) {
            if (svc.state !== 'stopped' && svc.gpus.includes(i)) {
              svc.state = 'stopped'
              svc.current_mib = 0
              svc.in_flight = 0
              svc.waiting = 0
              svc.detail = 'stopped by drain'
            }
          }
          const left = []
          for (const j of st.jobs) {
            if (!['running', 'stopping'].includes(j.state) || !j.gpus.includes(i)) continue
            if (j.preemptible) {
              Object.assign(j, { state: 'queued', gpus: [], started_at: null, ended_at: null, detail: 'requeued by drain' })
            } else {
              left.push({ id: j.id, user: j.user, name: j.name })
            }
          }
          return send(200, { left })
        }
        return send(200, {})
      }
      return fail(404, 'not found')
    }

    if (path[0] === 'jobs' && !path[1]) {
      if (st.noJobs) return send(200, { jobs: [], next_before: null })
      const state = url.searchParams.get('state')
      const before = url.searchParams.get('before')
      const limit = Math.min(Number(url.searchParams.get('limit')) || 50, 200)
      let list = st.jobs.filter(mine)
      if (before) {
        const idx = list.findIndex((j) => j.id === before)
        list = idx >= 0 ? list.slice(idx + 1) : []
      }
      if (state) list = list.filter((j) => j.state === state)
      const page = list.slice(0, limit)
      return send(200, { jobs: page.map(brief), next_before: list.length > limit ? page.at(-1).id : null })
    }
    if (path[0] === 'jobs') {
      const job = st.noJobs ? null : st.jobs.find((j) => j.id === path[1])
      if (!job || !mine(job)) return fail(404, 'no such job')
      if (path[2] === 'cancel') {
        if (ENDED.includes(job.state)) return fail(409, `job ${job.id} has already ended`)
        const wantArray = url.searchParams.get('array') === 'true'
        if (wantArray && !job.array_id) return fail(400, `job ${job.id} is not part of an array`)
        const targets = wantArray
          ? st.jobs.filter((t) => t.array_id === job.array_id && !ENDED.includes(t.state))
          : [job]
        for (const j of targets) {
          Object.assign(j, { state: 'cancelled', ended_at: now(), detail: `cancelled by ${me.user}` })
        }
        return send(200, {})
      }
      if (path[2] === 'edit') {
        const wantArray = url.searchParams.get('array') === 'true'
        const targets = (wantArray ? st.jobs.filter((t) => t.array_id === job.array_id) : [job]).filter((t) => t.state === 'queued')
        if (!targets.length) return fail(409, 'already started: only a job that waits can be changed')
        if (body.priority > 0 && !me.admin) return fail(400, 'a priority above 0 needs an admin')
        if (body.ram_mib > 262144) return fail(400, 'never fits: more RAM than the machine has')
        const { time_s: limit, ...rest } = body
        for (const j of targets) {
          Object.assign(j, rest, limit ? { time_limit_s: limit } : {})
          if ('parked' in body) j.detail = body.parked ? 'parked until `vramd unpark`' : 'waiting for GPU memory'
        }
        return send(200, {})
      }
      if (path[2] === 'log') {
        if (job.kind !== 'submit') return fail(400, 'only submitted jobs have logs')
        return send(200, buildLog(job, url.searchParams.get('offset'), st.longLog))
      }
      return send(200, fullJob(job))
    }
    fail(404, 'not found')
  }
}

function setSecurityHeaders(req, res, next) {
  for (const [k, v] of Object.entries(SECURITY_HEADERS)) res.setHeader(k, v)
  next()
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
    configurePreviewServer(server) {
      server.middlewares.use(setSecurityHeaders)
      const mocks = {} // one per test worker, so that they do not see each other's jobs
      server.middlewares.use((req, res, next) => (mocks[req.headers['x-mock']] ??= createMock())(req, res, next))
    },
  }
}

const peak = (job) => (job.started_at && Number(job.id) > 90 ? {
  peak_vram_mib: job.gpus.length ? job.vram_mib : 0, peak_ram_mib: Math.round(job.ram_mib * 0.8),
  cpu_ms: Math.round(((job.ended_at ?? now()) - job.started_at) * job.cpus * 600),
} : null)
const brief = ({ cmd, cwd, preemptible, ...job }) => ({ ...job, peak: peak(job) })
const fullJob = ({ preemptible, ...job }) => ({ ...job, peak: peak(job) })

function makeServices() {
  const service = (name, state, gpuList, vram_mib, port, extra) => ({
    name, state, gpus: gpuList, vram_mib, current_mib: state === 'stopped' ? 0 : vram_mib, in_flight: 0, waiting: 0, listen: `127.0.0.1:${port}`, detail: '', ...extra,
  })
  return [
    service('llm', 'running', [1], 20480, 8090, { current_mib: 7168, in_flight: 1, waiting: 2 }),
    service('embed', 'starting', [1], 2048, 8091),
    service('rerank', 'draining', [0], 4096, 8092, { detail: 'evicting for job 140' }),
    service('vision', 'stopping', [0], 6144, 8093),
    service('tts', 'stopped', [], 3072, 8094, { detail: 'idle timeout' }),
  ]
}

function makeJobs() {
  const t = now()
  const job = (id, extra) => ({
    id: String(id), user: ['alice', 'bob', 'carol'][Number.parseInt(id) % 3], name: `train-${id}`,
    kind: 'submit', class: 'batch', state: 'done', gpus: [0], vram_mib: 8192, ram_mib: 16384, cpus: 4,
    detail: 'exit 0', submitted_at: t - 7200, started_at: t - 7100, ended_at: t - 3600,
    time_limit_s: 14400, estimated_start_at: null, array_id: null, preemptible: false, priority: 0, parked: false, uses_gpu: true,
    cmd: ['python', 'train.py', '--config', 'configs/base.yaml'], cwd: '/home/alice/project', ...extra,
  })
  const queued = (detail, extra) => ({
    state: 'queued', gpus: [], detail, started_at: null, ended_at: null, submitted_at: t - 600, ...extra,
  })
  const running = { state: 'running', detail: '', ended_at: null, started_at: t - 900 }
  const list = [
    job(142, { user: 'alice', name: 'sweep-lr', array_id: '141', ...queued('waiting for GPU memory') }),
    job(141, { user: 'alice', name: 'sweep-lr', array_id: '141', preemptible: true, ...running, gpus: [0], vram_mib: 2048 }),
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
      vram_mib: id === 129 ? 0 : 8192,
      name: id === 129 ? 'whole-card-bench' : `train-${id}`,
      submitted_at: t - (140 - id) * 1800, started_at: t - (140 - id) * 1800 + 30, ended_at: t - (140 - id) * 1800 + 1200,
    }))
  }
  return list
}

function buildStatus(me, st) {
  const activeServices = st.noServices ? [] : st.services
  const gpus = st.noGpus ? [] : [24084, 24067].map((total_mib, index) => {
    const allocations = st.noJobs ? [] : st.jobs
      .filter((j) => ['running', 'stopping'].includes(j.state) && j.gpus.includes(index))
      .map((j) => {
        const own = me.admin || j.user === me.user
        return { job_id: own ? j.id : null, user: own ? j.user : null, label: own ? j.name : null, vram_mib: j.vram_mib }
      })
    const svcUsed = activeServices
      .filter((s) => s.state !== 'stopped' && s.gpus.includes(index))
      .reduce((n, s) => n + (s.current_mib || s.vram_mib), 0)
    const allocUsed = allocations.reduce((n, a) => n + (a.vram_mib || (st.wholeCard ? 12000 : 0)), 0)
    const unknown = index === 0 ? st.unknownVram : 320
    const used = unknown + svcUsed + allocUsed
    return {
      index, name: 'NVIDIA GeForce RTX 4090', total_mib, free_mib: Math.max(total_mib - used, 0),
      util_pct: allocations.length ? 60 + (now() % 35) : 0,
      temp_c: allocations.length ? 68 : 34, power_w: allocations.length ? 320 : 22,
      drained: st.drained[index], allocations,
    }
  })
  return {
    version: '2.0.0', error: st.statusError, cpus: 48, cpus_reserved: 6,
    ram_total_mib: 257559, ram_available_mib: 187520, gpus, services: activeServices,
    outside: st.noGpus ? [] : [{ gpu: 1, used_mib: 5120, name: me.admin ? 'blender' : null, pid: me.admin ? 4242 : null }],
  }
}

// What the mock's jobs, services and a few programs outside vramd would have measured.
function buildTimeline(me, st, asked) {
  const hours = [6, 168].includes(asked) ? asked : 24
  const step = { 6: 120, 24: 300, 168: 1800 }[hours]
  const steps = hours * 3600 / step
  const since = (Math.floor(now() / step) + 1 - steps) * step
  const found = new Map()
  const put = (kind, name, what, at) => {
    const shown = me.admin || kind === 'service' || (kind === 'job' && name.own)
    const [k, n] = shown ? [kind, name.text ?? name] : ['other', 'Other programs']
    const key = `${k} ${n}`
    if (!found.has(key)) found.set(key, { kind: k, name: n, vram_mib: {}, ram_mib: null, cpu_milli: null })
    const p = found.get(key)
    const line = Array.from({ length: steps }, (_, i) => (since + i * step > now() ? null : Math.round(at(since + i * step, i))))
    const sum = (old) => (old ? old.map((v, i) => (v == null ? v : v + line[i])) : line)
    if (what === 'ram' || what === 'cpu') p[`${what}_${what === 'ram' ? 'mib' : 'milli'}`] = sum(p[`${what}_${what === 'ram' ? 'mib' : 'milli'}`])
    else p.vram_mib[what] = sum(p.vram_mib[what])
  }
  const wave = (i, n) => 0.9 + 0.1 * Math.sin(i / 7 + n)
  const current = []
  const jobs = st.noJobs ? [] : st.jobs.filter((j) => j.started_at)
  for (const j of jobs) {
    const on = (t) => t + step > j.started_at && t < (j.ended_at ?? Infinity)
    const name = { text: j.name, own: j.user === me.user }
    for (const g of j.gpus) put('job', name, g, (t, i) => (on(t) ? j.vram_mib * wave(i, 1) : 0))
    put('job', name, 'ram', (t, i) => (on(t) ? j.ram_mib * 0.8 * wave(i, 2) : 0))
    put('job', name, 'cpu', (t, i) => (on(t) ? j.cpus * 600 * wave(i, 3) : 0))
    if (!ENDED.includes(j.state) && (me.admin || name.own)) {
      current.push({
        kind: 'job', name: j.name, job: brief(j), vram_mib: Object.fromEntries(j.gpus.map((g) => [g, j.vram_mib])),
        ram_mib: Math.round(j.ram_mib * 0.8), cpu_milli: j.cpus * 600,
      })
    }
  }
  for (const s of st.noServices ? [] : st.services) {
    const live = s.state !== 'stopped'
    const from = now() - 5 * 3600
    const to = live ? Infinity : now() - 2 * 3600
    const on = (t) => t >= from && t < to
    for (const g of live ? s.gpus : [1]) put('service', s.name, g, (t) => (on(t) ? s.current_mib || s.vram_mib : 0))
    put('service', s.name, 'ram', (t, i) => (on(t) ? s.vram_mib * 2 * wave(i, 4) : 0))
    put('service', s.name, 'cpu', (t, i) => (on(t) ? 900 * wave(i, 5) : 0))
    if (live) {
      current.push({ kind: 'service', name: s.name, job: null, vram_mib: Object.fromEntries(s.gpus.map((g) => [g, s.current_mib])), ram_mib: s.vram_mib * 2, cpu_milli: 900 })
    }
  }
  const outside = [['firefox', 5600, 900, {}], ['blender', 4100, 2400, st.unknownVram > 1024 ? { 0: st.unknownVram } : {}], ['java', 3100, 300, {}]]
  for (const [name, ram, cpu, cards] of outside) {
    for (const [g, mib] of Object.entries(cards)) put('outside', name, g, () => mib)
    put('outside', name, 'ram', (t, i) => ram * wave(i, 6))
    put('outside', name, 'cpu', (t, i) => cpu * wave(i, 7))
    if (me.admin) current.push({ kind: 'outside', name, job: null, vram_mib: cards, ram_mib: ram, cpu_milli: cpu })
  }
  put('other', 'Other programs', 'ram', () => 9000)
  put('other', 'Other programs', 'cpu', () => 500)
  current.push({ kind: 'other', name: 'Other programs', job: null, vram_mib: st.noGpus ? {} : { 0: 320, 1: 320 }, ram_mib: 9000, cpu_milli: 500 })
  if (st.unmeasured) return { since, step, steps, programs: [], measured_at: 0, now: [] }
  return { since, step, steps, programs: [...found.values()], measured_at: now() - 20, now: current }
}

function buildUsage(me, days, noUsage) {
  if (noUsage) return { days: [], users: [] }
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

let cached100k = null
function log100k() {
  if (cached100k) return cached100k
  const lines = ['step 0 init CHECKPOINT_ALPHA starting run\n']
  for (let i = 1; lines.join('').length < 102000; i++) {
    const marker = i === 1200 ? ' CHECKPOINT_ALPHA' : i === 2200 ? ' CHECKPOINT_OMEGA' : ''
    lines.push(`step ${String(i).padStart(4, '0')} loss ${(2 / Math.sqrt(i)).toFixed(4)} grad 0.1234${marker} ok\n`)
  }
  lines.push('step final CHECKPOINT_OMEGA complete\n')
  cached100k = lines.join('')
  return cached100k
}

let cached220k = null
function log220k() {
  if (cached220k) return cached220k
  const lines = []
  let len = 0
  for (let i = 1; len < 225000; i++) {
    const marker = i % 900 === 0 ? ' CHECKPOINT_ALPHA' : i % 1500 === 0 ? ' CHECKPOINT_OMEGA' : ''
    const line = `step ${String(i).padStart(5, '0')} loss ${(2 / Math.sqrt(i)).toFixed(4)} lr 0.0003${marker} ok\n`
    lines.push(line)
    len += line.length
  }
  cached220k = lines.join('')
  return cached220k
}

// Running jobs print one line every second since they started.
function buildLog(job, offset, longLog) {
  const ended = ENDED.includes(job.state)
  if (longLog === 'utf8' && job.id === '135') {
    const text = 'epoch 1 ██████████ 100% — done ✓\n'
    return { data: text, next_offset: Buffer.byteLength(text, 'utf8'), eof: false }
  }
  if (longLog === '1' && job.id === '135') {
    const text = log100k()
    const from = offset === null ? Math.max(text.length - 65536, 0) : Number(offset)
    return { data: text.slice(from), next_offset: text.length, eof: ended }
  }
  if (longLog === '200k' && job.id === '141') {
    const text = log220k()
    const from = offset === null ? 0 : Number(offset)
    const end = Math.min(from + CHUNK_200K, text.length)
    return { data: text.slice(from, end), next_offset: end, eof: end >= text.length }
  }
  let text = ''
  if (job.started_at) {
    const lines = Math.min((job.ended_at ?? now()) - job.started_at, 5000)
    for (let i = 1; i <= lines; i++) text += `step ${i} loss ${(2 / Math.sqrt(i)).toFixed(4)} <ok> & running\n`
    if (ended) text += `${job.detail}\n`
  }
  const from = offset === null ? Math.max(text.length - 65536, 0) : Number(offset)
  return { data: text.slice(from), next_offset: text.length, eof: ended }
}
