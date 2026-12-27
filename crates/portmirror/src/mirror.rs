//! Keeping the local ports in step with the remote's listeners.

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use tokio::task::JoinSet;

use crate::ssh::{self, Client};
use crate::{listeners, local};

/// Mirrors the remote's ports, except the `excluded` ones, until it is dropped.
pub(crate) async fn run(
    client: Client,
    excluded: &BTreeSet<u16>,
    interval: Duration,
) -> Infallible {
    client.connected().await;
    tracing::info!(
        "connected to {}, mirroring its listening ports",
        client.host()
    );

    let mut mirror = Mirror {
        client,
        active: BTreeMap::new(),
        warned: BTreeSet::new(),
    };
    loop {
        let next_scan = tokio::time::sleep(interval);
        match mirror.client.listening_sockets().await {
            Ok(output) => {
                let mut wanted = listeners::parse(&output);
                wanted.retain(|port, _| !excluded.contains(port));
                mirror.reconcile(&wanted).await;
            }
            Err(err) => tracing::warn!("scan failed: {err}"),
        }
        next_scan.await;
    }
}

/// One mirrored port.
struct Forward {
    /// The address that serves the port on the remote.
    target: IpAddr,
    /// The tasks that own the port's local listeners.
    acceptors: JoinSet<()>,
}

/// Why a port cannot be mirrored.
#[derive(Debug, thiserror::Error)]
enum OpenError {
    #[error("local port is in use, skipped until it frees up")]
    InUse,
    #[error("cannot listen: {0}")]
    Listen(std::io::Error),
    #[error(transparent)]
    Forward(#[from] ssh::Error),
}

struct Mirror {
    client: Client,
    active: BTreeMap<u16, Forward>,
    /// Ports already reported as not mirrored, so one that stays blocked is reported once rather
    /// than on every scan.
    warned: BTreeSet<u16>,
}

impl Mirror {
    async fn reconcile(&mut self, wanted: &BTreeMap<u16, IpAddr>) {
        // Close forwards whose remote listener went away or moved
        let closed = self.active.extract_if(.., |port, forward| {
            wanted.get(port) != Some(&forward.target)
        });
        for (port, mut forward) in closed {
            forward.acceptors.shutdown().await;
            self.client.cancel_forward(forward.target, port).await;
            tracing::info!("- {port}");
        }
        self.warned.retain(|port| wanted.contains_key(port));

        // Open forwards for new listeners
        for (&port, &target) in wanted {
            if self.active.contains_key(&port) {
                continue;
            }
            match self.open(port, target).await {
                Ok(forward) => {
                    self.active.insert(port, forward);
                    self.warned.remove(&port);
                    tracing::info!("+ {port} -> {}", SocketAddr::new(target, port));
                }
                Err(err) => {
                    if self.warned.insert(port) {
                        tracing::warn!("! {port}: {err}");
                    }
                }
            }
        }
    }

    async fn open(&self, port: u16, target: IpAddr) -> Result<Forward, OpenError> {
        if local::is_in_use(port).await {
            return Err(OpenError::InUse);
        }
        let listeners = local::listen(port).map_err(OpenError::Listen)?;
        self.client.forward(target, port).await?;
        let mut acceptors = JoinSet::new();
        for listener in listeners {
            acceptors.spawn(local::serve(listener, self.client.forward_socket(port)));
        }
        Ok(Forward { target, acceptors })
    }
}
