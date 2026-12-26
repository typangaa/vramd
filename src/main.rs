use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use serde_json::Value;

use vramd::config::{parse_array, parse_duration, parse_mib, Config};
use vramd::model::{Class, GpuSelect, Request};
use vramd::policy;
use vramd::proto::{Ask, Edit, Kind};
use vramd::status::{Past, Status, Why};
use vramd::store::DayUsage;
use vramd::{
    api, client,
    daemon::{check_mode, Daemon},
    doctor, helper, job_exec, paths,
};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Control socket.
    #[arg(long, global = true)]
    socket: Option<PathBuf>,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the scheduler.
    Daemon {
        #[arg(long)]
        config: Option<PathBuf>,
        /// Multi-user mode: serve every local user and run each one's
        /// jobs as them through `vramd helper`.
        #[arg(long)]
        system: bool,
    },
    /// Wait for resources, then run a command here.
    Run {
        #[command(flatten)]
        job: JobArgs,
        #[arg(last = true, required = true)]
        cmd: Vec<String>,
    },
    /// Queue a command for the daemon to run.
    Submit {
        #[command(flatten)]
        job: JobArgs,
        /// Queue it again if it is preempted or the machine reboots.
        #[arg(long)]
        requeue: bool,
        /// Wait for jobs: ok:ID (it succeeded) or any:ID (it ended), comma-separated.
        #[arg(long)]
        after: Option<String>,
        /// Run N tasks (0 to N-1) or A-B, with %L to run L at once; see VRAMD_ARRAY_INDEX.
        #[arg(long)]
        array: Option<String>,
        #[arg(last = true, required = true)]
        cmd: Vec<String>,
    },
    /// Keep cards to yourself, while a command runs or until Ctrl-C.
    Hold {
        /// Card indices, e.g. 1 or 0,1.
        #[arg(long, value_delimiter = ',')]
        gpu: Vec<u32>,
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        cpus: Option<u32>,
        #[arg(long)]
        ram: Option<String>,
        /// Longest it may last, e.g. 2h.
        #[arg(long, value_parser = parse_duration)]
        time: Option<u64>,
        #[arg(last = true)]
        cmd: Vec<String>,
    },
    /// What is running and what is waiting.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Stop a job.
    Cancel {
        id: u64,
        /// Cancel every unfinished task of the array that ID leads or is in.
        #[arg(long)]
        array: bool,
    },
    /// Keep a queued job from starting until `unpark`; it keeps its place.
    Park {
        id: u64,
        /// Every queued task of the array that ID leads or is in.
        #[arg(long)]
        array: bool,
    },
    /// Let a parked job start again.
    Unpark {
        id: u64,
        /// Every queued task of the array that ID leads or is in.
        #[arg(long)]
        array: bool,
    },
    /// Change what a queued job asks for; it keeps its place.
    #[command(group = clap::ArgGroup::new("change").required(true).multiple(true))]
    Edit {
        id: u64,
        /// Every queued task of the array that ID leads or is in.
        #[arg(long)]
        array: bool,
        /// VRAM per card; 0 for whole cards.
        #[arg(long, group = "change", value_parser = parse_mib)]
        vram: Option<u64>,
        /// Use exactly these cards.
        #[arg(long, group = "change", value_delimiter = ',', conflicts_with = "gpus")]
        gpu: Vec<u32>,
        /// Use this many cards.
        #[arg(long, group = "change")]
        gpus: Option<u32>,
        #[arg(long, group = "change")]
        cpus: Option<u32>,
        #[arg(long, group = "change", value_parser = parse_mib)]
        ram: Option<u64>,
        /// Longest it may run, e.g. 2h.
        #[arg(long, group = "change", value_parser = parse_duration)]
        time: Option<u64>,
        #[arg(long, group = "change", allow_hyphen_values = true)]
        priority: Option<i32>,
    },
    /// Block until a job has ended; exits with its code (1 if it has none).
    Wait {
        id: u64,
        /// Give up after this long, e.g. 2h (exit 2).
        #[arg(long, value_parser = parse_duration)]
        timeout: Option<u64>,
        /// Wait for every task of the array that ID leads or belongs to.
        #[arg(long)]
        array: bool,
    },
    /// Jobs, newest first, including ended ones.
    History {
        #[arg(long, value_parser = ["queued", "running", "stopping", "done", "failed", "cancelled", "timeout"])]
        state: Option<String>,
        /// Only ids below this one (the next page).
        #[arg(long)]
        before: Option<u64>,
        #[arg(long, default_value_t = 20)]
        limit: u32,
        #[arg(long)]
        json: bool,
    },
    /// Give a card no new work; without a card, list the drained ones.
    Drain {
        /// Index or UUID.
        gpu: Option<String>,
        #[arg(long, default_value = "")]
        reason: String,
        /// Also stop the LLM servers and preemptible jobs on it; names the jobs that stay.
        #[arg(long, requires = "gpu")]
        preempt: bool,
    },
    /// Let a drained card take work again.
    Undrain { gpu: String },
    /// Why a job waits, or how it ended.
    Why { id: u64 },
    /// What users reserved: GPU-hours and CPU-hours (admins see everyone).
    Usage {
        #[arg(long, default_value_t = 30)]
        days: u64,
    },
    /// Manage the daemon.
    #[command(subcommand)]
    Admin(Admin),
    /// Print the output of a submitted job.
    Logs {
        id: u64,
        #[arg(short, long)]
        follow: bool,
    },
    /// Print a one-time link that logs you in to the web interface.
    Web,
    /// Check the configuration file: the system one where the system daemon runs.
    CheckConfig {
        #[arg(long)]
        config: Option<PathBuf>,
        /// Check for multi-user mode; needed with a draft in another place.
        #[arg(long)]
        system: bool,
    },
    /// Explain what is unsafe or broken in this setup (changes nothing).
    Doctor {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long, default_value = "/dev", hide = true)]
        dev: PathBuf,
    },
    /// The root part of system mode (run by vramd-helper.service).
    #[command(hide = true)]
    Helper {
        #[arg(long, default_value = "/proc/driver/nvidia/gpus")]
        gpu_proc: PathBuf,
        #[arg(long, default_value = "/dev")]
        dev: PathBuf,
        /// Services it may start and stop are those named here.
        #[arg(long, default_value = "/etc/vramd/config.toml")]
        config: PathBuf,
        /// Start no job for members of this group (repeatable).
        #[arg(long, value_name = "NAME")]
        refuse_group: Vec<String>,
        /// Let only lease holders open the NVIDIA device nodes.
        #[arg(long)]
        enforce_devices: bool,
        /// A user who may always open them, e.g. a desktop user (repeatable).
        #[arg(long, value_name = "USER", requires = "enforce_devices")]
        always: Vec<String>,
    },
    /// First process of a job; reads it from stdin.
    #[command(hide = true)]
    JobExec,
    /// Manage keys for the LLM gates.
    #[command(subcommand)]
    Key(KeyCmd),
}

#[derive(Subcommand)]
enum KeyCmd {
    /// Make a key and print it once.
    New,
    /// List your keys (an admin: all).
    List,
    /// Remove a key at once.
    Revoke { id: i64 },
}

#[derive(Subcommand)]
enum Admin {
    /// Write a copy of the database; FILE must not exist.
    Backup { file: PathBuf },
    /// Have the daemon read its configuration file again (as SIGHUP does).
    Reload,
}

#[derive(Args)]
struct JobArgs {
    /// VRAM per card, e.g. 8G. Without it the job gets whole cards.
    #[arg(long)]
    vram: Option<String>,
    /// Use exactly these cards.
    #[arg(long, value_delimiter = ',', conflicts_with_all = ["gpus", "no_gpu"])]
    gpu: Vec<u32>,
    /// Use this many cards.
    #[arg(long, conflicts_with = "no_gpu")]
    gpus: Option<u32>,
    /// CPU and RAM only.
    #[arg(long)]
    no_gpu: bool,
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    cpus: Option<u32>,
    /// RAM limit, e.g. 32G.
    #[arg(long)]
    ram: Option<String>,
    #[arg(long, default_value = "batch")]
    class: Class,
    /// Higher goes first within a class; below 0 goes after the others.
    #[arg(long, default_value_t = 0, allow_hyphen_values = true)]
    priority: i32,
    /// Longest it may run, e.g. 2h; stopped with its grace after that.
    #[arg(long, value_parser = parse_duration)]
    time: Option<u64>,
    /// Time to leave between SIGTERM and SIGKILL, e.g. 5m; at most your
    /// `max_grace` (default 10m), never above 1h.
    #[arg(long, value_parser = parse_duration)]
    grace: Option<u64>,
    #[arg(long)]
    name: Option<String>,
    /// May be stopped when a more important request needs the room.
    #[arg(long)]
    preemptible: bool,
}

impl JobArgs {
    fn ask(self, kind: Kind, cmd: Vec<String>, requeue: bool) -> Result<Ask> {
        let gpus = if self.no_gpu {
            GpuSelect::None
        } else if !self.gpu.is_empty() {
            GpuSelect::Pinned(self.gpu)
        } else {
            GpuSelect::Any(self.gpus.unwrap_or(1))
        };
        let name = self.name.unwrap_or_else(|| name_of(&cmd, "job"));
        let vram_mib = self.vram.as_deref().map(size).transpose()?;
        let ram_mib = self.ram.as_deref().map(size).transpose()?;
        Ok(Ask {
            kind,
            name,
            class: self.class,
            priority: self.priority,
            request: Request {
                exclusive: vram_mib.is_none() && gpus != GpuSelect::None,
                gpus,
                vram_mib: vram_mib.unwrap_or(0),
                ram_mib: ram_mib.unwrap_or(0),
                cpus: self.cpus.unwrap_or(0),
            },
            use_defaults: true,
            preemptible: self.preemptible || requeue,
            requeue,
            time_s: self.time,
            grace_s: self.grace,
            after: Vec::new(),
            array: None,
            cmd,
            cwd: String::new(),
            env: Vec::new(),
        })
    }
}

/// A name taken from a command, cut to what the daemon accepts.
fn name_of(cmd: &[String], unnamed: &str) -> String {
    let first = cmd.first().map_or(unnamed, String::as_str);
    let name = first.rsplit('/').next().unwrap_or(first);
    name.chars().filter(|c| !c.is_control()).take(32).collect()
}

/// A size given on the command line. Zero would reserve or limit nothing.
fn size(text: &str) -> Result<u64> {
    let mib = parse_mib(text)?;
    if mib == 0 {
        bail!("size {text:?}: must be above 0 (leave the flag out instead)");
    }
    Ok(mib)
}

fn gib(mib: u64) -> String {
    format!("{:.1}G", mib as f64 / 1024.0)
}

fn print_status(s: &Status) {
    if let Some(e) = &s.error {
        println!("ERROR: {e}");
    }
    for g in &s.gpus {
        println!(
            "gpu{}  {} free of {}  {}%  {}",
            g.index,
            gib(g.free_mib),
            gib(g.total_mib),
            g.util_pct,
            g.name
        );
    }
    for p in &s.outside {
        let who = match (&p.name, p.pid) {
            (Some(name), Some(pid)) => format!("{name} (pid {pid})"),
            _ => "a program of another user".into(),
        };
        let used = gib(p.used_mib);
        println!("WARNING: {who} uses {used} of gpu{} outside vramd", p.gpu);
    }
    println!(
        "ram   {} free of {}   cpus {} reserved of {}",
        gib(s.ram_available_mib),
        gib(s.ram_total_mib),
        s.cpus_reserved,
        s.cpus
    );
    for v in &s.services {
        println!(
            "service {}  {}  cards {:?}  {}/{} MiB  {} in flight, {} waiting  {}",
            v.name, v.state, v.gpus, v.current_mib, v.vram_mib, v.in_flight, v.waiting, v.detail
        );
    }
    for j in &s.jobs {
        println!(
            "{:>4}  {:<8} {:<6} {:<11} {}  cards {:?}  {}  {}",
            j.id, j.state, j.kind, j.class, j.user, j.gpus, j.name, j.detail
        );
    }
}

async fn edit(socket: &Path, id: u64, array: bool, change: Edit) -> Result<()> {
    let path = format!("/v1/jobs/{id}/edit?array={array}");
    let body = serde_json::to_vec(&change)?;
    client::call(socket, "POST", &path, body).await.map(drop)
}

async fn dispatch(cli: Cli) -> Result<i32> {
    let socket = cli.socket.clone().unwrap_or_else(paths::client_socket);
    match cli.command {
        Cmd::Daemon { config, system } => {
            let config = Config::load(&config.unwrap_or_else(paths::config))?;
            let daemon = Daemon::new(config, paths::state_dir(), system)?;
            api::serve(daemon, &cli.socket.unwrap_or_else(paths::socket)).await?;
        }
        Cmd::Run { job, cmd } => {
            return client::lease(&socket, job.ask(Kind::Run, cmd, false)?).await;
        }
        Cmd::Submit {
            job,
            requeue,
            after,
            array,
            cmd,
        } => {
            let mut ask = job.ask(Kind::Submit, cmd, requeue)?;
            ask.after = after
                .map_or(Ok(Vec::new()), |a| policy::parse_after(&a))
                .map_err(anyhow::Error::msg)?;
            ask.array = array.as_deref().map(parse_array).transpose()?;
            ask.cwd = std::env::current_dir()?.display().to_string();
            ask.env = std::env::vars_os()
                .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
                .filter(|(k, _)| job_exec::env_name(k))
                .collect();
            let body = serde_json::to_vec(&ask)?;
            let reply: serde_json::Value = client::json(&socket, "POST", "/v1/jobs", body).await?;
            println!("{}", reply["id"]);
        }
        Cmd::Hold {
            gpu,
            cpus,
            ram,
            time,
            cmd,
        } => {
            if gpu.is_empty() {
                bail!("say which card: --gpu 1");
            }
            let ask = Ask {
                kind: Kind::Hold,
                name: name_of(&cmd, "hold"),
                class: Class::Interactive,
                priority: 0,
                request: Request {
                    gpus: GpuSelect::Pinned(gpu),
                    vram_mib: 0,
                    ram_mib: ram.as_deref().map(size).transpose()?.unwrap_or(0),
                    cpus: cpus.unwrap_or(0),
                    exclusive: true,
                },
                use_defaults: false,
                preemptible: false,
                requeue: false,
                time_s: time,
                grace_s: None,
                after: Vec::new(),
                array: None,
                cmd,
                cwd: String::new(),
                env: Vec::new(),
            };
            return client::lease(&socket, ask).await;
        }
        Cmd::Status { json } => {
            let s: Status = client::json(&socket, "GET", "/v1/status", Vec::new()).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&s)?);
            } else {
                print_status(&s);
            }
        }
        Cmd::Cancel { id, array } => {
            let path = format!("/v1/jobs/{id}?array={array}");
            client::call(&socket, "DELETE", &path, Vec::new()).await?;
        }
        Cmd::Park { id, array } => {
            let parked = Some(true);
            edit(
                &socket,
                id,
                array,
                Edit {
                    parked,
                    ..Edit::default()
                },
            )
            .await?;
        }
        Cmd::Unpark { id, array } => {
            let parked = Some(false);
            edit(
                &socket,
                id,
                array,
                Edit {
                    parked,
                    ..Edit::default()
                },
            )
            .await?;
        }
        Cmd::Edit {
            id,
            array,
            vram,
            gpu,
            gpus,
            cpus,
            ram,
            time,
            priority,
        } => {
            let change = Edit {
                parked: None,
                gpus: match gpu.is_empty() {
                    true => gpus.map(GpuSelect::Any),
                    false => Some(GpuSelect::Pinned(gpu)),
                },
                vram_mib: vram,
                ram_mib: ram,
                cpus,
                time_s: time,
                priority,
            };
            edit(&socket, id, array, change).await?;
        }
        Cmd::Wait { id, timeout, array } => {
            return client::wait(&socket, id, array, timeout).await;
        }
        Cmd::History {
            state,
            before,
            limit,
            json,
        } => {
            let mut path = format!("/v1/history?limit={limit}");
            if let Some(state) = state {
                path += &format!("&state={state}");
            }
            if let Some(before) = before {
                path += &format!("&before={before}");
            }
            let jobs: Vec<Past> = client::json(&socket, "GET", &path, Vec::new()).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&jobs)?);
            } else {
                for Past { job: j, .. } in &jobs {
                    println!(
                        "{:>4}  {:<9} {:<6} {:<11} {}  {}  {}",
                        j.id, j.state, j.kind, j.class, j.user, j.name, j.detail
                    );
                }
            }
        }
        Cmd::Drain { gpu: None, .. } => {
            let list: Value = client::json(&socket, "GET", "/v1/drains", Vec::new()).await?;
            println!("{}", serde_json::to_string_pretty(&list)?);
        }
        Cmd::Drain {
            gpu: Some(gpu),
            reason,
            preempt,
        } => {
            let body = serde_json::to_vec(&(gpu, reason, preempt))?;
            let left: Vec<(u64, String, String)> =
                client::json(&socket, "POST", "/v1/drains", body).await?;
            for (id, user, name) in left {
                println!("job {id} of {user} ({name}) is left to finish");
            }
        }
        Cmd::Undrain { gpu } => {
            client::call(&socket, "DELETE", &format!("/v1/drains/{gpu}"), Vec::new()).await?;
        }
        Cmd::Why { id } => {
            let path = format!("/v1/jobs/{id}/why");
            let w: Why = client::json(&socket, "GET", &path, Vec::new()).await?;
            println!("job {id}: {}, {}", w.state, w.detail);
            if let Some(at) = w.estimated_start_at {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
                let s = at.saturating_sub(now.as_secs());
                println!(
                    "expected to start in {}h {:02}m {:02}s",
                    s / 3600,
                    s / 60 % 60,
                    s % 60
                );
            }
            if let Some(s) = w.score {
                println!(
                    "score {:.2} (fair share {:.2}, waiting {:.2})",
                    s.total, s.fair, s.age
                );
            }
        }
        Cmd::Usage { days } => {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
            let since = now.as_secs().saturating_sub(days.saturating_mul(86_400));
            let path = format!("/v1/usage?since={since}");
            let rows: Vec<DayUsage> = client::json(&socket, "GET", &path, Vec::new()).await?;
            let mut sums = std::collections::BTreeMap::<&str, (u64, u64)>::new();
            for r in &rows {
                let sum = sums.entry(&r.user).or_default();
                *sum = (sum.0 + r.gpu_s, sum.1 + r.cpu_s);
            }
            let hours = |s: u64| s as f64 / 3600.0;
            for (user, (gpu, cpu)) in sums {
                println!(
                    "{user:<16} {:>9.1} GPU-h {:>9.1} CPU-h",
                    hours(gpu),
                    hours(cpu)
                );
            }
        }
        Cmd::Admin(Admin::Backup { file }) => {
            let path = std::env::current_dir()?.join(file);
            let body = serde_json::to_vec(&serde_json::json!({ "path": path }))?;
            client::call(&socket, "POST", "/v1/admin/backup", body).await?;
        }
        Cmd::Admin(Admin::Reload) => {
            client::call(&socket, "POST", "/v1/admin/reload", vec![]).await?;
        }
        Cmd::Web => {
            let v: serde_json::Value =
                client::json(&socket, "POST", "/v1/web/code", Vec::new()).await?;
            eprintln!("Open this link in your browser within 5 minutes; it works once:");
            println!("{}", v["url"].as_str().unwrap_or_default());
        }
        Cmd::Logs { id, follow } => client::logs(&socket, id, follow).await?,
        Cmd::CheckConfig { config, system } => {
            // A file that was named is judged as --system says, unless it is the system's.
            let named = config.or_else(paths::named_config);
            let system = system
                || match &named {
                    Some(path) => path == Path::new(paths::SYSTEM_CONFIG),
                    None => paths::system_mode(),
                };
            let path = named.unwrap_or_else(|| paths::config_for(system));
            let c = Config::load(&path)?;
            check_mode(&c, system).with_context(|| path.display().to_string())?;
            println!("{}: ok, {} service(s)", path.display(), c.services.len());
        }
        Cmd::Doctor { config, dev } => return doctor::run(config, &dev).await,
        Cmd::Helper {
            gpu_proc,
            dev,
            config,
            refuse_group,
            enforce_devices,
            always,
        } => {
            let settings = helper::Settings {
                run_dir: helper::RUN_DIR.into(),
                log_dir: helper::LOG_DIR.into(),
                gpu_proc,
                dev,
                slice: "/sys/fs/cgroup/vramd.slice".into(),
                config,
                enforce: enforce_devices.then_some(always),
            };
            helper::run(settings, &refuse_group).await?;
        }
        Cmd::Key(KeyCmd::New) => {
            let (id, key): (i64, String) =
                client::json(&socket, "POST", "/v1/keys", vec![]).await?;
            eprintln!("vramd: key {id}, shown only this once; `vramd key revoke {id}` removes it");
            println!("{key}");
        }
        Cmd::Key(KeyCmd::List) => {
            let keys: Vec<(i64, u32)> = client::json(&socket, "GET", "/v1/keys", vec![]).await?;
            keys.iter()
                .for_each(|(id, uid)| println!("{id:>4}  uid {uid}"));
        }
        Cmd::Key(KeyCmd::Revoke { id }) => {
            client::call(&socket, "DELETE", &format!("/v1/keys/{id}"), vec![]).await?;
        }
        Cmd::JobExec => {
            let (code, e) = job_exec::run();
            eprintln!("vramd: {e:#}");
            return Ok(code);
        }
    }
    Ok(0)
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if matches!(cli.command, Cmd::Daemon { .. } | Cmd::Helper { .. }) {
        vramd::daemon::own_notify_socket();
    }
    let daemon = matches!(cli.command, Cmd::Daemon { .. });
    let mut runtime = tokio::runtime::Builder::new_multi_thread();
    // `vramd status | head` ends quietly, not with a panic. Servers must get an
    // error instead. A job's disposition is set by the exec in job-exec.
    if !matches!(
        cli.command,
        Cmd::Daemon { .. } | Cmd::Helper { .. } | Cmd::JobExec
    ) {
        // SAFETY: restores the default before anything is written.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
        // The main thread prints; the others write to the daemon's socket, and
        // one that it closed must be an error there, not the end of `run`.
        // SAFETY: a zeroed sigset_t is valid, and it outlives the calls.
        runtime.on_thread_start(|| unsafe {
            let mut pipe = std::mem::zeroed();
            libc::sigaddset(&mut pipe, libc::SIGPIPE);
            libc::pthread_sigmask(libc::SIG_BLOCK, &pipe, std::ptr::null_mut());
        });
    }
    let runtime = runtime.enable_all().build().expect("start the runtime");
    let end = runtime.block_on(dispatch(cli));
    if daemon {
        // A read that hangs must not hold up a restart.
        runtime.shutdown_timeout(std::time::Duration::from_secs(5));
    }
    match end {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(e) => {
            eprintln!("vramd: {e:#}");
            ExitCode::from(2)
        }
    }
}
