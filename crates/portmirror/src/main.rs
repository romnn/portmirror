//! Mirrors every TCP port a remote Linux host listens on to the same port on this machine, over
//! one ssh connection.
//!
//! Ports keep their numbers, so `http://app.localhost:8080` here reaches the remote port 8080 with
//! its `Host` header intact, and a remote reverse proxy can still route by hostname.

mod listeners;
mod local;
mod mirror;
mod ssh;

use std::collections::BTreeSet;
use std::num::ParseIntError;
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser as _;
use color_eyre::eyre;
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::fmt::time::ChronoLocal;

// musl's own allocator serializes every allocation and holds on to freed memory.
#[cfg(target_env = "musl")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// Mirror every TCP port a remote Linux host listens on to the same port on this machine.
#[derive(Debug, clap::Parser)]
#[command(version, args_override_self = true)]
struct Options {
    /// Remote ports to skip, such as `5432,6379`.
    #[arg(short = 'x', long, value_name = "PORTS", default_value = "", value_parser = parse_ports)]
    exclude: BTreeSet<u16>,
    /// How often to rescan the remote's listeners.
    #[arg(short, long, default_value = "2s", value_parser = humantime::parse_duration)]
    interval: Duration,
    /// The host to mirror, as `ssh` takes it.
    ssh_host: String,
}

/// Reads a comma-separated list of ports, which may be empty.
fn parse_ports(list: &str) -> Result<BTreeSet<u16>, ParseIntError> {
    list.split(',')
        .map(str::trim)
        .filter(|port| !port.is_empty())
        .map(str::parse)
        .collect()
}

#[tokio::main]
async fn main() -> ExitCode {
    let options = Options::parse();
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_timer(ChronoLocal::new("%H:%M:%S".to_string()))
        .with_level(false)
        .with_target(false)
        .init();
    match run(options).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!("{err:#}");
            ExitCode::FAILURE
        }
    }
}

/// Mirrors the host until a signal asks to stop, or until the ssh connection ends, which is an
/// error.
async fn run(options: Options) -> eyre::Result<()> {
    // Registered before ssh starts, which gets the same Ctrl-C from the terminal.
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut master = ssh::Master::start(&options.ssh_host)?;
    let client = master.client();
    // Whichever ends first drops the mirror, and with it every local listener and ssh client.
    let ended = tokio::select! {
        // A signal wins over the end of ssh that it causes.
        biased;
        _ = interrupt.recv() => Ok(()),
        _ = terminate.recv() => Ok(()),
        ended = master.wait() => ended,
        never = mirror::run(client, &options.exclude, options.interval) => match never {},
    };
    master.stop().await;
    Ok(ended?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use color_eyre::eyre;
    use similar_asserts::assert_eq;

    #[test]
    fn port_lists_may_have_spaces_and_gaps() -> eyre::Result<()> {
        assert_eq!(parse_ports("")?, BTreeSet::new());
        assert_eq!(parse_ports("5432, 6379,")?, BTreeSet::from([5432, 6379]));
        assert!(parse_ports("5432,http").is_err());
        assert!(parse_ports("70000").is_err());
        Ok(())
    }
}
