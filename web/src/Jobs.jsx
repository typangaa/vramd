import { useState } from 'react'
import { usePoll } from './api.js'
import { ParkButton } from './EditJob.jsx'
import { STATES, canCancel, duration, vram } from './format.js'
import { Badge, Button, Card } from './shadcn.jsx'
import { Alert, CancelButton, Loaded, RelativeTime, useAction, useSecond } from './ui.jsx'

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

const TAB = 'inline-flex min-h-8 items-center rounded-md px-3 font-medium capitalize no-underline aria-[current=true]:bg-card aria-[current=true]:shadow-sm'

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
      <h1 className="mb-4">Jobs</h1>
      <nav className="mb-3 flex w-fit max-w-full flex-wrap gap-0.5 rounded-lg bg-muted p-[3px]" aria-label="Job state filter">
        <a className={TAB} href={link('')} aria-current={!state ? 'true' : undefined}>All</a>
        {STATES.map((s) => (
          <a key={s} className={TAB} href={link(s)} aria-current={state === s ? 'true' : undefined}>{s}</a>
        ))}
      </nav>

      <div className="mb-4 flex flex-wrap items-center gap-2">
        <label className="font-medium" htmlFor="jobs-filter">Filter loaded page</label>
        <input
          id="jobs-filter"
          type="search"
          className="w-64 max-w-full"
          value={filterText}
          onChange={(e) => setFilterText(e.target.value)}
          placeholder="ID, name, user, detail"
        />
        {filterText && (
          <Button onClick={() => setFilterText('')}>Clear</Button>
        )}
        <span className="muted text-[13px]">Searches the current page only</span>
      </div>

      <Alert>{action.error}</Alert>
      <Loaded poll={poll} hideBanner={hideBanner}>
        {({ jobs, next_before: next }) => {
          const shown = needle
            ? jobs.filter((j) => `${j.id} ${j.name} ${admin ? j.user : ''} ${j.detail}`.toLowerCase().includes(needle))
            : jobs

          return (
            <>
              {needle && (
                <p className="muted mb-2" role="status">
                  Showing {shown.length} of {jobs.length} loaded jobs
                </p>
              )}
              {!jobs.length ? (
                <p className="muted">No jobs to show.</p>
              ) : !shown.length ? (
                <p className="muted">No loaded jobs match “{filterText.trim()}”.</p>
              ) : (
                <Card className="py-2"><table className="stack w-full">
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
                          <a href={`#/jobs/${encodeURIComponent(job.id)}`} aria-label={`Job ${job.id}`}>
                            {job.id}
                          </a>
                        </td>
                        <td data-label="Name" className="wrap">{job.name}</td>
                        {admin && <td data-label="User">{job.user}</td>}
                        <td data-label="State"><Badge state={job.parked ? 'parked' : job.state} /></td>
                        <td data-label="Cards" className="nowrap">{job.gpus.join(', ') || '—'}</td>
                        <td data-label="VRAM" className="nowrap">{vram(job)}</td>
                        <td data-label="Submitted" className="nowrap"><RelativeTime ts={job.submitted_at} /></td>
                        <td data-label="Run time" className="nowrap"><RunTime start={job.started_at} end={job.ended_at} /></td>
                        <td data-label="Detail" className="wrap">
                          <span>
                            {job.detail || '—'}
                            {job.estimated_start_at && (
                              <span className="muted"> (expected <RelativeTime ts={job.estimated_start_at} />)</span>
                            )}
                          </span>
                        </td>
                        <td>
                          {canCancel(job) && (
                            <div className="flex justify-end gap-1.5">
                              {job.state === 'queued' && <ParkButton job={job} action={action} />}
                              <CancelButton job={job} action={action} />
                            </div>
                          )}
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table></Card>
              )}
              <nav className="mt-4 flex justify-end gap-2" aria-label="Pages">
                {before && <Button href={link(state)}>Newest</Button>}
                {next && <Button href={link(state, next)}>Older →</Button>}
              </nav>
            </>
          )
        }}
      </Loaded>
    </>
  )
}
