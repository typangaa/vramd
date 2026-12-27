# vramd

A GPU, CPU and RAM scheduler for one Linux machine with NVIDIA cards. It queues
jobs, and it makes a local LLM server get out of the way of renders and
training: the server is shrunk or stopped, its clients' requests are held, and
it comes back afterwards.

- One binary, SQLite inside. Rust, MIT, small (CI caps the non-test code).
- Admission by VRAM, CPU threads and RAM; CPU and RAM limits enforced by cgroup v2.
- An HTTP gate in front of each LLM server: in-flight requests finish first,
  new ones wait while the server is away.
- Single-user or multi-user: per-user limits, quotas, fair share, job arrays,
  dependencies, a web interface to watch it all, and Prometheus metrics (`/metrics`).

Requirements: Linux with systemd and cgroup v2, and `nvidia-smi` for GPUs.
Without a GPU it schedules CPU and RAM only.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/overview-dark.png">
  <img alt="The web interface: what holds each card, the RAM and the CPUs over time, and when they come free" src=".github/overview-light.png">
</picture>

## Documentation

Full documentation: <https://typangaa.github.io/vramd/>.
The web interface, always at <http://127.0.0.1:8787>, serves the same documentation offline at
`http://127.0.0.1:8787/#/docs`. The source pages live in
[`site/src/content/docs/`](site/src/content/docs/overview.md).

## Quick start

2.0 is a release candidate; the latest release is 1.0.0, so build the package
from source until 2.0 is released. That needs a C compiler (`sudo apt install
build-essential`) and Rust 1.82 or later from [rustup.rs](https://rustup.rs); the
one in Ubuntu 24.04 is older. Use one mode on a machine.

**Single-user mode** (`~/.config/vramd/config.toml`):

```sh
cargo install --git https://github.com/typangaa/vramd --locked --root ~/.local
~/.local/bin/vramd daemon    # in a terminal; see below for a service
```

**Multi-user mode** (`/etc/vramd/config.toml`, Debian/Ubuntu):

```sh
git clone https://github.com/typangaa/vramd && cd vramd
cargo build --release --locked
scripts/build-deb.sh
sudo apt install ./target/vramd_*.deb
sudo vramd doctor
```

See [Single-user mode](site/src/content/docs/install-single-user.md) and
[Multi-user mode](site/src/content/docs/install-multi-user.md) for systemd setup
and `admin_group`. A job that does not say what it needs asks for whole cards,
8 GiB of RAM and 4 CPUs; on a small machine lower `[defaults]` or pass `--ram`.

## Common commands

```sh
vramd run --vram 8G -- blender -b scene.blend -a    # wait, then run here
vramd submit --vram 20G --requeue -- python train.py   # prints the job id
vramd hold --gpu 1 -- UnrealEditor                  # keep card 1 while running
vramd status                                        # --json for scripts
vramd why 12                                        # why it waits, or how it ended
vramd logs 12 -f                                    # submitted jobs only
vramd wait 12 --timeout 2h                          # block until it ends; --array
vramd cancel 12                                     # --array cancels all tasks
vramd park 12                                       # keep it from starting; unpark
vramd edit 12 --vram 12G --time 3h                  # change a job that waits
vramd history --state failed                        # --before ID: next page
vramd usage --days 30                               # GPU-hours and CPU-hours
```

## LLM server example

Run the server on `backend`, point clients at `listen`. See
[`examples/vramd.toml`](examples/vramd.toml) for all settings.

```toml
[[service]]
name = "llm"
control = { systemd = "llama-server.service" }
gpus = [0]
vram = "20G"
listen = "127.0.0.1:8090"
backend = "127.0.0.1:8080"
resident = true
```

## Security

Read [SECURITY.md](SECURITY.md) and
[Security model and limits](site/src/content/docs/security-model.md) before
sharing a machine. By default, nothing stops a user from using a GPU outside
vramd in multi-user mode; enable `--enforce-devices` on `vramd-helper` to close
the device nodes to users without a lease. VRAM is reserved and watched, not
hard-limited. Run `vramd doctor` to check an installation.

## Compared with Slurm

vramd is for one machine where Slurm would be too much to run, and where an LLM
server should share the cards. It does not support multiple nodes, MPI,
partitions, QOS, accounting databases, MIG/MPS, or batch scripts; see
[Compared with Slurm](site/src/content/docs/compared-with-slurm.md).

## Development

```sh
scripts/check.sh                                   # what CI checks; --vm adds the VM tests
cargo test                                         # no GPU needed
tests/vm/run.sh                                    # VM: systemd, multi-user, .deb
scripts/line-budget.sh
(cd web && npm ci && npm run build)                # rebuild web/dist
(cd site && npm ci && npm run build && npm test)   # build and test docs site
```

## License

MIT
