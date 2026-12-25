import { useEffect, useId, useRef, useState } from 'react'
import { api } from './api.js'
import { size } from './format.js'

export const Badge = ({ state }) => <span className={`badge badge-${state}`}>{state}</span>

export const Alert = ({ children }) => (children ? <p className="alert" role="alert">{children}</p> : null)

// Loading and error states shared by every polled view.
export function Loaded({ poll, children }) {
  return (
    <>
      <Alert>{poll.error?.message}</Alert>
      {poll.data ? children(poll.data) : !poll.error && <p className="muted" role="status">Loading…</p>}
    </>
  )
}

export function Meter({ label, value, max, text }) {
  const id = useId()
  return (
    <div className="meter">
      <div className="meter-head"><label htmlFor={id}>{label}</label><span>{text}</span></div>
      <progress id={id} value={Math.min(value, max)} max={max || 1}>{text}</progress>
    </div>
  )
}

export const MemoryMeter = ({ label, used, total }) => (
  <Meter label={label} value={used} max={total} text={`${size(used)} of ${size(total)}`} />
)

export function Confirm({ title, action, onConfirm, onClose, children }) {
  const ref = useRef(null)
  const titleId = useId()
  useEffect(() => { if (!ref.current.open) ref.current.showModal() }, [])
  return (
    <dialog ref={ref} aria-labelledby={titleId} onClose={onClose}>
      <h2 id={titleId}>{title}</h2>
      <div>{children}</div>
      <div className="actions">
        <button type="button" autoFocus onClick={() => ref.current.close()}>Back</button>
        <button type="button" className="danger" onClick={() => { ref.current.close(); onConfirm() }}>{action}</button>
      </div>
    </dialog>
  )
}

// Runs a POST, keeping its error for display.
export function useAction(after) {
  const [error, setError] = useState(null)
  const [busy, setBusy] = useState(false)
  const run = async (path, body) => {
    setBusy(true)
    setError(null)
    try {
      await api(path, { method: 'POST', body })
    } catch (e) {
      setError(e.message)
    }
    setBusy(false)
    after()
  }
  return { run, error, busy }
}

// With `array`, every unfinished task of the job's array.
export function CancelButton({ job, action, array = false }) {
  const [asking, setAsking] = useState(false)
  const what = array ? `array ${job.array_id}` : `job ${job.id}`
  return (
    <>
      <button type="button" className="danger" disabled={action.busy} onClick={() => setAsking(true)}
        aria-label={`Cancel ${what}`}>{array ? 'Cancel array' : 'Cancel'}</button>
      {asking && (
        <Confirm title={`Cancel ${what}?`} action={array ? 'Cancel all tasks' : 'Cancel job'} onClose={() => setAsking(false)}
          onConfirm={() => action.run(`jobs/${encodeURIComponent(job.id)}/cancel${array ? '?array=true' : ''}`)}>
          <p className="wrap">{job.name}</p>
        </Confirm>
      )}
    </>
  )
}
