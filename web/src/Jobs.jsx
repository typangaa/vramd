import { useState } from 'react'
import { usePoll } from './api.js'
import { STATES, canCancel, duration, vram } from './format.js'
import { Alert, Badge, CancelButton, Loaded, RelativeTime, useAction, useSecond } from './ui.jsx'

function RunTime({ start, end }) {
  const nowSec = useSecond(Boolean(start && !end))
  return start ? duration(Math.max((end ?? nowSec) - start, 0)) : '—'
}

const link = (state, before) => {
  const q = new URLSearchParams()
  if (state) q.set('state', state)
  if (before) q.set('before', before)
  return `#/jobs${q.size ? `?${q}` : ''}`
}

// Filter and page live in the URL, so back and forward work.
export default function Jobs({ query, admin, hideBanner = false }) {
  const state = STATES.find((s) => s === query.get('state')) ?? ''
  const before = query.get('before') ?? ''
  const [filterText, setFilterText] = useState('')

  const params = new URLSearchParams({ limit: 50 })
  if (state) params.set('state', state)
  if (before) params.set('before', before)
  const poll = usePoll(`jobs?${params}`, 3000)
  const action = useAction(poll.refresh)

  const needle = filterText.trim().toLowerCase()

  return (
    <>
      <h1>Jobs</h1>
      <nav className="tabs" aria-label="Job state filter">
        <a href={link('')} aria-current={!state ? 'true' : undefined}>All</a>
        {STATES.map((s) => (
          <a key={s} href={link(s)} aria-current={state === s ? 'true' : undefined}>{s}</a>
        ))}
      </nav>

      <div className="filter-row">
        <label className="filter-label" htmlFor="jobs-filter">Filter loaded page</label>
        <input
          id="jobs-filter"
          type="search"
          value={filterText}
          onChange={(e) => setFilterText(e.target.value)}
          placeholder="ID, name, user, detail"
        />
        {filterText && (
          <button type="button" className="btn-sm" onClick={() => setFilterText('')}>Clear</button>
        )}
        <span className="muted filter-hint">Searches the current page only</span>
      </div>

      <Alert>{action.error}</Alert>
      <Loaded poll={poll} rows={4} hideBanner={hideBanner}>
        {({ jobs, next_before: next }) => {
          const shown = needle
            ? jobs.filter((j) => `${j.id} ${j.name} ${admin ? j.user : ''} ${j.detail}`.toLowerCase().includes(needle))
            : jobs

          return (
            <>
              {needle && (
                <p className="muted filter-count" role="status">
                  Showing {shown.length} of {jobs.length} loaded jobs
                </p>
              )}
              {!jobs.length ? (
                <p className="muted">No jobs to show.</p>
              ) : !shown.length ? (
                <p className="muted">No loaded jobs match “{filterText.trim()}”.</p>
              ) : (
                <table className="stack">
                  <thead>
                    <tr>
                      <th>ID</th>
                      <th>Name</th>
                      {admin && <th>User</th>}
                      <th>State</th>
                      <th className="nowrap">Cards</th>
                      <th className="nowrap">VRAM</th>
                      <th className="nowrap">Submitted</th>
                      <th className="nowrap">Run time</th>
                      <th>Detail</th>
                      <th><span className="sr-only">Actions</span></th>
                    </tr>
                  </thead>
                  <tbody>
                    {shown.map((job) => (
                      <tr key={job.id}>
                        <td data-label="ID">
                          <a className="mono" href={`#/jobs/${encodeURIComponent(job.id)}`} aria-label={`Job ${job.id}`}>
                            {job.id}
                          </a>
                        </td>
                        <td data-label="Name" className="wrap">{job.name}</td>
                        {admin && <td data-label="User">{job.user}</td>}
                        <td data-label="State"><Badge state={job.state} /></td>
                        <td data-label="Cards" className="mono nowrap">{job.gpus.join(', ') || '—'}</td>
                        <td data-label="VRAM" className="mono nowrap">{vram(job)}</td>
                        <td data-label="Submitted" className="nowrap"><RelativeTime ts={job.submitted_at} /></td>
                        <td data-label="Run time" className="mono nowrap"><RunTime start={job.started_at} end={job.ended_at} /></td>
                        <td data-label="Detail" className="wrap">
                          <span>
                            {job.detail || '—'}
                            {job.estimated_start_at && (
                              <span className="muted"> (expected <RelativeTime ts={job.estimated_start_at} />)</span>
                            )}
                          </span>
                        </td>
                        <td>{canCancel(job) && <CancelButton job={job} action={action} />}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              )}
              <nav className="pager" aria-label="Pages">
                {before && <a href={link(state)}>Newest</a>}
                {next && <a href={link(state, next)}>Older →</a>}
              </nav>
            </>
          )
        }}
      </Loaded>
    </>
  )
}
