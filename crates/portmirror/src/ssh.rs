//! One authenticated ssh connection, and the commands that run through it.

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use tokio::process::{Child, Command};

/// How long the master may take to end on SIGTERM.
///
/// On a dead network it would wait for the host.
const STOP_TIMEOUT: Duration = Duration::from_secs(1);

/// Why a use of the ssh connection failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("cannot create a directory for the ssh sockets")]
    Directory(#[source] std::io::Error),
    #[error("cannot run ssh")]
    Spawn(#[source] std::io::Error),
    #[error("ssh connection closed: {0}")]
    Closed(ExitStatus),
    #[error("ssh failed: {}", stderr.trim())]
    Command { stderr: String },
}

/// The ssh `ControlMaster` that holds the connection.
pub(crate) struct Master {
    process: Child,
    client: Client,
    #[expect(dead_code, reason = "keeps the directory of the control socket")]
    directory: tempfile::TempDir,
}

impl Master {
    /// Starts connecting to `host`.
    pub(crate) fn start(host: &str) -> Result<Self, Error> {
        let directory = tempfile::Builder::new()
            .prefix("portmirror")
            .tempdir()
            .map_err(Error::Directory)?;
        let client = Client {
            host: host.to_string(),
            directory: directory.path().to_path_buf(),
        };
        // The master keeps the terminal so ssh can prompt for a password or host key.
        // The keepalives end it within 20 seconds of losing the network.
        let process = Command::new("ssh")
            .arg("-M")
            .arg("-S")
            .arg(client.control_socket())
            .args(["-N", "-o", "ControlPersist=no"])
            .args(["-o", "ServerAliveInterval=5", "-o", "ServerAliveCountMax=3"])
            .arg(host)
            .kill_on_drop(true)
            .spawn()
            .map_err(Error::Spawn)?;
        Ok(Self {
            process,
            client,
            directory,
        })
    }

    pub(crate) fn client(&self) -> Client {
        self.client.clone()
    }

    /// Waits for the connection to end, which is always an error.
    pub(crate) async fn wait(&mut self) -> Result<(), Error> {
        let status = self.process.wait().await.map_err(Error::Spawn)?;
        Err(Error::Closed(status))
    }

    /// Ends the connection, unless it already has.
    pub(crate) async fn stop(&mut self) {
        // SIGTERM lets ssh restore the terminal it may be prompting on.
        if let Some(pid) = self.process.id().and_then(|pid| i32::try_from(pid).ok())
            && let Err(err) = kill(Pid::from_raw(pid), Signal::SIGTERM)
        {
            tracing::debug!(%err, "cannot signal ssh");
        }
        if tokio::time::timeout(STOP_TIMEOUT, self.process.wait())
            .await
            .is_err()
            && let Err(err) = self.process.kill().await
        {
            tracing::warn!("cannot stop ssh: {err}");
        }
    }
}

/// Runs ssh commands through the [`Master`]'s connection, without logging in again.
#[derive(Debug, Clone)]
pub(crate) struct Client {
    host: String,
    directory: PathBuf,
}

impl Client {
    /// The host as the user named it.
    pub(crate) fn host(&self) -> &str {
        &self.host
    }

    fn control_socket(&self) -> PathBuf {
        self.directory.join("ctl")
    }

    /// A local socket whose connections the master takes to `port` on the remote host.
    pub(crate) fn forward_socket(&self, port: u16) -> PathBuf {
        self.directory.join(port.to_string())
    }

    /// Runs ssh with `options`, and `remote` on the host, and returns its output.
    ///
    /// It reaches the host only through the master.
    /// It reads no config, where a `ControlMaster` setting would make it log in on its own, and
    /// once the master is gone it fails instead of connecting by itself.
    async fn run(&self, options: &[&str], remote: &[&str]) -> Result<String, Error> {
        let output = Command::new("ssh")
            .args(["-F", "none", "-o", "ProxyCommand=false", "-S"])
            .arg(self.control_socket())
            .args(options)
            .arg(&self.host)
            .args(remote)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await
            .map_err(Error::Spawn)?;
        if !output.status.success() {
            return Err(Error::Command {
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Waits until the master is logged in.
    pub(crate) async fn connected(&self) {
        while self.run(&["-O", "check"], &[]).await.is_err() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// The remote's listening TCP sockets, as `ss` prints them.
    pub(crate) async fn listening_sockets(&self) -> Result<String, Error> {
        self.run(&[], &["ss", "-Htln"]).await
    }

    /// Forwards connections to the port's [`Self::forward_socket`] on to `target` and `port`.
    pub(crate) async fn forward(&self, target: IpAddr, port: u16) -> Result<(), Error> {
        let forward = self.forward_argument(target, port);
        self.run(&["-O", "forward", "-L", &forward], &[]).await?;
        Ok(())
    }

    /// Undoes [`Self::forward`].
    pub(crate) async fn cancel_forward(&self, target: IpAddr, port: u16) {
        let forward = self.forward_argument(target, port);
        if let Err(err) = self.run(&["-O", "cancel", "-L", &forward], &[]).await {
            tracing::debug!(%err, port, "cannot cancel the forward");
        }
        // The master leaves the socket file behind and could not listen on it again.
        remove_socket(&self.forward_socket(port));
    }

    fn forward_argument(&self, target: IpAddr, port: u16) -> String {
        let socket = self.forward_socket(port);
        format!("{}:{}", socket.display(), SocketAddr::new(target, port))
    }
}

fn remove_socket(path: &Path) {
    if let Err(err) = std::fs::remove_file(path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!("cannot remove {}: {err}", path.display());
    }
}
