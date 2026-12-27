import { useEffect, useRef, useState } from 'react'
import { hm } from './format.js'
import { areas, hourMarks } from './timeline.js'

export const Swatch = ({ color }) => <span aria-hidden="true" className="swatch" style={{ background: color }} />

export function useWidth() {
  const ref = useRef(null)
  const [width, setWidth] = useState(0)
  useEffect(() => {
    const observer = new ResizeObserver(([entry]) => setWidth(entry.contentRect.width))
    observer.observe(ref.current)
    return () => observer.disconnect()
  }, [])
  return [ref, width]
}

export function Areas({ data, values, max, label }) {
  return (
    <svg role="img" aria-label={label} viewBox="0 0 1000 100" preserveAspectRatio="none" className="absolute inset-0 size-full">
      {areas(data, values, max).map((a) => <path key={a.key} d={a.d} fill={a.color} />)}
    </svg>
  )
}

const DAY = 24
// Times below or above a chart from `from` to `to`; "Now" always shows, and hides what it would touch.
export function Axis({ from, to, now, width }) {
  const hours = (to - from) / 3600
  const every = [1, 2, 3, 6, 12, DAY].find((n) => width / (hours / n) > 64) ?? 2 * DAY
  const x = (t) => (t - from) / (to - from) * width
  const nowX = x(now)
  const nowAt = Math.min(nowX, width - 38) // its middle
  const marks = hourMarks(from, to, Math.min(every, DAY))
    .filter((t, i) => (every <= DAY || i % 2 === 0) && x(t) > 20 && x(t) < width - 24 && Math.abs(x(t) - nowAt) > 66)
  const text = (t) => (hours > 2 * DAY ? new Date(t * 1000).toLocaleDateString(undefined, { month: 'short', day: 'numeric' }) : hm(t))
  return (
    <div aria-hidden="true" className="relative h-6 text-[13px] text-muted-foreground">
      {marks.map((t) => <span key={t} className="absolute -translate-x-1/2 whitespace-nowrap" style={{ left: x(t) }}>{text(t)}</span>)}
      {width > 0 && (
        <span className={`absolute whitespace-nowrap text-now ${nowX > width - 40 ? 'right-0' : '-translate-x-1/2'}`}
          style={nowX > width - 40 ? undefined : { left: nowX }}>
          Now {hm(now)}
        </span>
      )}
    </div>
  )
}
