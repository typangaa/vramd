import { useState } from 'react'
import { Button, Card as Panel } from './shadcn.jsx'
import { FULL, SCENARIOS } from './scenarios.js'

const gb = (n) => `${Math.round(n * 10) / 10} GB`
const NAMES = Object.keys(SCENARIOS)

function Card({ index, jobs }) {
  const free = FULL - jobs.reduce((sum, [, size]) => sum + size, 0)
  const words = jobs.map(([name, size, , note]) => `${name}: ${note === 'whole card' ? note : gb(size) + (note ? `, ${note}` : '')}`)
  if (free > 0) words.push(`${gb(free)} free`)
  let left = 0
  return (
    <>
      <h3>GPU {index}</h3>
      <svg className="lane" aria-hidden="true">
        <rect className="free" width="100%" height="100%" />
        {jobs.map(([name, size, kind]) => {
          const x = left
          left += (size / FULL) * 100
          return <rect key={name} className={kind || 'batch'} x={`${x}%`} width={`${left - x}%`} height="100%" />
        })}
      </svg>
      <p className="muted">{words.join(' · ')}</p>
    </>
  )
}

export default function HowItWorks() {
  const [[name, at], go] = useState([NAMES[0], 0])
  const steps = SCENARIOS[name]
  const [title, text, command, gpu0, gpu1, waiting] = steps[at]
  return (
    <>
      <p className="lead">
        You say how much GPU memory, CPU and RAM a job needs. vramd starts it when there is room, and asks the LLM
        server to shrink or step aside when there is not.
      </p>
      <ol>
        <li><strong>Ask</strong> with <code>vramd submit</code>, <code>run</code> or <code>hold</code>.</li>
        <li><strong>Check:</strong> a request that can never fit the machine or your limits is refused at once, with the reason.</li>
        <li><strong>Wait:</strong> the rest is queued on disk. <code>vramd why</code> says what a job waits for.</li>
        <li><strong>Run:</strong> each job is its own systemd unit with CPU and RAM limits, so it outlives a restart of vramd.</li>
        <li><strong>Give back:</strong> the next job starts, or the LLM server grows back.</li>
      </ol>
      <h2>Step through a scenario</h2>
      <label className="my-4 flex flex-wrap items-center gap-2 font-medium">
        Scenario{' '}
        <select id="scenario" value={name} onChange={(e) => go([e.target.value, 0])}>
          {NAMES.map((n) => <option key={n}>{n}</option>)}
        </select>
      </label>
      <Panel>
        <Card index={0} jobs={gpu0} />
        <Card index={1} jobs={gpu1} />
        <h3>Waiting</h3>
        {waiting.length
          ? <ul>{waiting.map(([who, why]) => <li key={who}><strong>{who}</strong>: {why}</li>)}</ul>
          : <p className="muted">Nothing</p>}
        <p className="muted flex flex-wrap gap-4 text-[13px]">
          {[['LLM server', 'var(--p1)'], ['batch job', 'var(--p0)'], ['person', 'var(--p3)']].map(([label, color]) => (
            <span key={label} className="inline-flex items-center gap-1.5"><span className="swatch" style={{ background: color }} />{label}</span>
          ))}
        </p>
      </Panel>
      <div aria-live="polite">
        <h3>Step {at + 1} of {steps.length}: {title}</h3>
        <p>{text}</p>
      </div>
      <pre>{command}</pre>
      <p className="flex justify-end gap-2">
        <Button disabled={!at} onClick={() => go([name, at - 1])}>Back</Button>
        <Button onClick={() => go([name, (at + 1) % steps.length])}>
          {at + 1 < steps.length ? 'Next step' : 'Start again'}
        </Button>
      </p>
      <p>Next: <a href="#/docs/using-it">using it</a>, or <a href="#/docs/scheduling">who gets a card</a>.</p>
    </>
  )
}
