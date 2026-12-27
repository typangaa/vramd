use std::path::{Path, PathBuf};

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn home() -> PathBuf {
    env_path("HOME").unwrap_or_else(|| PathBuf::from("/"))
}

pub const SYSTEM_CONFIG: &str = "/etc/vramd/config.toml";

pub fn named_config() -> Option<PathBuf> {
    env_path("VRAMD_CONFIG")
}

pub fn system_mode() -> bool {
    [
        "/run/vramd-helper",
        "/run/vramd/vramd.sock",
        "/etc/systemd/system/multi-user.target.wants/vramd-helper.service",
    ]
    .iter()
    .any(|p| Path::new(p).exists())
}

pub fn config_for(system: bool) -> PathBuf {
    match system {
        true => SYSTEM_CONFIG.into(),
        false => config(),
    }
}

pub fn config() -> PathBuf {
    named_config().unwrap_or_else(|| {
        env_path("XDG_CONFIG_HOME")
            .unwrap_or_else(|| home().join(".config"))
            .join("vramd/config.toml")
    })
}

pub fn state_dir() -> PathBuf {
    env_path("VRAMD_STATE_DIR").unwrap_or_else(|| {
        env_path("XDG_STATE_HOME")
            .unwrap_or_else(|| home().join(".local/state"))
            .join("vramd")
    })
}

pub fn client_socket() -> PathBuf {
    let system = PathBuf::from("/run/vramd/vramd.sock");
    match env_path("VRAMD_SOCKET") {
        None if system.exists() => system,
        _ => socket(),
    }
}

pub fn socket() -> PathBuf {
    env_path("VRAMD_SOCKET").unwrap_or_else(|| {
        env_path("XDG_RUNTIME_DIR")
            .unwrap_or_else(state_dir)
            .join("vramd.sock")
    })
}
