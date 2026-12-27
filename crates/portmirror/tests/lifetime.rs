//! When `portmirror` ends, run against an `ssh` stand-in whose scans hang, as they do on a dead
//! network.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use color_eyre::eyre::{self, OptionExt as _};
use tokio::process::{Child, Command};

/// Longer than `portmirror` may take to end, and shorter than a hanging scan.
const DEADLINE: Duration = Duration::from_secs(10);

struct FakeSsh {
    directory: tempfile::TempDir,
}

impl FakeSsh {
    /// Writes an `ssh` whose master runs the given shell command.
    fn new(master: &str) -> eyre::Result<Self> {
        let directory = tempfile::tempdir()?;
        let script = indoc::formatdoc! {r#"
            #!/bin/sh
            cd "$(dirname "$0")"
            case " $* " in
            *" -M "*) {master} ;;
            *" -O check "*) exit 0 ;;
            *) touch scanning; exec sleep 30 ;;
            esac
        "#};
        let path = directory.path().join("ssh");
        std::fs::write(&path, script)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        Ok(Self { directory })
    }

    fn file(&self, name: &str) -> PathBuf {
        self.directory.path().join(name)
    }

    /// Starts `portmirror` with this `ssh`, and waits until its first scan hangs.
    async fn scanning_portmirror(&self) -> eyre::Result<Child> {
        let path = std::env::var_os("PATH").ok_or_eyre("PATH is not set")?;
        let path = std::iter::once(self.directory.path().to_path_buf())
            .chain(std::env::split_paths(&path))
            .collect::<Vec<_>>();
        let portmirror = Command::new(env!("CARGO_BIN_EXE_portmirror"))
            .arg("devbox")
            .env("PATH", std::env::join_paths(path)?)
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        tokio::time::timeout(DEADLINE, appears(&self.file("scanning"))).await?;
        Ok(portmirror)
    }
}

async fn appears(path: &Path) {
    while !path.exists() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_stop_signal_ends_a_hanging_scan() -> eyre::Result<()> {
    // On a dead network the master does not end on SIGTERM either.
    let ssh = FakeSsh::new("trap '' TERM; exec sleep 30")?;
    let mut portmirror = ssh.scanning_portmirror().await?;

    let pid = portmirror.id().ok_or_eyre("portmirror already ended")?;
    let killed = Command::new("kill").arg(pid.to_string()).status().await?;
    assert!(killed.success());

    let status = tokio::time::timeout(DEADLINE, portmirror.wait()).await??;
    assert!(status.success(), "{status}");
    Ok(())
}

#[tokio::test]
async fn the_end_of_the_connection_ends_a_hanging_scan() -> eyre::Result<()> {
    let ssh = FakeSsh::new("while [ ! -e drop ]; do sleep 0.05; done; exit 255")?;
    let portmirror = ssh.scanning_portmirror().await?;

    std::fs::write(ssh.file("drop"), "")?;

    let output = tokio::time::timeout(DEADLINE, portmirror.wait_with_output()).await??;
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("ssh connection closed"), "{stderr}");
    Ok(())
}
