//! Where the config, state and socket live. Each can be overridden.

use std::path::PathBuf;

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn home() -> PathBuf {
    env_path("HOME").unwrap_or_else(|| PathBuf::from("/"))
}

pub fn config() -> PathBuf {
    env_path("VRAMD_CONFIG").unwrap_or_else(|| {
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

/// Where the command line looks: the system daemon's socket, which only root
/// can create, goes before the user's own.
pub fn client_socket() -> PathBuf {
    let system = PathBuf::from("/run/vramd/vramd.sock");
    match env_path("VRAMD_SOCKET") {
        None if system.exists() => system,
        _ => socket(),
    }
}

/// Where the daemon listens.
pub fn socket() -> PathBuf {
    env_path("VRAMD_SOCKET").unwrap_or_else(|| {
        env_path("XDG_RUNTIME_DIR")
            .unwrap_or_else(state_dir)
            .join("vramd.sock")
    })
}
