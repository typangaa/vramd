// The shadcn/ui components we use, without their TypeScript. Radix parts that add <style> elements
// (Select, ScrollArea, modal Dialog and menus) are blocked by the daemon's CSP: do not add them.
import { cva } from 'class-variance-authority'
import { clsx } from 'clsx'
import { Tabs as RadixTabs, ToggleGroup as RadixToggle } from 'radix-ui'
import { twMerge } from 'tailwind-merge'

export const cn = (...classes) => twMerge(clsx(classes))

const button = cva(
  'inline-flex shrink-0 cursor-pointer items-center justify-center gap-2 rounded-md border text-sm font-medium whitespace-nowrap no-underline transition-colors disabled:pointer-events-none disabled:opacity-50 [&_svg]:size-4',
  {
    variants: {
      variant: {
        default: 'border-transparent bg-primary text-primary-foreground hover:bg-primary/90',
        outline: 'bg-card text-foreground shadow-xs hover:bg-muted aria-pressed:bg-muted',
        ghost: 'border-transparent bg-transparent text-foreground hover:bg-muted',
        destructive: 'border-transparent bg-destructive-soft text-destructive hover:bg-destructive hover:text-background',
      },
      size: { default: 'min-h-10 px-4', sm: 'min-h-8 px-3 text-[13px]', icon: 'size-8 p-0' },
    },
    defaultVariants: { variant: 'outline', size: 'default' },
  },
)

export function Button({ variant, size, className, href, ...props }) {
  const Tag = href ? 'a' : 'button'
  return <Tag type={href ? undefined : 'button'} href={href} className={cn(button({ variant, size }), className)} {...props} />
}

export const Card = ({ className, ...props }) => (
  <section className={cn('card min-w-0 rounded-xl border bg-card p-4 text-card-foreground shadow-xs', className)} {...props} />
)

const TONES = {
  ok: 'border-transparent bg-success-soft text-success',
  warn: 'border-transparent bg-warning-soft text-warning',
  bad: 'border-transparent bg-destructive-soft text-destructive',
}
const STATE_TONES = {
  running: 'ok', 'accepts jobs': 'ok', failed: 'bad', timeout: 'bad', unavailable: 'bad',
  stopping: 'warn', draining: 'warn', drained: 'warn', parked: 'warn', starting: 'warn', resizing: 'warn',
}

export const Badge = ({ state, className }) => (
  <span className={cn('badge inline-flex items-center rounded-md border px-2 py-0.5 text-[13px] leading-snug font-medium whitespace-nowrap', TONES[STATE_TONES[state]], className)}>
    {state}
  </span>
)

const LIST = 'inline-flex w-fit max-w-full flex-wrap gap-0.5 rounded-lg bg-muted p-[3px]'
const ITEM = 'inline-flex min-h-8 cursor-pointer items-center justify-center gap-1.5 rounded-md px-3 text-sm font-medium whitespace-nowrap text-foreground [&_svg]:size-4'

export const Tabs = RadixTabs.Root
export const TabsContent = RadixTabs.Content
export const TabsList = ({ tabs, ...props }) => (
  <RadixTabs.List className={LIST} {...props}>
    {tabs.map(([value, label]) => (
      <RadixTabs.Trigger key={value} value={value} className={cn(ITEM, 'data-[state=active]:bg-card data-[state=active]:shadow-sm')}>
        {label}
      </RadixTabs.Trigger>
    ))}
  </RadixTabs.List>
)

// One of a few choices; `options` are [value, label, icon]. With an icon, the label is read, not shown.
export const Choice = ({ value, onChange, options, ...props }) => (
  <RadixToggle.Root type="single" className={LIST} value={String(value)} onValueChange={(v) => v && onChange(v)} {...props}>
    {options.map(([v, label, Icon]) => (
      <RadixToggle.Item key={v} value={String(v)} aria-label={Icon && label} title={Icon && label}
        className={cn(ITEM, 'data-[state=on]:bg-card data-[state=on]:shadow-sm')}>
        {Icon ? <Icon aria-hidden="true" /> : label}
      </RadixToggle.Item>
    ))}
  </RadixToggle.Root>
)

export const Table = ({ label, className, children }) => (
  <div className="overflow-x-auto" role="region" aria-label={label} tabIndex={0}>
    <table className={cn('w-full text-sm', className)}>{children}</table>
  </div>
)
