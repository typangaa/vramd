/// The standard one panics when the log cannot be written (a full disk, a
/// journal restarting), which would take a task of the daemon with it.
macro_rules! eprintln {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

pub mod api;
pub mod client;
pub mod config;
pub mod daemon;
pub mod doctor;
pub mod elastic;
pub mod gate;
pub mod helper;
pub mod job_exec;
pub mod model;
pub mod paths;
pub mod policy;
pub mod probe;
pub mod proto;
pub mod runner;
pub mod sched;
pub mod service;
pub mod status;
pub mod store;
pub mod web;
