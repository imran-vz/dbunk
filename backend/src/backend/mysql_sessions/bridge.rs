//! SQLx uses the same hostname for TCP and TLS. For a distinct TLS identity
//! or a pinned failover peer, use SQLx's Unix socket path to reach the TCP
//! stream. SQLx still negotiates and verifies TLS end to end.
use std::{net::SocketAddr, sync::Arc};
use tokio::net::TcpStream;

pub(super) struct Bridge {
    pub(super) directory: Arc<tempfile::TempDir>,
    forward: tokio::task::JoinHandle<()>,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        // The accept loop owns a JoinSet, so aborting it also drops active
        // transfers. No forwarding task retains credentials or can reconnect.
        self.forward.abort();
    }
}

impl Bridge {
    pub(super) fn path(&self) -> Result<String, String> {
        self.directory
            .path()
            .join("s")
            .into_os_string()
            .into_string()
            .map_err(|_| "Invalid MySQL socket directory".into())
    }

    #[cfg(unix)]
    pub(super) async fn start(first: TcpStream, peer: SocketAddr) -> Result<Self, String> {
        use std::os::unix::fs::PermissionsExt;
        use tokio::net::UnixListener;
        // Set permissions at mkdir, before binding. macOS has a short Unix
        // socket path limit, so use a private child of the sticky /tmp.
        let directory = tokio::task::spawn_blocking(|| {
            tempfile::Builder::new()
                .prefix("dbunk-")
                .rand_bytes(20)
                .permissions(std::fs::Permissions::from_mode(0o700))
                .tempdir_in("/tmp")
        })
        .await
        .map_err(|_| "Creating the MySQL socket directory failed")?
        .map_err(|_| "Could not create a private MySQL socket directory")?;
        let listener = UnixListener::bind(directory.path().join("s"))
            .map_err(|_| "Could not bind the private MySQL socket")?;
        let forward = tokio::spawn(serve(listener, first, peer));
        Ok(Self {
            directory: Arc::new(directory),
            forward,
        })
    }

    #[cfg(not(unix))]
    pub(super) async fn start(_: TcpStream, _: SocketAddr) -> Result<Self, String> {
        Err("MySQL alternate hosts and TLS name overrides require Unix sockets".into())
    }
}

#[cfg(unix)]
async fn serve(listener: tokio::net::UnixListener, first: TcpStream, peer: SocketAddr) {
    let mut streams = tokio::task::JoinSet::new();
    let mut first = Some(first);
    loop {
        tokio::select! {
            _ = streams.join_next(), if !streams.is_empty() => {},
            accepted = listener.accept(), if streams.len() < 16 => {
                let Ok((mut downstream, _)) = accepted else { break };
                let connected = first.take();
                streams.spawn(async move {
                    // The initial socket is the one we selected. Cancellation,
                    // metadata and schema work always dial that same IP:port.
                    let mut upstream = match connected {
                        Some(stream) => stream,
                        None => TcpStream::connect(peer).await?,
                    };
                    upstream.set_nodelay(true)?;
                    let (mut down_read, mut down_write) = downstream.split();
                    let (mut up_read, mut up_write) = upstream.split();
                    // SQLx never half-closes. Drop both sockets on the first
                    // EOF so a cancelled caller does not leave a task waiting.
                    tokio::select! {
                        result = tokio::io::copy(&mut down_read, &mut up_write) => result,
                        result = tokio::io::copy(&mut up_read, &mut down_write) => result,
                    }
                });
            }
        }
    }
}
