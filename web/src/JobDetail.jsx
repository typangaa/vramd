import { usePoll } from './api.js'
import { ENDED, duration, size, time, vram } from './format.js'
import { Badge, Card } from './shadcn.jsx'
import { Loaded, Meter, RelativeTime, useSecond } from './ui.jsx'

function detailLabel(state) {
  if (state === 'queued') return 'Waiting because'
  if (state === 'stopping') return 'Stopping because'
  return state === 'running' ? 'Warning' : 'Ended because'
}

export default function JobDetail({ id, hideBanner = false }) {
  const poll = usePoll(`jobs/${encodeURIComponent(id)}`, 2000, (job) => ENDED.includes(job.state))

  return (
    <>
      <p className="mb-3"><a href="#/jobs">← All jobs</a></p>
      <Loaded poll={poll} hideBanner={hideBanner}>
        {(job) => (
          <>
            <header className="mb-4">
              <h1 className="mb-1 flex flex-wrap items-center gap-2.5">Job <span>{id}</span> <Badge state={job.parked ? 'parked' : job.state} /></h1>
              <p className="wrap lead">{job.name}</p>
            </header>

            {job.detail && (
              <p className="notice wrap">
                <strong>{detailLabel(job.state)}:</strong> {job.detail}
              </p>
            )}

            {job.array_id && (
              <p className="muted mb-4">
                Part of array <span>{job.array_id}</span>
                {job.id !== job.array_id && <> · <a href={`#/jobs/${encodeURIComponent(job.array_id)}`}>First task ({job.array_id})</a></>}
                . Each array task has its own numeric id.
              </p>
            )}

            <Timeline job={job} />
            <Facts job={job} />
            <p className="muted mt-4">
              {job.kind === 'submit' && <>Its log: <code>vramd logs {job.id}</code>. </>}
              {!ENDED.includes(job.state) && <>To stop it: <code>vramd cancel {job.id}</code>.</>}
            </p>
          </>
        )}
      </Loaded>
    </>
  )
}

function Timeline({ job }) {
  const nowSec = useSecond(Boolean(job.started_at && !job.ended_at))
  const elapsed = job.started_at ? Math.max((job.ended_at ?? nowSec) - job.started_at, 0) : 0

  return (
    <Card className="timeline-card mb-4" aria-label="Job timeline">
      <ol className="grid grid-cols-[repeat(auto-fit,minmax(min(180px,100%),1fr))] gap-4">
        <li className="grid content-start">
          <span className="text-[13px] text-muted-foreground">Submitted</span>
          <RelativeTime ts={job.submitted_at} />
          <span className="muted">{time(job.submitted_at)}</span>
        </li>
        <li className="grid content-start">
          <span className="text-[13px] text-muted-foreground">{job.started_at ? 'Started' : 'Expected start'}</span>
          {job.started_at ? (
            <>
              <RelativeTime ts={job.started_at} />
              <span className="muted">{time(job.started_at)}</span>
            </>
          ) : job.estimated_start_at ? (
            <>
              <RelativeTime ts={job.estimated_start_at} />
              <span className="muted">{time(job.estimated_start_at)}</span>
            </>
          ) : (
            <span className="muted">{ENDED.includes(job.state) ? 'Did not start' : 'No estimate'}</span>
          )}
        </li>
        <li className="grid content-start">
          <span className="text-[13px] text-muted-foreground">{job.ended_at ? 'Ended' : 'Status'}</span>
          {job.ended_at ? (
            <>
              <RelativeTime ts={job.ended_at} />
              <span className="muted">{time(job.ended_at)}</span>
            </>
          ) : (
            <span className="muted">{job.started_at ? `${job.state === 'stopping' ? 'Stopping' : 'Running'} (${duration(elapsed)})` : job.state}</span>
          )}
        </li>
      </ol>
      {job.time_limit_s ? (
        job.started_at ? (
          <Meter
            label="Time used"
            value={elapsed}
            max={job.time_limit_s}
            text={`${duration(elapsed)} of ${duration(job.time_limit_s)}`}
            tone={elapsed >= job.time_limit_s ? 'danger' : elapsed >= job.time_limit_s * 0.85 ? 'warn' : undefined}
          />
        ) : (
          <p className="muted mt-4">Time limit <span>{duration(job.time_limit_s)}</span></p>
        )
      ) : (
        <p className="muted mt-4">No time limit</p>
      )}
    </Card>
  )
}

function Facts({ job }) {
  const facts = [
    ['User', job.user],
    ['Kind', `${job.kind}, ${job.class}`],
    ...(job.array_id ? [['Array', job.array_id]] : []),
    ['Cards', job.gpus.join(', ') || '—'],
    ['VRAM', vram(job)],
    ['RAM', size(job.ram_mib)],
    ['CPUs', job.cpus],
    ['Priority', job.priority],
    ...(job.peak ? [
      ['Peak VRAM', size(job.peak.peak_vram_mib)],
      ['Peak RAM', size(job.peak.peak_ram_mib)],
      ['CPU time', duration(job.peak.cpu_ms / 1000)],
    ] : []),
  ]
  return (
    <Card><dl className="facts">
      {facts.map(([name, value]) => <div key={name}><dt>{name}</dt><dd>{value}</dd></div>)}
    </dl></Card>
  )
}
