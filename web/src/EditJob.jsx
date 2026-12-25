import { useEffect, useId, useRef, useState } from 'react'
import { Button } from './shadcn.jsx'
import { Alert, useAction } from './ui.jsx'

// Kept from starting, or let go; a queued job keeps its place meanwhile.
export function ParkButton({ job, action, array = false }) {
  const parked = !job.parked
  const what = array ? `array ${job.array_id}` : `job ${job.id}`
  const verb = parked ? 'Park' : 'Unpark'
  return (
    <Button size="sm" disabled={action.busy} aria-label={`${verb} ${what}`}
      onClick={() => action.run(
        `jobs/${encodeURIComponent(job.id)}/edit${array ? '?array=true' : ''}`, { parked }, { toast: `${verb}ed ${what}` },
      )}>
      {array ? `${verb} array` : verb}
    </Button>
  )
}

const gib = (mib) => String(Math.round((mib / 1024) * 100) / 100)
const number = (text) => (text.trim() === '' ? null : Number(text))

// [key, label, hint, its text now, what the text means to the API, input attributes]
const FIELDS = [
  ['vram_mib', 'VRAM per card (GiB)', 'Empty for whole cards', (j) => (j.vram_mib ? gib(j.vram_mib) : ''), (n) => Math.round((n ?? 0) * 1024), { min: 0, step: 'any' }],
  ['ram_mib', 'RAM (GiB)', '', (j) => gib(j.ram_mib), (n) => Math.round(n * 1024), { min: 0.01, step: 'any', required: true }],
  ['cpus', 'CPUs', '', (j) => String(j.cpus), (n) => n, { min: 1, step: 1, required: true }],
  ['time_s', 'Time limit (minutes)', 'A limit can be changed, not removed', (j) => (j.time_limit_s ? String(Math.ceil(j.time_limit_s / 60)) : ''), (n) => (n === null ? null : Math.round(n * 60)), { min: 1, step: 'any' }],
  ['priority', 'Priority', 'Higher goes first; above 0 needs an admin', (j) => String(j.priority), (n) => n, { step: 1, required: true }],
]

export function EditButton({ job, after }) {
  const [open, setOpen] = useState(false)
  return (
    <>
      <Button size="sm" onClick={() => setOpen(true)} aria-label={`Edit job ${job.id}`}>Edit</Button>
      {open && <EditJob job={job} after={after} onClose={() => setOpen(false)} />}
    </>
  )
}

function EditJob({ job, after, onClose }) {
  const ref = useRef(null)
  const titleId = useId()
  // As it was when the dialog opened: polling must not undo what is being typed.
  const [before] = useState(() => Object.fromEntries(FIELDS.map(([key, , , text]) => [key, text(job)])))
  const [form, setForm] = useState(before)
  const action = useAction(after)
  useEffect(() => { if (!ref.current.open) ref.current.showModal() }, [])

  const submit = async (e) => {
    e.preventDefault()
    const changed = FIELDS.filter(([key]) => form[key] !== before[key])
    const body = Object.fromEntries(changed.map(([key, , , , value]) => [key, value(number(form[key]))]))
    if (!changed.length) return ref.current.close()
    const res = await action.run(`jobs/${encodeURIComponent(job.id)}/edit`, body, { toast: `Changed job ${job.id}` })
    if (res.ok) ref.current?.close()
  }

  return (
    <dialog ref={ref} aria-labelledby={titleId} onClose={onClose}>
      <h2 id={titleId}>Edit job {job.id}</h2>
      <p className="muted mt-1">It keeps its place in the queue.</p>
      <form className="mt-4 grid gap-3" onSubmit={submit}>
        <Alert>{action.error}</Alert>
        {FIELDS.filter(([key]) => key !== 'vram_mib' || job.uses_gpu).map(([key, label, hint, , , attrs]) => (
          <label key={key} className="grid gap-1 font-medium">
            {label}
            <input type="number" value={form[key]} onChange={(e) => setForm({ ...form, [key]: e.target.value })} {...attrs}
              required={attrs.required || (key === 'time_s' && Boolean(job.time_limit_s))} />
            {hint && <span className="muted text-[13px] font-normal">{hint}</span>}
          </label>
        ))}
        <div className="mt-2 flex flex-wrap justify-end gap-2">
          <Button onClick={() => ref.current.close()}>Back</Button>
          <Button type="submit" variant="default" disabled={action.busy}>Save</Button>
        </div>
      </form>
    </dialog>
  )
}
