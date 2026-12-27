//! The local side of a mirrored port: its listeners, and the relay to the ssh master.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use socket2::{Domain, Protocol, Socket, Type};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream, UnixStream};

/// The loopback addresses this machine has; one with IPv6 turned off lacks `::1`.
fn loopback_addresses() -> io::Result<Vec<IpAddr>> {
    let mut addresses = nix::ifaddrs::getifaddrs()?
        .filter_map(|interface| {
            let address = interface.address?;
            let ipv4 = address.as_sockaddr_in().map(|v4| IpAddr::from(v4.ip()));
            ipv4.or_else(|| address.as_sockaddr_in6().map(|v6| v6.ip().into()))
        })
        .filter(|address| {
            [
                IpAddr::from(Ipv4Addr::LOCALHOST),
                Ipv6Addr::LOCALHOST.into(),
            ]
            .contains(address)
        })
        .collect::<Vec<_>>();
    addresses.sort_unstable();
    addresses.dedup();
    Ok(addresses)
}

/// Listens on `port` for local clients, on both loopback addresses, because macOS resolves
/// `*.localhost` to `::1` before `127.0.0.1`.
///
/// macOS lets an unprivileged process bind a port below 1024 only on the wildcard address, so such
/// a port listens on every interface, and [`serve`] turns other machines away.
pub(crate) fn listen(port: u16) -> io::Result<Vec<TcpListener>> {
    loopback_addresses()?
        .into_iter()
        .map(|loopback| match loopback {
            IpAddr::V4(_) if port < 1024 => IpAddr::from(Ipv4Addr::UNSPECIFIED),
            IpAddr::V6(_) if port < 1024 => Ipv6Addr::UNSPECIFIED.into(),
            loopback => loopback,
        })
        .map(|address| bind(SocketAddr::new(address, port)))
        .collect()
}

fn bind(address: SocketAddr) -> io::Result<TcpListener> {
    let socket = Socket::new(
        Domain::for_address(address),
        Type::STREAM,
        Some(Protocol::TCP),
    )?;
    if address.is_ipv6() {
        // The IPv4 listener has the port for its own family.
        socket.set_only_v6(true)?;
    }
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&address.into())?;
    socket.listen(1024)?;
    TcpListener::from_std(socket.into())
}

/// Whether something on this machine serves `port`.
///
/// It connects instead of binding: macOS lets a loopback bind shadow a server on the wildcard
/// address, so a successful bind proves nothing.
pub(crate) async fn is_in_use(port: u16) -> bool {
    for address in [
        IpAddr::from(Ipv4Addr::LOCALHOST),
        Ipv6Addr::LOCALHOST.into(),
    ] {
        let connect = TcpStream::connect((address, port));
        if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_millis(200), connect).await {
            return true;
        }
    }
    false
}

/// Relays every connection on `listener` to `socket`, where the ssh master takes it on.
pub(crate) async fn serve(listener: TcpListener, socket: PathBuf) {
    loop {
        match listener.accept().await {
            // Wildcard listeners also accept connections from other machines, which must not
            // reach the remote host's private services.
            Ok((_, peer)) if !peer.ip().to_canonical().is_loopback() => {}
            Ok((connection, _)) => {
                let socket = socket.clone();
                tokio::spawn(async move { relay(connection, &socket).await });
            }
            Err(err) => {
                // Usually descriptor exhaustion; back off instead of spinning.
                tracing::warn!("! cannot accept a connection: {err}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

/// Copies one connection to the master's socket and back.
///
/// Each direction ends on its own: an upload goes on after the response has ended, and a server
/// that stops reading an upload still gets its response through.
async fn relay(mut connection: TcpStream, socket: &Path) {
    let mut master = match UnixStream::connect(socket).await {
        Ok(master) => master,
        Err(err) => {
            tracing::warn!("! cannot reach the ssh connection: {err}");
            return;
        }
    };
    let (mut from_client, mut to_client) = connection.split();
    let (mut from_master, mut to_master) = master.split();
    tokio::join!(
        copy(&mut from_client, &mut to_master),
        copy(&mut from_master, &mut to_client),
    );
}

/// Copies until `from` ends or either side breaks off, then ends `to`.
async fn copy(from: &mut (impl AsyncRead + Unpin), to: &mut (impl AsyncWrite + Unpin)) {
    if let Err(err) = tokio::io::copy(from, to).await {
        tracing::debug!(%err, "a connection broke off");
    }
    if let Err(err) = to.shutdown().await {
        tracing::debug!(%err, "a connection was already closed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use color_eyre::eyre;
    use similar_asserts::assert_eq;
    use tokio::io::AsyncReadExt as _;
    use tokio::net::UnixListener;

    /// A server that has finished its response may still read the rest of the upload, as one that
    /// answers early does.
    #[tokio::test]
    async fn the_upload_goes_on_after_the_response_ended() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let socket = directory.path().join("8080");
        let remote = UnixListener::bind(&socket)?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let mut client = TcpStream::connect(listener.local_addr()?).await?;
        tokio::spawn(serve(listener, socket));

        // The server answers and closes its half, then reads to the end.
        let upload = tokio::spawn(async move {
            let (mut connection, _) = remote.accept().await?;
            connection.write_all(b"response").await?;
            connection.shutdown().await?;
            let mut upload = String::new();
            connection.read_to_string(&mut upload).await?;
            Ok::<_, io::Error>(upload)
        });

        let exchange = async {
            // The response ends while the upload is still open.
            let mut response = String::new();
            client.read_to_string(&mut response).await?;
            client.write_all(b"upload").await?;
            client.shutdown().await?;
            Ok::<_, eyre::Report>((response, upload.await??))
        };
        let (response, upload) = tokio::time::timeout(Duration::from_secs(5), exchange).await??;
        assert_eq!(response, "response");
        assert_eq!(upload, "upload");
        Ok(())
    }

    /// A server may refuse an upload before it has read it all, and says so in its response.
    #[tokio::test]
    async fn the_response_arrives_after_the_upload_was_refused() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let socket = directory.path().join("8080");
        let remote = UnixListener::bind(&socket)?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let mut client = TcpStream::connect(listener.local_addr()?).await?;
        tokio::spawn(serve(listener, socket));

        // The server stops reading, and answers only after the relay has noticed.
        let (mut connection, _) = remote.accept().await?;
        let connection_socket = socket2::SockRef::from(&connection);
        connection_socket.shutdown(std::net::Shutdown::Read)?;
        client.write_all(b"upload").await?;
        tokio::time::sleep(Duration::from_millis(200)).await;
        connection.write_all(b"refused").await?;
        connection.shutdown().await?;

        let mut response = [0; 7];
        let read = client.read_exact(&mut response);
        tokio::time::timeout(Duration::from_secs(5), read).await??;
        assert_eq!(&response, b"refused");
        Ok(())
    }

    /// A machine lacks `::1` with IPv6 turned off, and a port must be served there on what remains.
    #[tokio::test]
    async fn a_port_is_served_on_every_loopback_address() -> eyre::Result<()> {
        // Let the system pick a port, and take it over
        let port = TcpListener::bind("127.0.0.1:0").await?.local_addr()?.port();
        assert!(!is_in_use(port).await);

        let listeners = listen(port)?;

        let addresses = listeners
            .iter()
            .map(|listener| Ok(listener.local_addr()?.ip()))
            .collect::<io::Result<Vec<_>>>()?;
        assert_eq!(addresses, loopback_addresses()?);
        assert!(addresses.contains(&Ipv4Addr::LOCALHOST.into()));
        assert!(is_in_use(port).await);
        Ok(())
    }
}
