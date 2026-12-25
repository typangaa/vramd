import { usePoll } from './api.js'
import { STATES, canCancel, time, vram } from './format.js'
import { Alert, Badge, CancelButton, Loaded, useAction } from './ui.jsx'

const link = (state, before) => {
  const q = new URLSearchParams()
  if (state) q.set('state', state)
  if (before) q.set('before', before)
  return `#/jobs${q.size ? `?${q}` : ''}`
}

// Filter and page live in the URL, so back and forward work.
export default function Jobs({ query }) {
  const state = STATES.find((s) => s === query.get('state')) ?? ''
  const before = query.get('before') ?? ''
  const params = new URLSearchParams({ limit: 50 })
  if (state) params.set('state', state)
  if (before) params.set('before', before)
  const poll = usePoll(`jobs?${params}`, 3000)
  const action = useAction(poll.refresh)

  return (
    <>
      <h1>Jobs</h1>
      <p>
        <label>
          State{' '}
          <select value={state} onChange={(e) => { location.hash = link(e.target.value) }}>
            <option value="">All</option>
            {STATES.map((s) => <option key={s}>{s}</option>)}
          </select>
        </label>
      </p>
      <Alert>{action.error}</Alert>
      <Loaded poll={poll}>
        {({ jobs, next_before: next }) => (
          <>
            {!jobs.length ? <p className="muted">No jobs to show.</p> : (
              <table className="stack">
                <thead>
                  <tr>
                    <th>ID</th><th>Name</th><th>User</th><th>State</th><th>GPUs</th>
                    <th>VRAM</th><th>Submitted</th><th>Detail</th><th><span className="sr-only">Actions</span></th>
                  </tr>
                </thead>
                <tbody>
                  {jobs.map((job) => (
                    <tr key={job.id}>
                      <td data-label="ID"><a href={`#/jobs/${encodeURIComponent(job.id)}`} aria-label={`Job ${job.id}`}>{job.id}</a></td>
                      <td data-label="Name" className="wrap">{job.name}</td>
                      <td data-label="User">{job.user}</td>
                      <td data-label="State"><Badge state={job.state} /></td>
                      <td data-label="GPUs">{job.gpus.join(', ') || '—'}</td>
                      <td data-label="VRAM">{vram(job)}</td>
                      <td data-label="Submitted">{time(job.submitted_at)}</td>
                      <td data-label="Detail">
                        {job.detail || '—'}
                        {job.estimated_start_at && <span className="muted"> (expected start {time(job.estimated_start_at)})</span>}
                      </td>
                      <td>{canCancel(job) && <CancelButton job={job} action={action} />}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            )}
            <nav className="actions" aria-label="Pages">
              {before && <a href={link(state)}>Newest</a>}
              {next && <a href={link(state, next)}>Older →</a>}
            </nav>
          </>
        )}
      </Loaded>
    </>
  )
}
