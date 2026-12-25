# vramd web UI contributor brief

This document holds the deliverable constraints, security rules, and screen list
for `web/`. For the implemented HTTP API contract, see
[`site/src/content/docs/web-api.md`](../site/src/content/docs/web-api.md).

## Deliverable

- Directory `web/`: React + Vite, plain JavaScript (no TypeScript). Runtime
  dependencies: `react`, `react-dom` only.
- `npm run dev` works with no backend (a mock of the API built into the dev
  server, not shipped in the build).
- `npm run build` writes `web/dist/` with fixed names: `index.html`,
  `assets/app.js`, `assets/app.css`. `web/dist/` is committed, so
  `cargo install` needs no Node. The daemon embeds those three files. It answers
  `GET /favicon.ico` with `204` because there is no icon among the three files
  and a `data:` icon is blocked by the CSP.
- Keep it small and readable; aim for about 2,000 lines in `web/src/`.

## Security rules

- Served with `Content-Security-Policy: default-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'`:
  no inline scripts or styles (including `style=` props), no CDN, no web fonts,
  no external requests.
- Job names, commands, details and logs are untrusted: render as text only. No
  `dangerouslySetInnerHTML`.
- No cookies. The session token lives in `sessionStorage` and is sent as
  `Authorization: Bearer <token>`.
- Login: `vramd web` prints `http://127.0.0.1:8787/#code=...`. Read the code from
  `location.hash`, remove it with `history.replaceState`, exchange it once.
  Without a token or code, show "run `vramd web` to get a login link" and the
  docs.
- Any `401` drops the token and returns to that screen.
- There is no job submission in the web UI.

## Screens

1. **Overview**: machine summary; each GPU (VRAM bar by kind of holder, utilisation, temperature, power, drained
   state and reason), RAM, CPUs, LLM services, running jobs and the oldest waiting ones.
2. **Jobs**: list with state filter and paging in the URL, and a text filter over the loaded page; cancel (with
   confirm; one job or, from its detail, its whole array); detail with timeline, resources and the reason it waits
   or ended; log viewer with follow, search, copy and download.
3. **Usage**: GPU-hours and CPU-hours per day for 7, 30 or 90 days; for admins, per user with share and fair-share
   factor.
4. **Admin** (only when `admin` is true): drain (optionally stopping what may be stopped) and resume a GPU.
5. **Docs** (also without a session): built at build time by `web/build/docs.js`
   from `site/src/content/docs/*.md`, `SECURITY.md`, `CHANGELOG.md` and
   `examples/vramd.toml`, grouped by `site/sidebar.js`, plus the interactive
   "How it works" view (`web/src/scenarios.js`).

Must work in light and dark (the system's choice or the user's) and from 360 px wide. `npm test` checks the built
files in a browser against the mock, with the daemon's CSP.
