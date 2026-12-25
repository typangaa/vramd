import { useState } from 'react'
import { Badge, Button, Card } from './shadcn.jsx'
import { Alert, Confirm, Loaded, RelativeTime, useAction } from './ui.jsx'

export default function Admin({ status }) {
  return (
    <>
      <h1>Admin</h1>
      <p className="muted mt-1 mb-4">
        A drained GPU takes no new jobs until it is resumed.{' '}
        <a href="#/docs/draining-a-card">About draining</a>
      </p>
      <Loaded poll={status} hideBanner>
        {(s) => (
          !s.gpus.length ? (
            <p className="muted">No GPUs detected. vramd schedules CPU and RAM only.</p>
          ) : (
            <div className="grid items-start gap-4 lg:grid-cols-2">
              {s.gpus.map((gpu) => (
                <GpuControl key={gpu.index} gpu={gpu} services={s.services} refresh={status.refresh} />
              ))}
            </div>
          )
        )}
      </Loaded>
    </>
  )
}

function GpuControl({ gpu, services, refresh }) {
  const [reason, setReason] = useState('')
  const [preempt, setPreempt] = useState(false)
  const [confirmMode, setConfirmMode] = useState(null) // 'drain' | 'resume' | 'preempt'
  const [left, setLeft] = useState(null)
  const action = useAction(refresh)
  const path = `gpus/${gpu.index}`
  const activeServices = services.filter((s) => s.state !== 'stopped' && s.gpus.includes(gpu.index))
  const holderCount = gpu.allocations.length + activeServices.length

  const submit = (e) => {
    e.preventDefault()
    if (reason.trim()) setConfirmMode('drain')
  }

  const doDrain = async (withPreempt, drainReason) => {
    const res = await action.run(
      `${path}/drain`,
      { reason: drainReason, preempt: withPreempt },
      { toast: `Drained GPU ${gpu.index}` },
    )
    if (res.ok) {
      setReason('')
      setPreempt(false)
      setLeft(withPreempt ? (res.data?.left ?? []) : null)
    }
  }

  const doResume = async () => {
    const res = await action.run(`${path}/resume`, undefined, { toast: `Resumed GPU ${gpu.index}` })
    if (res.ok) setLeft(null)
  }

  return (
    <Card>
      <div className="flex items-center justify-between gap-2">
        <h2>GPU {gpu.index}</h2>
        <Badge state={gpu.drained ? 'drained' : 'accepts jobs'} />
      </div>
      <p className="muted mt-1 mb-4">
        {gpu.name} · {holderCount ? `${holderCount} active holder${holderCount === 1 ? '' : 's'}` : 'no active holders'}
      </p>
      <Alert>{action.error}</Alert>

      {gpu.drained ? (
        <div>
          <p className="notice wrap">
            Reason: {gpu.drained.reason} (by {gpu.drained.by}, <RelativeTime ts={gpu.drained.at} />)
          </p>
          <div className="flex flex-wrap gap-2">
            <Button disabled={action.busy} aria-busy={action.busy || undefined}
              onClick={() => setConfirmMode('resume')}>
              {action.busy ? 'Working…' : `Resume GPU ${gpu.index}`}
            </Button>
            {holderCount > 0 && (
              <Button variant="destructive" disabled={action.busy} aria-busy={action.busy || undefined}
                onClick={() => setConfirmMode('preempt')}>
                Preempt running work
              </Button>
            )}
          </div>
        </div>
      ) : (
        <form onSubmit={submit}>
          <label className="mb-3 grid gap-1.5 font-medium">
            Reason
            <input
              value={reason}
              onChange={(e) => setReason(e.target.value)}
              required
              pattern=".*\S.*"
              maxLength={200}
              placeholder="e.g. fan replacement"
            />
          </label>
          <label className="flex min-h-8 cursor-pointer items-center gap-2">
            <input type="checkbox" className="size-4 accent-primary" checked={preempt} onChange={(e) => setPreempt(e.target.checked)} />
            <span>Also stop its LLM servers and preemptible jobs</span>
          </label>
          <p className="muted mt-1 mb-4 text-[13px]">
            LLM servers stop once in-flight requests finish; <code className="nowrap">--preemptible</code> jobs are stopped and <code className="nowrap">--requeue</code> jobs queue again; other jobs continue.
          </p>
          <Button type="submit" variant="destructive" disabled={action.busy} aria-busy={action.busy || undefined}>
            {action.busy ? 'Draining…' : `Drain GPU ${gpu.index}`}
          </Button>
        </form>
      )}

      {left !== null && (
        <div className="mt-4 border-t pt-4">
          <h3>Jobs remaining on GPU {gpu.index}</h3>
          {left.length ? (
            <ul className="mt-2 grid gap-2">
              {left.map((j) => (
                <li key={j.id} className="flex justify-between gap-2">
                  <span className="wrap">
                    <a href={`#/jobs/${encodeURIComponent(j.id)}`}>Job {j.id}</a> {j.name}
                  </span>
                  <span className="muted">{j.user}</span>
                </li>
              ))}
            </ul>
          ) : (
            <p className="muted">No non-preemptible jobs remain on GPU {gpu.index}.</p>
          )}
        </div>
      )}

      {confirmMode === 'drain' && (
        <Confirm title={`Drain GPU ${gpu.index}?`} action="Drain" onConfirm={() => doDrain(preempt, reason.trim())} onClose={() => setConfirmMode(null)}>
          <p>
            No new jobs will start on GPU {gpu.index}.{' '}
            {preempt
              ? 'LLM servers stop once in-flight requests finish; preemptible jobs are stopped and requeue jobs queue again; other jobs continue.'
              : 'Running jobs continue.'}
          </p>
        </Confirm>
      )}
      {confirmMode === 'preempt' && (
        <Confirm title={`Preempt work on GPU ${gpu.index}?`} action="Preempt" onConfirm={() => doDrain(true, '')} onClose={() => setConfirmMode(null)}>
          <p>
            LLM servers stop once in-flight requests finish; preemptible jobs are stopped and requeue jobs queue again; other jobs continue.
          </p>
        </Confirm>
      )}
      {confirmMode === 'resume' && (
        <Confirm title={`Resume GPU ${gpu.index}?`} action="Resume" tone="primary" onConfirm={doResume} onClose={() => setConfirmMode(null)}>
          <p>GPU {gpu.index} will accept new jobs again.</p>
        </Confirm>
      )}
    </Card>
  )
}
