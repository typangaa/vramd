//! TOML configuration.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::model::{Class, GpuSelect, Request, MAX_CPUS, MAX_MIB};
use crate::policy::{Limits, Quota};
use crate::sched::Headroom;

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
/// should use; `{free_mib}` what it must leave free on its card (Strata).
#[derive(Debug, Clone, Deserialize)]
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
const MAX_SECS: u64 = 100 * 365 * 86_400;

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

/// A TOML table whose entries keep their file order.
#[derive(Debug, Clone)]
struct InOrder<T>(Vec<(String, T)>);

impl<T> Default for InOrder<T> {
    fn default() -> Self {
        InOrder(Vec::new())
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for InOrder<T> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Visit<T>(std::marker::PhantomData<T>);
        impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for Visit<T> {
            type Value = InOrder<T>;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a table")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut all = Vec::new();
                while let Some(entry) = map.next_entry()? {
                    all.push(entry);
                }
                Ok(InOrder(all))
            }
        }
        d.deserialize_map(Visit(std::marker::PhantomData))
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
    gpu_hours: Option<f64>,
    window_days: Option<u32>,
    interactive: Option<bool>,
    share: Option<u32>,
    /// Only in `[limits]` itself.
    group: InOrder<LimitSet>,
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
        if self.gpu_hours.is_some_and(|h| !h.is_finite() || h < 0.0) {
            bail!("{at}: gpu_hours must be 0 or more");
        }
        Ok(())
    }

    fn validate(&self) -> Result<()> {
        self.check("[limits]")?;
        let groups = self.group.0.iter().map(|(n, s)| ("group", n, s));
        let users = self.user.iter().map(|(n, s)| ("user", n, s));
        for (kind, name, set) in groups.chain(users) {
            let at = format!("[limits.{kind}.{name}]");
            if !set.group.0.is_empty() || !set.user.is_empty() {
                bail!("{at}: cannot nest group or user tables");
            }
            set.check(&at)?;
        }
        Ok(())
    }

    pub fn longest_window(&self) -> u32 {
        let groups = self.group.0.iter().map(|(_, s)| s);
        let sets = [self].into_iter().chain(groups).chain(self.user.values());
        let used = sets.filter(|s| s.window_days.is_some() || s.gpu_hours > Some(0.0));
        used.map(|s| s.window_days.unwrap_or(30)).max().unwrap_or(0)
    }

    /// Per key: the user, then the first group in file order that they are
    /// in, then `[limits]` itself.
    pub fn resolve(&self, user: &str, groups: &[String]) -> Limits {
        let group = self.group.0.iter().find(|(name, _)| groups.contains(name));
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
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Daemon {
    /// Where the web interface and metrics listen. Empty disables them.
    pub dashboard: String,
    /// `https://...` of a TLS proxy in front; required unless `dashboard` is on loopback.
    pub public_url: String,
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
}

impl Default for Daemon {
    fn default() -> Self {
        Self {
            dashboard: "127.0.0.1:8787".into(),
            public_url: String::new(),
            grace_s: 30,
            pin_cpus: false,
            history_days: 30,
            max_log: 1024,
            admin_group: String::new(),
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
#[derive(Debug, Clone, Deserialize)]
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

#[derive(Debug, Clone, Deserialize)]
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
    /// Where the real server listens (host:port).
    pub backend: String,
    #[serde(default = "d_health")]
    pub health_path: String,
    /// Keep it loaded whenever nothing else wants the cards.
    #[serde(default)]
    pub resident: bool,
    /// Quiet time after which lower classes may take its cards.
    #[serde(default = "d_idle")]
    pub idle_yield_s: u64,
    /// Longest a request is held before a 503.
    #[serde(default = "d_hold")]
    pub max_hold_s: u64,
    /// Longest to wait for in-flight requests before stopping anyway.
    #[serde(default = "d_drain")]
    pub drain_timeout_s: u64,
    #[serde(default = "d_start")]
    pub start_timeout_s: u64,
    /// Longest to wait for the server's response headers before a 504.
    #[serde(default = "d_response")]
    pub response_timeout_s: u64,
    /// Smallest VRAM it can be shrunk to while it keeps running. With
    /// `resize` and `restore`, makes the server elastic.
    #[serde(default, deserialize_with = "some_size")]
    pub min_vram: Option<u64>,
    pub resize: Option<Hook>,
    pub restore: Option<Hook>,
    pub auth: Option<Auth>,
    pub backend_key_file: Option<std::path::PathBuf>,
}

fn d_health() -> String {
    "/health".into()
}
fn d_idle() -> u64 {
    60
}
fn d_hold() -> u64 {
    300
}
fn d_drain() -> u64 {
    600
}
fn d_start() -> u64 {
    600
}
fn d_response() -> u64 {
    600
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
                if min == 0 || min >= self.vram || self.gpus.len() != 1 {
                    bail!("elastic needs one card and min_vram between 0 and vram");
                }
                resize.check(true).context("resize")?;
                restore.check(false).context("restore")
            }
            _ => bail!("min_vram, resize and restore go together"),
        }
    }

    pub fn class(&self) -> Class {
        Class::Service
    }

    pub fn keyed(&self, system: bool) -> bool {
        self.auth.map_or(system, |a| a == Auth::Key)
    }

    pub fn check_mode(&self, system: bool) -> Result<()> {
        let local = self.listen.starts_with("localhost:")
            || (self.listen.parse::<std::net::SocketAddr>()).is_ok_and(|a| a.ip().is_loopback());
        let bad = match &self.control {
            Control::Command { .. } if system => "system mode needs a systemd control",
            _ if system && !self.keyed(true) && !local => "auth = none needs a loopback listen",
            _ => return Ok(()),
        };
        bail!("service {:?}: {bad}", self.name)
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
        let host = d.dashboard.rsplit_once(':').map_or("", |h| h.0);
        let host = host.trim_matches(['[', ']']);
        let local = host == "localhost"
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|a| a.is_loopback());
        if !d.dashboard.is_empty() && !local && !d.public_url.starts_with("https://") {
            bail!("dashboard {host:?} is not on loopback: set public_url to the https:// address of a TLS proxy");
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
            if !listens.insert(&s.listen) || s.listen == s.backend {
                bail!("service {:?}: listen address clashes", s.name);
            }
            if s.gpus.is_empty() {
                bail!("service {:?}: gpus must not be empty", s.name);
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
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text).with_context(|| path.display().to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| path.display().to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_web_port_leaves_loopback_only_behind_a_proxy() {
        let on = |a: &str, url: &str| {
            Config::parse(&format!("[daemon]\ndashboard='{a}'\npublic_url='{url}'"))
        };
        for ok in ["127.0.0.1:8787", "localhost:1", "[::1]:8787", ""] {
            assert!(on(ok, "").is_ok(), "{ok}");
        }
        assert!(on("0.0.0.0:8787", "").is_err());
        assert!(on("10.0.0.2:8787", "http://x").is_err());
        assert!(on("0.0.0.0:8787", "https://vramd.example").is_ok());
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
            ok.replace("gpus=[0]", "gpus=[0,1]"),
            ok.replace("systemd='x.service'", "command={start=['a'],stop=['b']}"),
        ] {
            assert!(Config::parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn rejects_typos_and_clashes() {
        assert!(Config::parse("[daemon]\ndashbord = \"x\"").is_err());
        let s = "[[service]]\nname='a'\ngpus=[0]\nvram='1G'\nlisten='1:1'\nbackend='1:1'\ncontrol={systemd='x.service'}";
        assert!(Config::parse(s).is_err());
    }
}
