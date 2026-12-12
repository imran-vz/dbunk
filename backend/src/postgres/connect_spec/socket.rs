//! The query driver and both diagnostic probes share the same transport.
//! A cancellation opens a fresh connection to the original peer only.
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
#[cfg(unix)]
use tokio::net::UnixStream;

pub(crate) enum Socket {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(UnixStream, LocalPeer),
}

#[derive(Clone)]
pub(crate) enum Peer {
    Tcp(SocketAddr),
    #[cfg(unix)]
    Unix(LocalPeer),
}

impl Socket {
    pub(crate) fn tcp_peer(&self) -> io::Result<SocketAddr> {
        match self {
            Self::Tcp(socket) => socket.peer_addr(),
            #[cfg(unix)]
            Self::Unix(..) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "TLS requires TCP",
            )),
        }
    }

    /// Retry only on the address that answered the cleartext startup.
    pub(crate) async fn redial_tcp(address: SocketAddr) -> io::Result<Self> {
        let socket = TcpStream::connect(address).await?;
        socket.set_nodelay(true)?;
        Ok(Self::Tcp(socket))
    }

    /// Direct TLS sends ClientHello as the first bytes on a new socket.
    pub(crate) async fn negotiate_tls(&mut self, direct: bool) -> io::Result<bool> {
        if direct {
            Ok(true)
        } else {
            self.ssl_request().await
        }
    }

    /// Send the SSLRequest packet and read the one-byte answer.
    pub(crate) async fn ssl_request(&mut self) -> io::Result<bool> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // length (8) + SSLRequest code 80877103.
        self.write_all(&[0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f])
            .await?;
        let mut answer = [0u8; 1];
        self.read_exact(&mut answer).await?;
        match answer[0] {
            b'S' => Ok(true),
            b'N' => Ok(false),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected SSLRequest response {other:#x}"),
            )),
        }
    }

    pub(crate) fn prepare(&self, spec: &super::ResolvedPostgresConnectSpec) -> io::Result<Peer> {
        match self {
            Self::Tcp(socket) => {
                socket.set_nodelay(true)?;
                // connect_raw receives an already connected stream and does
                // not apply tokio-postgres's socket configuration itself.
                let options = &spec.driver_options;
                let tcp = socket2::SockRef::from(socket);
                if spec.keepalive.is_some()
                    || options.keepalive_interval_seconds.is_some()
                    || options.keepalive_count.is_some()
                {
                    let mut settings = socket2::TcpKeepalive::new();
                    if let Some(idle) = spec.keepalive {
                        settings = settings.with_time(idle);
                    }
                    if let Some(seconds) = options.keepalive_interval_seconds {
                        settings = settings.with_interval(Duration::from_secs(seconds.into()));
                    }
                    if let Some(count) = options.keepalive_count {
                        settings = settings.with_retries(count);
                    }
                    tcp.set_tcp_keepalive(&settings)?;
                } else if let Some(enabled) = options.keepalives {
                    tcp.set_keepalive(enabled)?;
                }
                Ok(Peer::Tcp(socket.peer_addr()?))
            }
            #[cfg(unix)]
            Self::Unix(_, peer) => Ok(Peer::Unix(peer.clone())),
        }
    }

    #[cfg(unix)]
    pub(super) async fn unix(path: std::path::PathBuf) -> io::Result<Self> {
        let identity = LocalPeer::identity(&path).await?;
        let socket = UnixStream::connect(&path).await?;
        if LocalPeer::identity(&path).await? != identity {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        let uid = socket.peer_cred()?.uid();
        Ok(Self::Unix(
            socket,
            LocalPeer {
                path,
                identity,
                uid,
            },
        ))
    }
}

#[cfg(unix)]
#[derive(Clone)]
pub(crate) struct LocalPeer {
    path: std::path::PathBuf,
    identity: (u64, u64),
    uid: u32,
}

#[cfg(unix)]
impl LocalPeer {
    async fn identity(path: &std::path::Path) -> io::Result<(u64, u64)> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let metadata = tokio::fs::symlink_metadata(path).await?;
        if !metadata.file_type().is_socket() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok((metadata.dev(), metadata.ino()))
    }

    // A postmaster can restart, or another user can rebind a socket in /tmp.
    // Never send the cancellation secret to a replacement listener.
    pub(crate) async fn reconnect(&self) -> io::Result<UnixStream> {
        if Self::identity(&self.path).await? != self.identity {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        let stream = UnixStream::connect(&self.path).await?;
        if stream.peer_cred()?.uid() != self.uid
            || Self::identity(&self.path).await? != self.identity
        {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        Ok(stream)
    }
}

impl AsyncRead for Socket {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(stream) => Pin::new(stream).poll_read(cx, buf),
            #[cfg(unix)]
            Self::Unix(stream, _) => Pin::new(stream).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Socket {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Tcp(stream) => Pin::new(stream).poll_write(cx, buf),
            #[cfg(unix)]
            Self::Unix(stream, _) => Pin::new(stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(stream) => Pin::new(stream).poll_flush(cx),
            #[cfg(unix)]
            Self::Unix(stream, _) => Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(stream) => Pin::new(stream).poll_shutdown(cx),
            #[cfg(unix)]
            Self::Unix(stream, _) => Pin::new(stream).poll_shutdown(cx),
        }
    }
}
