//! PostgreSQL GSSAPI session encryption (protocol section 54.2.11).
//! The handshake precedes StartupMessage and every cancellation uses a
//! fresh mutual context. Neither path negotiates a plaintext fallback.
use super::{denied, system::Ticket, Mechanism, ResolvedPostgresConnectSpec, MAX_STEPS};
use std::{
    io,
    pin::Pin,
    task::{ready, Context, Poll},
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

pub(crate) const FAILURE: &str = "PostgreSQL GSS encryption failed. Check server support, the Kerberos ticket and service principal";
const REQUEST: &[u8] = &[0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x30];
// PostgreSQL's limits include the length prefix, but its wire length does not.
const AUTH_MAX: usize = 65536 - 4;
const RECORD_MAX: usize = 16384 - 4;

pub(crate) fn target(spec: &ResolvedPostgresConnectSpec) -> io::Result<String> {
    let service = spec
        .driver_options
        .kerberos_service
        .as_deref()
        .ok_or_else(denied)?;
    if !spec.driver_options.gss_encryption
        || spec.tls.mode != crate::PgTlsMode::Disable
        || !spec.password.is_empty()
    {
        return Err(denied());
    }
    Ok(format!("{service}@{}", spec.host.to_ascii_lowercase()))
}

pub(crate) async fn protect<S: AsyncRead + AsyncWrite + Unpin>(
    socket: S,
    target: String,
) -> io::Result<Protected<S, Ticket>> {
    negotiate(socket, Ticket::encrypted(target)).await
}

// The context must reject integrity-only records in both directions, even
// when confidentiality was negotiated at the beginning of the session.
pub(super) trait Protection {
    fn limit(&self, max: u32) -> io::Result<usize>;
    fn wrap(&self, clear: &[u8]) -> io::Result<Vec<u8>>;
    fn unwrap(&self, token: &[u8]) -> io::Result<Vec<u8>>;
}

async fn negotiate<S: AsyncRead + AsyncWrite + Unpin, P: Mechanism + Protection>(
    mut socket: S,
    mut ticket: P,
) -> io::Result<Protected<S, P>> {
    socket.write_all(REQUEST).await?;
    socket.flush().await?;
    if socket.read_u8().await? != b'G' {
        return Err(denied());
    }
    let mut incoming = None;
    for _ in 0..MAX_STEPS {
        let step = ticket.step(incoming.take()).await?;
        if step.response.len() > AUTH_MAX || (!step.complete && step.response.is_empty()) {
            return Err(denied());
        }
        if !step.response.is_empty() {
            socket.write_u32(step.response.len() as u32).await?;
            socket.write_all(&step.response).await?;
            socket.flush().await?;
        }
        if step.complete {
            let limit = ticket.limit(RECORD_MAX as u32)?;
            if !(1..=RECORD_MAX).contains(&limit) {
                return Err(denied());
            }
            return Ok(Protected {
                socket,
                ticket,
                limit,
                incoming: vec![0; 4],
                received: 0,
                output: Vec::new(),
                sent: 0,
                clear: Vec::new(),
                consumed: 0,
            });
        }
        let len = socket.read_u32().await? as usize;
        if !(1..=AUTH_MAX).contains(&len) {
            return Err(denied());
        }
        let mut buf = vec![0; len];
        socket.read_exact(&mut buf).await?;
        incoming = Some(buf);
    }
    Err(denied())
}

pub(crate) struct Protected<S, P> {
    socket: S,
    ticket: P,
    limit: usize,
    incoming: Vec<u8>,
    received: usize,
    clear: Vec<u8>,
    consumed: usize,
    output: Vec<u8>,
    sent: usize,
}

impl<S: AsyncRead + Unpin, P: Protection + Unpin> AsyncRead for Protected<S, P> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let this = self.get_mut();
        while this.consumed == this.clear.len() {
            let mut part = ReadBuf::new(&mut this.incoming[this.received..]);
            ready!(Pin::new(&mut this.socket).poll_read(cx, &mut part))?;
            let n = part.filled().len();
            if n == 0 {
                return if this.received == 0 {
                    Poll::Ready(Ok(()))
                } else {
                    Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()))
                };
            }
            this.received += n;
            if this.received != this.incoming.len() {
                continue;
            }
            if this.received == 4 {
                let len = u32::from_be_bytes(this.incoming[..4].try_into().unwrap()) as usize;
                if !(1..=RECORD_MAX).contains(&len) {
                    return Poll::Ready(Err(denied()));
                }
                this.incoming.resize(4 + len, 0);
                continue;
            }
            this.clear = this.ticket.unwrap(&this.incoming[4..])?;
            if this.clear.is_empty() || this.clear.len() > RECORD_MAX {
                return Poll::Ready(Err(denied()));
            }
            this.consumed = 0;
            this.incoming.truncate(4);
            this.received = 0;
        }
        let count = buf.remaining().min(this.clear.len() - this.consumed);
        buf.put_slice(&this.clear[this.consumed..this.consumed + count]);
        this.consumed += count;
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin, P> Protected<S, P> {
    fn drain(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.sent < self.output.len() {
            let n = ready!(Pin::new(&mut self.socket).poll_write(cx, &self.output[self.sent..]))?;
            if n == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.sent += n;
        }
        self.output.clear();
        self.sent = 0;
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin, P: Protection + Unpin> AsyncWrite for Protected<S, P> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        ready!(this.drain(cx))?;
        let n = bytes.len().min(this.limit);
        if n == 0 {
            return Poll::Ready(Ok(0));
        }
        // Wrapping advances the GSS sequence number. Accept the message
        // exactly once and retain its ciphertext across partial writes.
        let sealed = this.ticket.wrap(&bytes[..n])?;
        if !(1..=RECORD_MAX).contains(&sealed.len()) {
            return Poll::Ready(Err(denied()));
        }
        this.output
            .extend_from_slice(&(sealed.len() as u32).to_be_bytes());
        this.output.extend_from_slice(&sealed);
        Poll::Ready(Ok(n))
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        ready!(this.drain(cx))?;
        Pin::new(&mut this.socket).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        ready!(this.drain(cx))?;
        Pin::new(&mut this.socket).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests;
