import { size, time } from './format.js'
import { Badge, Loaded, MemoryMeter, Meter } from './ui.jsx'

export default function Overview({ status }) {
  return (
    <>
      <h1>Overview</h1>
      <Loaded poll={status}>
        {(s) => (
          <>
            <div className="cards">
              {s.gpus.map((gpu) => <Gpu key={gpu.index} gpu={gpu} services={s.services} />)}
              <section className="card">
                <h2>Host</h2>
                <MemoryMeter label="RAM used" used={s.ram_total_mib - s.ram_available_mib} total={s.ram_total_mib} />
                <Meter label="CPUs reserved" value={s.cpus_reserved} max={s.cpus} text={`${s.cpus_reserved} of ${s.cpus}`} />
              </section>
            </div>
            <Services services={s.services} />
          </>
        )}
      </Loaded>
    </>
  )
}

function Gpu({ gpu, services }) {
  const here = services.filter((s) => s.state !== 'stopped' && s.gpus.includes(gpu.index))
  const used = gpu.total_mib - gpu.free_mib
  return (
    <section className="card">
      <h2>GPU {gpu.index} {gpu.drained && <Badge state="drained" />}</h2>
      <p className="muted">{gpu.name}</p>
      {gpu.drained && (
        <p className="notice">
          Drained: {gpu.drained.reason} (by {gpu.drained.by}, {time(gpu.drained.at)})
        </p>
      )}
      <MemoryMeter label="VRAM used" used={used} total={gpu.total_mib} />
      <Meter label="Utilisation" value={gpu.util_pct} max={100} text={`${gpu.util_pct}%`} />
      <Sensors gpu={gpu} />
      <h3>Held by</h3>
      <ul className="holders">
        {gpu.allocations.map((a, i) => (
          <li key={a.job_id ?? `other-${i}`}>
            <span className="wrap">
              {a.job_id === null
                ? <span className="muted">Another user’s job</span>
                : <><a href={`#/jobs/${encodeURIComponent(a.job_id)}`}>Job {a.job_id}</a> {a.label} · {a.user}</>}
            </span>
            <span>{a.vram_mib ? size(a.vram_mib) : 'whole card'}</span>
          </li>
        ))}
        {here.map((s) => (
          <li key={`service-${s.name}`}>
            <span className="wrap">Service {s.name}</span>
            <span>{size(s.current_mib || s.vram_mib)} <Badge state={s.state} /></span>
          </li>
        ))}
        {!gpu.allocations.length && !here.length && (
          <li className="muted">{used > 1024 ? 'Processes outside vramd' : 'Nothing'}</li>
        )}
      </ul>
    </section>
  )
}

function Sensors({ gpu }) {
  const read = [
    gpu.temp_c != null && `Temperature ${gpu.temp_c} °C`,
    gpu.power_w != null && `Power ${gpu.power_w} W`,
  ].filter(Boolean)
  return read.length > 0 && <p className="muted">{read.join(' · ')}</p>
}

function Services({ services }) {
  return (
    <section>
      <h2>LLM services</h2>
      {!services.length ? <p className="muted">No services configured. <a href="#/docs/llm-servers">How to add one</a>.</p> : (
        <div className="table-wrap" role="region" aria-label="LLM services table" tabIndex={0}>
          <table>
            <thead>
              <tr>
                <th>Name</th><th>State</th><th>GPUs</th><th className="num">VRAM</th>
                <th className="num">In flight</th><th className="num">Waiting</th><th>Listen</th><th>Detail</th>
              </tr>
            </thead>
            <tbody>
              {services.map((s) => (
                <tr key={s.name}>
                  <th scope="row">{s.name}</th>
                  <td><Badge state={s.state} /></td>
                  <td>{s.gpus.join(', ') || '—'}</td>
                  <td className="num">
                    {s.current_mib > 0 && s.current_mib < s.vram_mib && `${size(s.current_mib)} / `}{size(s.vram_mib)}
                  </td>
                  <td className="num">{s.in_flight}</td>
                  <td className="num">{s.waiting}</td>
                  <td>{s.listen}</td>
                  <td>{s.detail || '—'}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </section>
  )
}
