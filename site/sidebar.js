export const BASE = '/vramd'

export const GENERATED = {
  settings: {
    source: 'examples/vramd.toml',
    title: 'All settings',
    description: 'Complete annotated vramd.toml configuration reference.',
    kind: 'toml',
  },
  security: {
    source: 'SECURITY.md',
    title: 'Security',
    description: 'Vulnerability reporting, trust boundaries, and known security limits.',
    kind: 'md',
  },
  changelog: {
    source: 'CHANGELOG.md',
    title: 'Changelog',
    description: 'Notable changes in each release of vramd.',
    kind: 'md',
  },
}

export const SIDEBAR = [
  {
    label: 'Start',
    items: [
      { id: 'how-it-works', label: 'How it works', interactive: true },
      { id: 'overview', label: 'Overview' },
      { id: 'install-single-user', label: 'Single-user mode' },
      { id: 'install-multi-user', label: 'Multi-user mode' },
      { id: 'upgrade-from-1x', label: 'Upgrading from 1.x' },
    ],
  },
  {
    label: 'Use',
    items: [
      { id: 'using-it', label: 'Using it' },
      { id: 'arrays-and-dependencies', label: 'Arrays and dependencies' },
      { id: 'scheduling', label: 'Who gets a card' },
      { id: 'web-interface', label: 'Web interface and metrics' },
      { id: 'agents', label: 'For agents' },
    ],
  },
  {
    label: 'LLM servers',
    items: [
      { id: 'llm-servers', label: 'LLM servers' },
      { id: 'elastic-vram', label: 'Elastic VRAM' },
      { id: 'gate-keys', label: 'Gate keys' },
      { id: 'llm-remote-clients', label: 'Clients on other machines' },
      { id: 'llm-servers-multi-user', label: 'Multi-user LLM servers' },
    ],
  },
  {
    label: 'Administer',
    items: [
      { id: 'limits-and-fair-share', label: 'Limits, quotas and fair share' },
      { id: 'draining-a-card', label: 'Draining a card' },
      { id: 'configuration', label: 'Changing the configuration' },
      { id: 'settings', label: 'All settings', generated: true },
      { id: 'restarts-and-reboots', label: 'Restarts and reboots' },
      { id: 'logs-and-events', label: 'Logs and events' },
      { id: 'backup-and-restore', label: 'Data, backup and restore' },
      { id: 'troubleshooting', label: 'Troubleshooting' },
    ],
  },
  {
    label: 'Reference',
    items: [
      { id: 'security', label: 'Security', generated: true },
      { id: 'security-model', label: 'Security model and limits' },
      { id: 'web-api', label: 'Web API' },
      { id: 'compared-with-slurm', label: 'Compared with Slurm' },
      { id: 'changelog', label: 'Changelog', generated: true },
      { id: 'development', label: 'Development' },
    ],
  },
]

export const ALL_IDS = new Set(SIDEBAR.flatMap((g) => g.items.map((i) => i.id)))
