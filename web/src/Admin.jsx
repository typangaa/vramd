import { useState } from 'react'
import { Alert, Badge, Confirm, Loaded, useAction } from './ui.jsx'

export default function Admin({ status }) {
  return (
    <>
      <h1>Admin</h1>
      <p className="muted">A drained GPU takes no new jobs until it is resumed. <a href="#/docs/using-it/draining-a-card">About draining</a></p>
      <Loaded poll={status}>
        {(s) => (
          <div className="cards">
            {s.gpus.map((gpu) => <GpuControl key={gpu.index} gpu={gpu} refresh={status.refresh} />)}
          </div>
        )}
      </Loaded>
    </>
  )
}

function GpuControl({ gpu, refresh }) {
  const [reason, setReason] = useState('')
  const [preempt, setPreempt] = useState(false)
  const [asking, setAsking] = useState(false)
  const action = useAction(refresh)
  const path = `gpus/${gpu.index}`

  const submit = (e) => {
    e.preventDefault()
    if (reason.trim()) setAsking(true)
  }
  const drain = async () => {
    await action.run(`${path}/drain`, { reason: reason.trim(), preempt })
    setReason('')
    setPreempt(false)
  }

  return (
    <section className="card">
      <h2>GPU {gpu.index} <Badge state={gpu.drained ? 'drained' : 'available'} /></h2>
      <Alert>{action.error}</Alert>
      {gpu.drained ? (
        <>
          <p className="wrap">Reason: {gpu.drained.reason} (by {gpu.drained.by})</p>
          <button type="button" disabled={action.busy} onClick={() => action.run(`${path}/resume`)}>
            Resume GPU {gpu.index}
          </button>
        </>
      ) : (
        <form onSubmit={submit}>
          <label className="field">
            Reason
            <input value={reason} onChange={(e) => setReason(e.target.value)} required pattern=".*\S.*" maxLength={200} />
          </label>
          <p><label>
            <input type="checkbox" checked={preempt} onChange={(e) => setPreempt(e.target.checked)} />{' '}
            Also stop its LLM servers and preemptible jobs
          </label></p>
          <button type="submit" className="danger" disabled={action.busy}>Drain GPU {gpu.index}</button>
        </form>
      )}
      {asking && (
        <Confirm title={`Drain GPU ${gpu.index}?`} action="Drain" onConfirm={drain} onClose={() => setAsking(false)}>
          <p>
            No new jobs will start here. {preempt
              ? 'LLM servers and preemptible jobs on it are stopped; other jobs continue.'
              : 'Running jobs continue.'}
          </p>
        </Confirm>
      )}
    </section>
  )
}
