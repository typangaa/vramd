//! `vramd job-exec`: the first process of a submitted job. It already runs as the
//! submitting user (systemd changed uid and groups), reads the job from stdin,
//! and becomes it. Nothing about the job is in argv or in unit properties.

use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

/// Also the limit on a whole helper request.
pub const MAX_SPEC: u64 = 1 << 20;

/// What to run. All of it is the user's own data.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    pub argv: Vec<String>,
    pub cwd: String,
    pub env: Vec<(String, String)>,
}

impl Spec {
    pub fn check(&self) -> Result<()> {
        let nul = |s: &str| s.contains('\0');
        if self.argv.first().is_none_or(String::is_empty) || self.argv.iter().any(|a| nul(a)) {
            bail!("bad command");
        }
        if !self.cwd.starts_with('/') || nul(&self.cwd) {
            bail!("cwd must be an absolute path");
        }
        if self.env.iter().any(|(k, v)| !env_name(k) || nul(v)) {
            bail!("bad environment");
        }
        Ok(())
    }
}

/// A name a shell would accept for a variable.
pub fn env_name(k: &str) -> bool {
    !k.is_empty()
        && !k.starts_with(|c: char| c.is_ascii_digit())
        && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Only returns if the job could not be started: the exit code and why.
pub fn run() -> (i32, anyhow::Error) {
    match prepare() {
        Err(e) => (126, e),
        // exec replaces this process; PATH is looked up in the job's own environment.
        Ok(mut command) => (127, anyhow::Error::new(command.exec()).context("exec")),
    }
}

fn prepare() -> Result<Command> {
    // SAFETY: getuid() takes no arguments and cannot fail.
    if unsafe { libc::getuid() } == 0 {
        bail!("job-exec refuses to run as root");
    }
    let mut body = Vec::new();
    std::io::stdin()
        .take(MAX_SPEC + 1)
        .read_to_end(&mut body)
        .context("read job")?;
    if body.len() as u64 > MAX_SPEC {
        bail!("job too large");
    }
    let spec: Spec = serde_json::from_slice(&body).context("parse job")?;
    spec.check()?;
    // With the user's rights, so no one can be led into a directory they may not enter.
    std::env::set_current_dir(&spec.cwd).with_context(|| format!("cwd {:?}", spec.cwd))?;
    let mut command = Command::new(&spec.argv[0]);
    command
        .args(&spec.argv[1..])
        .env_clear()
        .envs(spec.env)
        .stdin(Stdio::null());
    Ok(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_bad_specs() {
        let ok = Spec {
            argv: vec!["a".into(), "$(x) %h".into()],
            cwd: "/tmp".into(),
            env: vec![("A_1".into(), "x\ny".into())],
        };
        ok.check().unwrap();
        let bad: [fn(&mut Spec); 7] = [
            |s| s.argv.clear(),
            |s| s.argv[0].clear(),
            |s| s.argv[1].push('\0'),
            |s| s.cwd = "rel".into(),
            |s| s.env[0].0 = "A=B".into(),
            |s| s.env[0].0 = "1A".into(),
            |s| s.env[0].1.push('\0'),
        ];
        for (i, change) in bad.iter().enumerate() {
            let mut s = ok.clone();
            change(&mut s);
            assert!(s.check().is_err(), "case {i}");
        }
    }
}
