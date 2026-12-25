import { useState } from 'react'
import { Alert, Badge, Confirm, Loaded, RelativeTime, useAction } from './ui.jsx'

export default function Admin({ status }) {
  return (
    <>
      <h1>Admin</h1>
      <p className="muted">
        A drained GPU takes no new jobs until it is resumed.{' '}
        <a href="#/docs/draining-a-card">About draining</a>
      </p>
      <Loaded poll={status} cards={2} hideBanner>
        {(s) => (
          !s.gpus.length ? (
            <p className="muted">No GPUs detected. vramd schedules CPU and RAM only.</p>
          ) : (
            <div className="cards">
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
    <section className="card">
      <div className="card-head">
        <h2>GPU {gpu.index}</h2>
        <Badge state={gpu.drained ? 'drained' : 'accepts-jobs'} label={gpu.drained ? 'drained' : 'accepts jobs'} />
      </div>
      <p className="muted gpu-name">
        {gpu.name} · {holderCount ? `${holderCount} active holder${holderCount === 1 ? '' : 's'}` : 'no active holders'}
      </p>
      <Alert>{action.error}</Alert>

      {gpu.drained ? (
        <div className="admin-drained">
          <p className="notice wrap">
            Reason: {gpu.drained.reason} (by {gpu.drained.by}, <RelativeTime ts={gpu.drained.at} />)
          </p>
          <div className="admin-buttons">
            <button type="button" disabled={action.busy} aria-busy={action.busy || undefined}
              onClick={() => setConfirmMode('resume')}>
              {action.busy ? 'Working…' : `Resume GPU ${gpu.index}`}
            </button>
            {holderCount > 0 && (
              <button type="button" className="danger" disabled={action.busy} aria-busy={action.busy || undefined}
                onClick={() => setConfirmMode('preempt')}>
                Preempt running work
              </button>
            )}
          </div>
        </div>
      ) : (
        <form onSubmit={submit}>
          <label className="field">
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
          <label className="check-row">
            <input type="checkbox" checked={preempt} onChange={(e) => setPreempt(e.target.checked)} />
            <span>Also stop its LLM servers and preemptible jobs</span>
          </label>
          <p className="muted admin-note">
            LLM servers stop once in-flight requests finish; <code className="nowrap">--preemptible</code> jobs are stopped and <code className="nowrap">--requeue</code> jobs queue again; other jobs continue.
          </p>
          <button type="submit" className="danger" disabled={action.busy} aria-busy={action.busy || undefined}>
            {action.busy ? 'Draining…' : `Drain GPU ${gpu.index}`}
          </button>
        </form>
      )}

      {left !== null && (
        <div className="left-jobs">
          <h3>Jobs remaining on GPU {gpu.index}</h3>
          {left.length ? (
            <ul className="holders">
              {left.map((j) => (
                <li key={j.id}>
                  <span className="wrap">
                    <a className="mono" href={`#/jobs/${encodeURIComponent(j.id)}`}>Job {j.id}</a> {j.name}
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
    </section>
  )
}
