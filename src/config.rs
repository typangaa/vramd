//! TOML configuration.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use hyper::header::HeaderValue;
use indexmap::IndexMap;
use serde::Deserialize;

use crate::model::{GpuSelect, Request, MAX_CPUS, MAX_MIB};
use crate::policy::{self, Limits, Quota};
use crate::sched::Headroom;
use crate::service::Timeouts;

/// Parse `512M`, `8G`, `1.5G` or a bare MiB number into MiB.
pub fn parse_mib(s: &str) -> Result<u64> {
    let s = s.trim();
    let (number, scale) = match s.chars().last() {
        Some('G' | 'g') => (&s[..s.len() - 1], 1024.0),
        Some('M' | 'm') => (&s[..s.len() - 1], 1.0),
        _ => (s, 1.0),
    };
    let value: f64 = number
        .trim()
        .parse()
        .with_context(|| format!("bad size {s:?}"))?;
    let mib = (value * scale).round();
    if !value.is_finite() || value < 0.0 || mib > MAX_MIB as f64 {
        bail!("bad size {s:?}");
    }
    Ok(mib as u64)
}

fn size<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Mib(u64),
        Text(String),
    }
    match Raw::deserialize(d)? {
        Raw::Mib(n) if n <= MAX_MIB => Ok(n),
        Raw::Mib(n) => Err(serde::de::Error::custom(format!("size {n} is absurd"))),
        Raw::Text(s) => parse_mib(&s).map_err(serde::de::Error::custom),
    }
}

fn some_size<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    size(d).map(Some)
}

/// How to tell a running server to change its VRAM. `{target_mib}` is what it
/// should use on each of its cards; `{free_mib}` what it must leave free on
/// each (Strata), see `elastic::resize`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase", deny_unknown_fields)]
pub enum Hook {
    /// Sent to `backend`; any status but 2xx is a refusal.
    Http {
        path: String,
        #[serde(default = "d_method")]
        method: String,
        #[serde(default)]
        body: String,
    },
    /// Exit 0 on success.
    Command(Vec<String>),
}

fn d_method() -> String {
    "POST".into()
}

/// Replace the placeholders of a hook template.
pub fn fill(template: &str, target_mib: u64, free_mib: u64) -> String {
    template
        .replace("{target_mib}", &target_mib.to_string())
        .replace("{free_mib}", &free_mib.to_string())
}

impl Hook {
    /// The start of the path of an HTTP hook, which clients must not reach.
    pub fn path_prefix(&self) -> Option<String> {
        match self {
            Hook::Http { path, .. } => path.split(['?', '{']).next().map(str::to_string),
            Hook::Command(_) => None,
        }
    }

    /// `sized` for `resize`, which must say how far; `restore` cannot.
    fn check(&self, sized: bool) -> Result<()> {
        let text = match self {
            Hook::Http { path, method, body } => {
                let json = serde_json::from_str::<serde_json::Value>(&fill(body, 1, 1));
                if !path.starts_with('/') || hyper::Method::try_from(method.as_str()).is_err() {
                    bail!("bad method or path {path:?}");
                }
                if !body.is_empty() && json.is_err() {
                    bail!("body is not JSON: {body}");
                }
                format!("{path} {body}")
            }
            Hook::Command(argv) if argv.is_empty() => bail!("empty command"),
            Hook::Command(argv) => argv.join(" "),
        };
        if sized != (text.contains("{target_mib}") || text.contains("{free_mib}")) {
            bail!("resize needs {{target_mib}} or {{free_mib}}, restore takes neither");
        }
        Ok(())
    }
}

/// Longer than any time limit that means something (100 years).
pub(crate) const MAX_SECS: u64 = 100 * 365 * 86_400;

/// Parse `45s`, `90m`, `2h`, `3d` or `D-H` (`1-12`) into seconds.
pub fn parse_duration(s: &str) -> Result<u64> {
    let s = s.trim();
    let bad = || format!("bad duration {s:?}: use e.g. 90m, 2h, 3d or 1-12");
    let number = |n: &str| n.parse::<u64>().ok().with_context(bad);
    let secs = if let Some((days, hours)) = s.split_once('-') {
        let hours = number(hours)?;
        (hours < 24)
            .then_some(hours * 3600)
            .and_then(|h| number(days).ok()?.checked_mul(86_400)?.checked_add(h))
    } else {
        let unit = s.chars().last().with_context(bad)?;
        let scale = match unit {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            _ => bail!(bad()),
        };
        number(&s[..s.len() - 1])?.checked_mul(scale)
    };
    secs.filter(|&n| n > 0 && n <= MAX_SECS).with_context(bad)
}

/// Most unfinished jobs, array tasks included, one user may have.
pub const QUEUE_CAP: usize = 1_000;

pub fn array_tasks(array: Option<(u32, u32, u32)>) -> Option<usize> {
    let (first, last, limit) = array.unwrap_or((0, 0, 1));
    let n = last.checked_sub(first)? as usize + 1;
    (limit > 0 && n <= QUEUE_CAP).then_some(n)
}

/// Parse `N` (indices 0 to N-1) or `A-B`, either with `%L` to run L at once.
pub fn parse_array(s: &str) -> Result<(u32, u32, u32)> {
    let bad = || format!("bad array {s:?}: use N, A-B or %LIMIT after them, e.g. 0-99%4");
    let num = |n: &str| n.parse::<u32>().ok().with_context(bad);
    let (range, limit) = s.split_once('%').map_or((s, None), |(r, l)| (r, Some(l)));
    let (first, last) = match range.split_once('-') {
        Some((a, b)) => (num(a)?, num(b)?),
        None => (0, num(range)?.checked_sub(1).with_context(bad)?),
    };
    let limit = limit.map_or(Ok(u32::MAX), num)?;
    let tasks = array_tasks(Some((first, last, limit))).with_context(bad)?;
    Ok((first, last, limit.min(tasks as u32)))
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(transparent)]
struct Size(#[serde(deserialize_with = "size")] u64);

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(try_from = "String")]
struct Secs(u64);

impl TryFrom<String> for Secs {
    type Error = anyhow::Error;

    fn try_from(s: String) -> Result<Self> {
        parse_duration(&s).map(Secs)
    }
}

/// `[limits]`, and each `[limits.group.X]` and `[limits.user.X]`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LimitSet {
    max_gpus: Option<u32>,
    max_cpus: Option<u32>,
    max_ram: Option<Size>,
    max_running: Option<u32>,
    max_queued: Option<u32>,
    max_time: Option<Secs>,
    default_time: Option<Secs>,
    max_hold: Option<Secs>,
    max_grace: Option<Secs>,
    gpu_hours: Option<f64>,
    window_days: Option<u32>,
    interactive: Option<bool>,
    share: Option<u32>,
    /// Only in `[limits]` itself.
    /// In file order.
    group: IndexMap<String, LimitSet>,
    user: BTreeMap<String, LimitSet>,
}

impl LimitSet {
    fn check(&self, at: &str) -> Result<()> {
        let zero = [
            ("max_cpus", self.max_cpus == Some(0)),
            ("max_ram", self.max_ram.is_some_and(|r| r.0 == 0)),
            ("max_running", self.max_running == Some(0)),
            ("max_queued", self.max_queued == Some(0)),
            ("window_days", self.window_days == Some(0)),
            ("share", self.share == Some(0)),
        ];
        if let Some((key, _)) = zero.iter().find(|(_, zero)| *zero) {
            bail!("{at}: {key} must be above 0");
        }
        if self.max_grace.is_some_and(|t| t.0 > policy::MAX_GRACE_S) {
            bail!("{at}: max_grace must be at most 1h");
        }
        if self.gpu_hours.is_some_and(|h| !h.is_finite() || h < 0.0) {
            bail!("{at}: gpu_hours must be 0 or more");
        }
        Ok(())
    }

    fn validate(&self) -> Result<()> {
        self.check("[limits]")?;
        let groups = self.group.iter().map(|(n, s)| ("group", n, s));
        let users = self.user.iter().map(|(n, s)| ("user", n, s));
        for (kind, name, set) in groups.chain(users) {
            let at = format!("[limits.{kind}.{name}]");
            if !set.group.is_empty() || !set.user.is_empty() {
                bail!("{at}: cannot nest group or user tables");
            }
            set.check(&at)?;
        }
        Ok(())
    }

    pub fn longest_window(&self) -> u32 {
        let sets = [self]
            .into_iter()
            .chain(self.group.values())
            .chain(self.user.values());
        let used = sets.filter(|s| s.window_days.is_some() || s.gpu_hours > Some(0.0));
        used.map(|s| s.window_days.unwrap_or(30)).max().unwrap_or(0)
    }

    /// Per key: the user, then the first group in file order that they are
    /// in, then `[limits]` itself.
    pub fn resolve(&self, user: &str, groups: &[String]) -> Limits {
        let group = self.group.iter().find(|(name, _)| groups.contains(name));
        let sets = [self.user.get(user), group.map(|(_, s)| s), Some(self)];
        macro_rules! key {
            ($field:ident) => {
                sets.iter().flatten().find_map(|s| s.$field)
            };
        }
        let unset = Limits::default();
        Limits {
            quota: Quota {
                max_gpus: key!(max_gpus),
                max_cpus: key!(max_cpus),
                max_ram_mib: key!(max_ram).map(|r| r.0),
                max_running: key!(max_running),
            },
            max_queued: key!(max_queued),
            max_time_s: key!(max_time).map(|t| t.0),
            default_time_s: key!(default_time).map(|t| t.0),
            max_hold_s: key!(max_hold).map(|t| t.0),
            max_grace_s: key!(max_grace).map(|t| t.0),
            gpu_hours: key!(gpu_hours).unwrap_or(unset.gpu_hours),
            window_days: key!(window_days).unwrap_or(unset.window_days),
            interactive: key!(interactive).unwrap_or(unset.interactive),
            share: key!(share).unwrap_or(unset.share),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub limits: LimitSet,
    pub daemon: Daemon,
    pub headroom: HeadroomConfig,
    pub defaults: Defaults,
    #[serde(rename = "service")]
    pub services: Vec<Service>,
    /// The file it was read from.
    #[serde(skip)]
    pub path: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Daemon {
    /// Where the web interface and metrics listen: on loopback, for they have no
    /// login. Empty disables them.
    pub dashboard: String,
    /// Show jobs, users and programs in the web interface; else only totals.
    pub web_names: bool,
    /// Time a job gets between SIGTERM and SIGKILL.
    pub grace_s: u64,
    /// Give each job its own CPU cores.
    pub pin_cpus: bool,
    /// Days that ended jobs and their logs are kept; 0 keeps them for ever.
    pub history_days: u64,
    /// A submitted job whose log grows larger is stopped; 0 means no limit.
    #[serde(deserialize_with = "size")]
    pub max_log: u64,
    /// System mode: members of this group are admins, as root is.
    pub admin_group: String,
    /// Its id, set by the daemon.
    #[serde(skip)]
    pub admin_gid: Option<u32>,
}

impl Default for Daemon {
    fn default() -> Self {
        Self {
            dashboard: "127.0.0.1:8787".into(),
            web_names: true,
            grace_s: 30,
            pin_cpus: false,
            history_days: 30,
            max_log: 1024,
            admin_group: String::new(),
            admin_gid: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HeadroomConfig {
    #[serde(deserialize_with = "size")]
    pub vram: u64,
    #[serde(deserialize_with = "size")]
    pub ram: u64,
    pub cpus: u32,
    /// Use a card may have and still be handed out whole.
    #[serde(deserialize_with = "size")]
    pub idle: u64,
}

impl Default for HeadroomConfig {
    fn default() -> Self {
        Self {
            vram: 512,
            ram: 4096,
            cpus: 2,
            idle: 2048,
        }
    }
}

impl HeadroomConfig {
    pub fn headroom(&self) -> Headroom {
        Headroom {
            idle_mib: self.idle,
            vram_mib: self.vram,
            ram_mib: self.ram,
            cpus: self.cpus,
        }
    }
}

/// Used when a command line does not say.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Defaults {
    #[serde(deserialize_with = "size")]
    pub ram: u64,
    pub cpus: u32,
}

impl Default for Defaults {
    fn default() -> Self {
        Self { ram: 8192, cpus: 4 }
    }
}

/// `{ systemd = "x.service", user = "alice" }` or `{ command = { start, stop } }`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Control {
    Systemd {
        systemd: String,
        user: Option<String>,
    },
    Command {
        command: Cmds,
    },
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cmds {
    pub start: Vec<String>,
    pub stop: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Auth {
    None,
    Key,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Service {
    pub name: String,
    pub control: Control,
    pub gpus: Vec<u32>,
    #[serde(deserialize_with = "size")]
    pub vram: u64,
    #[serde(deserialize_with = "size", default)]
    pub ram: u64,
    #[serde(default)]
    pub cpus: u32,
    /// Where clients connect.
    pub listen: String,
    /// Where clients on other machines connect, always with a key.
    pub remote_listen: Option<String>,
    /// Where the real server listens (host:port).
    pub backend: String,
    #[serde(default = "d_health")]
    pub health_path: String,
    /// Keep it loaded whenever nothing else wants the cards.
    #[serde(default)]
    pub resident: bool,
    /// Quiet time after which a batch job may stop it. Shrinking it, or a
    /// more important job, only waits for the requests in flight.
    #[serde(default = "secs::<60>")]
    pub idle_yield_s: u64,
    /// Longest a request is held before a 503.
    #[serde(default = "secs::<300>")]
    pub max_hold_s: u64,
    /// Longest to wait for in-flight requests before stopping anyway.
    #[serde(default = "secs::<600>")]
    pub drain_timeout_s: u64,
    #[serde(default = "secs::<600>")]
    pub start_timeout_s: u64,
    /// Longest to wait for the server's response headers before a 504.
    #[serde(default = "secs::<600>")]
    pub response_timeout_s: u64,
    /// Smallest VRAM, per card, it can be shrunk to while it keeps running. With
    /// `resize` and `restore`, makes the server elastic.
    #[serde(default, deserialize_with = "some_size")]
    pub min_vram: Option<u64>,
    pub resize: Option<Hook>,
    pub restore: Option<Hook>,
    /// Routes, with all below them, that no client may call.
    #[serde(default)]
    pub block_paths: Vec<String>,
    pub auth: Option<Auth>,
    pub backend_key_file: Option<PathBuf>,
    /// The `Authorization` header made from that file, see [`Service::load_key`].
    #[serde(skip)]
    pub backend_key: Option<HeaderValue>,
}

fn d_health() -> String {
    "/health".into()
}
fn secs<const N: u64>() -> u64 {
    N
}

impl Service {
    pub fn request(&self) -> Request {
        Request {
            gpus: GpuSelect::Pinned(self.gpus.clone()),
            vram_mib: self.vram,
            ram_mib: self.ram,
            cpus: self.cpus,
            exclusive: false,
        }
    }

    fn check_elastic(&self) -> Result<()> {
        match (self.min_vram, &self.resize, &self.restore) {
            (None, None, None) => Ok(()),
            (Some(min), Some(resize), Some(restore)) => {
                if let Control::Command { .. } = self.control {
                    bail!("min_vram needs systemd control: the size of a command-controlled server cannot be measured");
                }
                if min == 0 || min >= self.vram {
                    bail!("min_vram must be between 0 and vram");
                }
                resize.check(true).context("resize")?;
                restore.check(false).context("restore")
            }
            _ => bail!("min_vram, resize and restore go together"),
        }
    }

    /// For the daemon only: nothing else needs the key.
    pub fn load_key(&mut self) -> Result<()> {
        if let Some(file) = &self.backend_key_file {
            let at = || format!("backend_key_file {}", file.display());
            let key = std::fs::read_to_string(file).with_context(at)?;
            let mut value: HeaderValue =
                format!("Bearer {}", key.trim()).parse().with_context(at)?;
            // Not shown by `Debug`.
            value.set_sensitive(true);
            self.backend_key = Some(value);
        }
        Ok(())
    }

    pub fn keyed(&self, system: bool) -> bool {
        self.auth.map_or(system, |a| a == Auth::Key)
    }

    /// Whether other machines get in without a key.
    pub fn open_to_all(&self, system: bool) -> bool {
        let local = self.listen.starts_with("localhost:")
            || (self.listen.parse::<std::net::SocketAddr>()).is_ok_and(|a| a.ip().is_loopback());
        !self.keyed(system) && !local
    }

    pub fn check_mode(&self, system: bool) -> Result<()> {
        let bad = match &self.control {
            Control::Command { .. } if system => "system mode needs a systemd control",
            Control::Systemd { user: Some(_), .. } if !system => "user needs system mode",
            _ if system && self.open_to_all(true) => "auth = none needs a loopback listen",
            _ => return Ok(()),
        };
        bail!("service {:?}: {bad}", self.name)
    }

    pub fn timeouts(&self) -> Timeouts {
        Timeouts {
            max_hold: Duration::from_secs(self.max_hold_s),
            response: Duration::from_secs(self.response_timeout_s),
        }
    }

    /// The settings in which `new` differs and that cannot change live.
    fn fixed(&self, new: &Service) -> Vec<&'static str> {
        macro_rules! differ {
            ($($field:ident)*) => {{
                // Names every setting, so that a new one has to be put somewhere.
                let Service {
                    $($field,)*
                    idle_yield_s: _,
                    max_hold_s: _,
                    drain_timeout_s: _,
                    start_timeout_s: _,
                    response_timeout_s: _,
                } = self;
                [$((stringify!($field), *$field != new.$field)),*]
            }};
        }
        let all = differ!(name control gpus vram ram cpus listen remote_listen backend health_path resident
            min_vram resize restore block_paths auth backend_key_file backend_key);
        all.iter().filter(|(_, d)| *d).map(|(n, _)| *n).collect()
    }
}

impl Config {
    pub fn parse(text: &str) -> Result<Self> {
        let config: Config = toml::from_str(text).context("invalid config")?;
        if config.defaults.ram == 0 || config.defaults.cpus == 0 {
            bail!("[defaults] ram and cpus must be above 0");
        }
        config.limits.validate()?;
        let (kept, window) = (config.daemon.history_days, config.limits.longest_window());
        if kept > 0 && kept <= window.into() {
            bail!("history_days must exceed every window_days ({window}) that a quota uses");
        }
        let d = &config.daemon;
        if d.grace_s > policy::MAX_GRACE_S {
            bail!("[daemon] grace_s must be at most 3600");
        }
        let host = d.dashboard.rsplit_once(':').map_or("", |h| h.0);
        let host = host.trim_matches(['[', ']']);
        let local = host == "localhost"
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|a| a.is_loopback());
        if !d.dashboard.is_empty() && !local {
            bail!("dashboard {host:?} is not on loopback, and the web interface has no login");
        }
        let mut names = std::collections::BTreeSet::new();
        let mut listens = std::collections::BTreeSet::new();
        for s in &config.services {
            let ok = !s.name.is_empty()
                && s.name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c));
            if !ok {
                bail!("service name {:?}: use letters, digits, - and _", s.name);
            }
            if !names.insert(&s.name) {
                bail!("duplicate service {:?}", s.name);
            }
            for listen in std::iter::once(&s.listen).chain(&s.remote_listen) {
                if !listens.insert(listen) || *listen == s.backend {
                    bail!("service {:?}: listen address clashes", s.name);
                }
            }
            // The gate compares them with paths in this form, and refuses others.
            let hooks = [&s.resize, &s.restore].into_iter().flatten();
            let mut reserved = (hooks.filter_map(Hook::path_prefix)).chain(s.block_paths.clone());
            if let Some(p) = reserved.find(|p| crate::gate::canonical(p).is_none()) {
                bail!("service {:?}: no request can match the path {p:?}", s.name);
            }
            let cards: std::collections::BTreeSet<_> = s.gpus.iter().collect();
            if cards.is_empty() || cards.len() < s.gpus.len() {
                bail!("service {:?}: gpus must name cards, each once", s.name);
            }
            if s.vram == 0 || s.cpus > MAX_CPUS {
                bail!("service {:?}: bad vram or cpus", s.name);
            }
            s.check_elastic()
                .with_context(|| format!("service {:?}", s.name))?;
            if let Control::Command { command: c } = &s.control {
                if c.start.is_empty() || c.stop.is_empty() {
                    bail!("service {:?}: start and stop must not be empty", s.name);
                }
            }
        }
        Ok(config)
    }

    /// A missing file is an empty config: jobs only, no services.
    pub fn load(path: &Path) -> Result<Self> {
        let missing = std::io::ErrorKind::NotFound;
        match Self::read(path) {
            Err(e) if (e.downcast_ref::<std::io::Error>()).is_some_and(|e| e.kind() == missing) => {
                Ok(Self {
                    path: path.into(),
                    ..Self::default()
                })
            }
            read => read,
        }
    }

    /// Here a missing file is an error.
    pub fn read(path: &Path) -> Result<Self> {
        let at = || path.display().to_string();
        let text = std::fs::read_to_string(path).with_context(at)?;
        let config = Self::parse(&text).with_context(at)?;
        Ok(Self {
            path: path.into(),
            ..config
        })
    }

    /// What `new` changes that a running daemon cannot.
    pub fn needs_restart(&self, new: &Config) -> Vec<String> {
        let mut out = Vec::new();
        if self.daemon.dashboard != new.daemon.dashboard {
            out.push("[daemon] dashboard".into());
        }
        // 0 is no limit, so the highest.
        let limit = |c: &Config| c.daemon.max_log.wrapping_sub(1);
        if limit(new) < limit(self) {
            out.push("[daemon] max_log to a lower one (it would stop running jobs)".into());
        }
        let find = |c: &Config, name: &str| c.services.iter().position(|s| s.name == name);
        for s in &self.services {
            match find(new, &s.name) {
                None => out.push(format!("service {:?} (removed)", s.name)),
                Some(i) => {
                    let fixed = s.fixed(&new.services[i]).into_iter();
                    out.extend(fixed.map(|f| format!("service {:?} {f}", s.name)));
                }
            }
        }
        let added = new
            .services
            .iter()
            .filter(|s| find(self, &s.name).is_none());
        out.extend(added.map(|s| format!("service {:?} (added)", s.name)));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_web_port_stays_on_loopback() {
        let on = |a: &str| Config::parse(&format!("[daemon]\ndashboard='{a}'"));
        for ok in ["127.0.0.1:8787", "localhost:1", "[::1]:8787", ""] {
            assert!(on(ok).is_ok(), "{ok}");
        }
        assert!(on("0.0.0.0:8787").is_err() && on("10.0.0.2:8787").is_err());
    }

    #[test]
    fn what_would_silently_do_something_else_is_refused() {
        let ok = "[[service]]\nname='a'\ngpus=[0]\nvram='1G'\nlisten='127.0.0.1:1'\n\
                  backend='127.0.0.1:2'\nblock_paths=['/V1/load']\n\
                  control={command={start=['a'],stop=['b']}}";
        Config::parse(ok).unwrap();
        for (from, to) in [
            ("[0]", "[0, 0]"),
            ("[0]", "[]"),
            ("/V1/load", "v1/load"),
            ("/V1/load", "/v1//load"),
            ("/V1/load", "/v1/lo%ad"),
            ("stop=", "restart=['c'],stop="),
        ] {
            assert!(Config::parse(&ok.replace(from, to)).is_err(), "{to}");
        }
        assert!(Config::parse("[daemon]\ngrace_s=3600").is_ok());
        assert!(Config::parse("[daemon]\ngrace_s=3601").is_err());
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_mib("8G").unwrap(), 8192);
        assert_eq!(parse_mib("1.5g").unwrap(), 1536);
        assert_eq!(parse_mib("512").unwrap(), 512);
        assert!(parse_mib("-1G").is_err());
        assert!(parse_mib("lots").is_err());
    }

    #[test]
    fn durations() {
        for (text, secs) in [("45s", 45), ("90m", 5400), ("2h", 7200), ("3d", 259_200)] {
            assert_eq!(parse_duration(text).unwrap(), secs);
        }
        assert_eq!(parse_duration("1-12").unwrap(), 129_600);
        for bad in ["", "90", "0m", "-1h", "1-24", "1.5h", "2w", "h", "é"] {
            assert!(parse_duration(bad).is_err(), "{bad}");
        }
        assert!(parse_duration("18446744073709551615d").is_err());
        assert!(parse_duration("18446744073709551615-1").is_err());
    }

    #[test]
    fn limits_resolve_per_key_with_groups_in_file_order() {
        let c = Config::parse(
            "[limits]\nmax_gpus = 1\nmax_ram = '128G'\nmax_time = '3d'\n\
             [limits.group.zeta]\nmax_gpus = 2\ninteractive = false\n\
             [limits.group.alpha]\nmax_gpus = 3\nshare = 9\n\
             [limits.user.alice]\nshare = 2",
        )
        .unwrap();
        let groups = ["alpha".to_string(), "zeta".to_string()];
        let l = c.limits.resolve("alice", &groups);
        assert_eq!(
            (l.quota.max_gpus, l.share, l.interactive),
            (Some(2), 2, false)
        );
        assert_eq!(l.quota.max_ram_mib, Some(128 * 1024));
        assert_eq!(l.max_time_s, Some(259_200));
        assert_eq!(c.limits.resolve("bob", &[]).quota.max_gpus, Some(1));
        let none = Config::default().limits.resolve("bob", &groups);
        assert_eq!(none, Limits::default());
    }

    #[test]
    fn bad_limits_are_refused() {
        for bad in [
            "[limits]\nmax_gpu = 1",
            "[limits]\nshare = 0",
            "[limits]\nmax_time = '4'",
            "[limits]\ngpu_hours = -1.0",
            "[limits.user.a]\nmax_running = 0",
            "[limits.user.a.user.b]\nshare = 1",
            "[limits]\ngpu_hours = 5\n[daemon]\nhistory_days = 30",
            "[limits.user.a]\nwindow_days = 60\n[daemon]\nhistory_days = 60",
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn arrays_are_parsed_and_bounded() {
        assert_eq!(parse_array("10").unwrap(), (0, 9, 10));
        assert_eq!(parse_array("0-99%4").unwrap(), (0, 99, 4));
        assert_eq!(parse_array("5-5%9").unwrap(), (5, 5, 1));
        for bad in ["5-2", "%0", "0", "", "1-2%", "2000", "0-1000", "a"] {
            assert!(parse_array(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn history_must_outlast_the_quota_window() {
        let ok = "[limits]\ngpu_hours = 5\n[daemon]\nhistory_days = 31";
        assert_eq!(Config::parse(ok).unwrap().limits.longest_window(), 30);
        assert!(Config::parse("[daemon]\nhistory_days = 30").is_ok());
        assert!(Config::parse("[limits]\ngpu_hours = 5\n[daemon]\nhistory_days = 0").is_ok());
    }

    #[test]
    fn example_config_parses() {
        let text = include_str!("../examples/vramd.toml");
        assert_eq!(Config::parse(text).unwrap().services.len(), 1);
        // Also with every optional setting, written `#key`, turned on.
        let on = text.lines().map(|l| match l.strip_prefix('#') {
            Some(rest) if !rest.starts_with(' ') => rest,
            _ => l,
        });
        let c = Config::parse(&on.collect::<Vec<_>>().join("\n")).unwrap();
        assert!(c.services[0].resize.is_some() && c.services[0].auth.is_some());
    }

    #[test]
    fn system_mode_checks_the_gate_and_control() {
        let svc = |extra: &str, control: &str| {
            let t = format!("[[service]]\nname='a'\ngpus=[0]\nvram='1G'\nbackend='1:2'\n{extra}\ncontrol={control}");
            Config::parse(&t).unwrap().services.remove(0)
        };
        let unit = "{systemd='x.service'}";
        assert!(svc("listen='127.0.0.1:1'", unit).check_mode(true).is_ok());
        assert!(svc("listen='0.0.0.0:1'", unit).check_mode(true).is_ok());
        assert!(svc("listen='0.0.0.0:1'\nauth='none'", unit)
            .check_mode(true)
            .is_err());
        assert!(svc("listen='0.0.0.0:1'\nauth='none'", unit)
            .check_mode(false)
            .is_ok());
        assert!(svc("listen='127.0.0.1:1'\nauth='none'", unit)
            .check_mode(true)
            .is_ok());
        // The remote one has keys, whatever `auth` says.
        let both = "listen='127.0.0.1:1'\nauth='none'\nremote_listen='0.0.0.0:3'";
        assert!(svc(both, unit).check_mode(true).is_ok());
        for clash in ["127.0.0.1:1", "1:2"] {
            let text = format!(
                "[[service]]\nname='a'\ngpus=[0]\nvram='1G'\nbackend='1:2'\ncontrol={unit}\n{both}"
            );
            assert!(Config::parse(&text.replace("0.0.0.0:3", clash)).is_err());
        }
        assert!(svc("listen='1:1'", unit).keyed(true));
        assert!(!svc("listen='1:1'", unit).keyed(false));
        let user = "{systemd='x.service', user='alice'}";
        assert!(svc("listen='1:1'", user).check_mode(true).is_ok());
        let typo = "[[service]]\nname='a'\ngpus=[0]\nvram='1G'\nlisten='1:1'\nbackend='1:2'\ncontrol={systemd='x', usr='a'}";
        assert!(Config::parse(typo).is_err());
        let cmd = "{command={start=['a'],stop=['b']}}";
        assert!(svc("listen='1:1'", cmd).check_mode(true).is_err());
        assert!(svc("listen='1:1'", cmd).check_mode(false).is_ok());
    }

    #[test]
    fn elastic_services_are_checked() {
        let base = "[[service]]\nname='a'\ngpus=[0]\nvram='20G'\nlisten='1:1'\nbackend='1:2'\n\
                    control={systemd='x.service'}\n";
        let resize = "resize={http={path='/v1/vram',body='{\"reserve_mib\":{free_mib}}'}}\n";
        let restore = "restore={command=['reset']}\n";
        let ok = format!("{base}min_vram='7G'\n{resize}{restore}");
        assert_eq!(Config::parse(&ok).unwrap().services[0].min_vram, Some(7168));
        assert!(Config::parse(&ok.replace("gpus=[0]", "gpus=[0,1]")).is_ok());
        assert!(Config::parse(base).unwrap().services[0].resize.is_none());
        for bad in [
            format!("{base}min_vram='7G'\n{resize}"),
            format!("{base}{resize}{restore}"),
            format!("{base}min_vram='20G'\n{resize}{restore}"),
            format!("{base}min_vram='7G'\nresize={{command=['x']}}\n{restore}"),
            // A typo in a hook.
            format!("{base}min_vram='7G'\nresize={{http={{path='/v',methd='PUT',body='{{free_mib}}'}}}}\n{restore}"),
            format!("{base}min_vram='7G'\n{resize}restore={{command=['{{free_mib}}']}}\n"),
            ok.replace("/v1/vram", "v1/vram"),
            ok.replace("{free_mib}}", "{free_mib}"),
            ok.replace("systemd='x.service'", "command={start=['a'],stop=['b']}"),
        ] {
            assert!(Config::parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn what_only_a_restart_changes_is_named() {
        let base =
            "[daemon]\ndashboard='127.0.0.1:1'\nmax_log='1G'\n[[service]]\nname='a'\ngpus=[0]\n\
                    vram='8G'\nlisten='1:1'\nbackend='1:2'\ncontrol={systemd='x'}\n";
        let old = Config::parse(base).unwrap();
        let named = |from: &str, to: &str| {
            assert!(base.contains(from), "{from}");
            old.needs_restart(&Config::parse(&base.replace(from, to)).unwrap())
        };
        for (from, to, name) in [
            ("127.0.0.1:1", "127.0.0.1:2", "[daemon] dashboard"),
            ("gpus=[0]", "gpus=[1]", "service \"a\" gpus"),
            ("8G", "9G", "service \"a\" vram"),
            ("1:1'\nb", "1:3'\nb", "service \"a\" listen"),
            ("1:2", "1:3", "service \"a\" backend"),
            (
                "gpus",
                "remote_listen='1:4'\ngpus",
                "service \"a\" remote_listen",
            ),
            ("'x'", "'y'", "service \"a\" control"),
            ("gpus", "auth='key'\ngpus", "service \"a\" auth"),
        ] {
            assert_eq!(named(from, to), [name]);
        }
        // Under another name it is another service.
        assert_eq!(
            named("name='a'", "name='b'"),
            ["service \"a\" (removed)", "service \"b\" (added)"]
        );
        // A lower log limit would stop jobs that run.
        assert!(named("1G", "1M")[0].starts_with("[daemon] max_log"));
        let live = "idle_yield_s=1\nmax_hold_s=1\ndrain_timeout_s=1\nstart_timeout_s=1\n\
                    response_timeout_s=1\ngpus";
        let other = "grace_s=1\npin_cpus=true\nhistory_days=9\nmax_log";
        for (from, to) in [
            ("1G", "2G"),
            ("1G", "0"),
            ("gpus", live),
            ("max_log", other),
        ] {
            assert!(named(from, to).is_empty(), "{to}");
        }
        let unlimited = Config::parse(&base.replace("1G", "0")).unwrap();
        assert_eq!(unlimited.needs_restart(&old).len(), 1);
    }

    #[test]
    fn a_missing_file_is_empty_at_startup_but_an_error_later() {
        let path = Path::new("/nonexistent/vramd.toml");
        assert_eq!(Config::load(path).unwrap().path, path);
        assert!(Config::read(path).is_err());
    }

    #[test]
    fn rejects_typos_and_clashes() {
        assert!(Config::parse("[daemon]\ndashbord = \"x\"").is_err());
        let s = "[[service]]\nname='a'\ngpus=[0]\nvram='1G'\nlisten='1:1'\nbackend='1:1'\ncontrol={systemd='x.service'}";
        assert!(Config::parse(s).is_err());
    }
}
