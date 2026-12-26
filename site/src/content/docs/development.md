---
title: Development
description: Run tests, build the docs site and web UI, and configure development environment variables.
---

```sh
scripts/check.sh          # what CI checks, side by side; --vm adds the VM tests
cargo test                # no GPU needed
tests/vm/run.sh           # in a VM: systemd, several users, reboot, the .deb
scripts/line-budget.sh
(cd web && npm ci && npm run build)            # after a change in web/ or to these docs
(cd site && npm ci && npm run build && npm test)  # after a change in site/ or to these docs
```

`web/dist` is committed, and CI checks that it is up to date. Both the docs site
and the web UI read their pages from `site/src/content/docs/`, `SECURITY.md`,
`CHANGELOG.md` and `examples/vramd.toml`, grouped by `site/sidebar.js`. A new
page must be listed in `site/sidebar.js`. For web UI design rules and screens,
see [`docs/web-ui.md`](https://github.com/typangaa/vramd/blob/main/docs/web-ui.md).

Environment: `VRAMD_CONFIG`, `VRAMD_STATE_DIR`, `VRAMD_SOCKET`; for tests
`VRAMD_NO_SYSTEMD=1` (plain processes, no limits), `VRAMD_FAKE_PROBE=file.json`
and, with `VRAMD_NO_SYSTEMD`, `VRAMD_FAKE_USERS=1`.

## License

MIT
