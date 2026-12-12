//! tokio-postgres owns StartupMessage, AuthenticationOk and the session.
//! For an explicitly selected Kerberos login, handle only the intervening
//! AuthenticationGSS / GSSContinue frames inside the verified TLS channel.
//! No proxy socket, second startup, or detached transport task is needed.
use super::ResolvedPostgresConnectSpec;
use futures_util::future::BoxFuture;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{ready, Context, Poll};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio_postgres::tls::{ChannelBinding, TlsConnect, TlsStream};

#[cfg(target_os = "macos")]
mod system;
#[cfg(test)]
mod tests;
pub(crate) mod transport;

const MAX_TOKEN: usize = 1024 * 1024;
const MAX_STEPS: usize = 8;
pub(crate) const FAILURE: &str =
    "PostgreSQL Kerberos authentication failed. Check the ticket, service name and database username";

#[derive(Debug)]
struct Denied;
impl std::fmt::Display for Denied {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(FAILURE)
    }
}
impl std::error::Error for Denied {}

fn denied() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, Denied)
}

pub(crate) fn is_denied(error: &tokio_postgres::Error) -> bool {
    use std::error::Error;
    error
        .source()
        .and_then(|cause| cause.downcast_ref::<io::Error>())
        .and_then(io::Error::get_ref)
        .is_some_and(|cause| cause.is::<Denied>())
}

struct Step {
    response: Vec<u8>,
    complete: bool,
}

trait Mechanism {
    fn step(&mut self, token: Option<Vec<u8>>) -> impl Future<Output = io::Result<Step>> + Send;
}

/// Never forward a password prompt, a preemptive AuthenticationOk or a server
/// error containing token text. Only release the server's own AuthenticationOk
/// after the mutual exchange finishes. Leave every following byte untouched.
async fn exchange(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    mut mechanism: impl Mechanism,
) -> io::Result<[u8; 9]> {
    let mut complete = false;
    for index in 0..=MAX_STEPS {
        let mut frame = [0u8; 9];
        stream.read_exact(&mut frame[..5]).await?;
        let len = u32::from_be_bytes(frame[1..5].try_into().unwrap()) as usize;
        if frame[0] != b'R' || !(8..=8 + MAX_TOKEN).contains(&len) {
            return Err(denied());
        }
        stream.read_exact(&mut frame[5..]).await?;
        let code = u32::from_be_bytes(frame[5..].try_into().unwrap());
        if complete {
            return if code == 0 && len == 8 {
                Ok(frame)
            } else {
                Err(denied())
            };
        }
        if index == MAX_STEPS {
            return Err(denied());
        }
        let token = match (code, index, len) {
            (7, 0, 8) => None,
            (8, 1.., 9..) => {
                let mut token = vec![0; len - 8];
                stream.read_exact(&mut token).await?;
                Some(token)
            }
            _ => return Err(denied()),
        };
        let step = mechanism.step(token).await?;
        if step.response.len() > MAX_TOKEN || (step.response.is_empty() && !step.complete) {
            return Err(denied());
        }
        if !step.response.is_empty() {
            // PostgreSQL GSSResponse is a binary 'p' frame without a NUL terminator.
            stream.write_u8(b'p').await?;
            stream.write_u32((step.response.len() + 4) as u32).await?;
            stream.write_all(&step.response).await?;
            stream.flush().await?;
        }
        complete = step.complete;
    }
    Err(denied())
}

pub(crate) struct Connector<T> {
    tls: T,
    target: Option<String>,
}

impl<T> Connector<T> {
    pub(crate) fn new(tls: T, spec: &ResolvedPostgresConnectSpec) -> Self {
        let target = spec
            .driver_options
            .kerberos_service
            .as_ref()
            .map(|service| format!("{service}@{}", spec.host.to_ascii_lowercase()));
        Self { tls, target }
    }
}

impl<S, T> TlsConnect<S> for Connector<T>
where
    T: TlsConnect<S>,
    T::Future: Send + 'static,
    T::Stream: Send + 'static,
{
    type Stream = Stream<T::Stream, system::Ticket>;
    type Error = T::Error;
    type Future = BoxFuture<'static, Result<Self::Stream, Self::Error>>;

    fn connect(self, stream: S) -> Self::Future {
        let connecting = self.tls.connect(stream);
        let target = self.target;
        Box::pin(async move {
            let tls = connecting.await?;
            Ok(Stream::new(tls, target.map(system::Ticket::new)))
        })
    }
}

type Exchange<S> = BoxFuture<'static, io::Result<(S, [u8; 9])>>;

pub(crate) struct Stream<S, M> {
    tls: Option<S>,
    mechanism: Option<M>,
    exchange: Option<Exchange<S>>,
    confirmed: Option<io::Cursor<[u8; 9]>>,
}

impl<S, M> Stream<S, M> {
    fn new(tls: S, mechanism: Option<M>) -> Self {
        Self {
            tls: Some(tls),
            mechanism,
            exchange: None,
            confirmed: None,
        }
    }
}

impl<S, M> AsyncRead for Stream<S, M>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    M: Mechanism + Send + Unpin + 'static,
{
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        // The first read follows the driver's flushed StartupMessage.
        if let Some(mechanism) = this.mechanism.take() {
            let mut tls = this.tls.take().ok_or_else(denied)?;
            this.exchange = Some(Box::pin(async move {
                let confirmed = exchange(&mut tls, mechanism).await?;
                Ok((tls, confirmed))
            }));
        }
        if let Some(exchange) = &mut this.exchange {
            let result = ready!(exchange.as_mut().poll(cx));
            this.exchange = None;
            let (tls, confirmed) = result?;
            this.tls = Some(tls);
            this.confirmed = Some(io::Cursor::new(confirmed));
        }
        if let Some(cursor) = &mut this.confirmed {
            if cursor.position() < 9 {
                return Pin::new(cursor).poll_read(cx, buf);
            }
            this.confirmed = None;
        }
        Pin::new(this.tls.as_mut().ok_or_else(denied)?).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin, M: Unpin> AsyncWrite for Stream<S, M> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(self.get_mut().tls.as_mut().ok_or_else(denied)?).poll_write(cx, bytes)
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(self.get_mut().tls.as_mut().ok_or_else(denied)?).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(self.get_mut().tls.as_mut().ok_or_else(denied)?).poll_shutdown(cx)
    }
}

impl<S: TlsStream + Unpin + Send + 'static, M: Mechanism + Send + Unpin + 'static> TlsStream
    for Stream<S, M>
{
    fn channel_binding(&self) -> ChannelBinding {
        self.tls
            .as_ref()
            .map_or_else(ChannelBinding::none, TlsStream::channel_binding)
    }
}

// Profiles are rejected before DNS outside macOS. Keep the wire path fail-closed too.
#[cfg(not(target_os = "macos"))]
mod system {
    use super::*;
    pub(crate) struct Ticket;
    impl Ticket {
        pub(super) fn encrypted(_: String) -> Self {
            Self
        }
        pub(super) fn new(_: String) -> Self {
            Self
        }
    }
    impl super::transport::Protection for Ticket {
        fn limit(&self, _: u32) -> io::Result<usize> {
            Err(denied())
        }
        fn wrap(&self, _: &[u8]) -> io::Result<Vec<u8>> {
            Err(denied())
        }
        fn unwrap(&self, _: &[u8]) -> io::Result<Vec<u8>> {
            Err(denied())
        }
    }
    impl Mechanism for Ticket {
        async fn step(&mut self, _: Option<Vec<u8>>) -> io::Result<Step> {
            Err(denied())
        }
    }
}
