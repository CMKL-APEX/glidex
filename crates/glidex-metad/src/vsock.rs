//! The host's vsock, for QEMU guests (spec/29-workload-identity.md §7.2):
//! a listener on any CID and a stream tokio can drive, over `socket2`.

use socket2::{Domain, SockAddr, Socket, Type};
use std::io::{Read, Write};
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// `VMADDR_CID_ANY`.
const ANY: u32 = u32::MAX;

/// `s`, driven by tokio's reactor.
fn register(s: Socket) -> std::io::Result<AsyncFd<Socket>> {
    // SAFETY: the `Socket` owns its descriptor and closes it only when
    // dropped, which the `AsyncFd` that holds it does last.
    Ok(unsafe { AsyncFd::register(s) }?)
}

pub struct Listener(AsyncFd<Socket>);

impl Listener {
    /// Listen on vsock `port` for every guest.
    pub fn bind(port: u32) -> std::io::Result<Self> {
        let s = Socket::new(Domain::VSOCK, Type::STREAM, None)?;
        s.set_nonblocking(true)?;
        s.bind(&SockAddr::vsock(ANY, port))?;
        s.listen(256)?;
        Ok(Self(register(s)?))
    }

    /// The next connection and the caller's CID.
    pub async fn accept(&self) -> std::io::Result<(Stream, u32)> {
        loop {
            let mut guard = self.0.readable().await?;
            match guard.try_io(|l| l.get_ref().accept()) {
                Ok(Ok((s, addr))) => {
                    let (cid, _) = addr.as_vsock_address().ok_or_else(|| {
                        std::io::Error::other("a vsock connection without a vsock address")
                    })?;
                    s.set_nonblocking(true)?;
                    return Ok((Stream(register(s)?), cid));
                }
                Ok(Err(e)) => return Err(e),
                Err(_would_block) => continue,
            }
        }
    }
}

pub struct Stream(AsyncFd<Socket>);

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        loop {
            let mut guard = ready!(self.0.poll_read_ready(cx))?;
            let unfilled = buf.initialize_unfilled();
            match guard.try_io(|s| Read::read(&mut s.get_ref(), unfilled)) {
                Ok(Ok(n)) => {
                    buf.advance(n);
                    return Poll::Ready(Ok(()));
                }
                Ok(Err(e)) => return Poll::Ready(Err(e)),
                Err(_would_block) => continue,
            }
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        loop {
            let mut guard = ready!(self.0.poll_write_ready(cx))?;
            match guard.try_io(|s| Write::write(&mut s.get_ref(), buf)) {
                Ok(r) => return Poll::Ready(r),
                Err(_would_block) => continue,
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(self.0.get_ref().shutdown(std::net::Shutdown::Write))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Over the host's own loopback vsock (CID 1), where the kernel has
    /// it (`vsock_loopback`): the caller's CID, and bytes both ways.
    #[tokio::test]
    async fn a_vsock_connection_carries_its_cid() {
        let port = 40_000 + std::process::id() % 20_000;
        let Ok(listener) = Listener::bind(port) else {
            eprintln!("no vsock here: skipped");
            return;
        };
        let client = tokio::task::spawn_blocking(move || {
            let s = Socket::new(Domain::VSOCK, Type::STREAM, None)?;
            s.connect(&SockAddr::vsock(1, port))?;
            (&s).write_all(b"ping")?;
            let mut b = [0u8; 4];
            (&s).read_exact(&mut b)?;
            Ok::<_, std::io::Error>(b)
        });
        let accepted =
            tokio::time::timeout(std::time::Duration::from_secs(2), listener.accept()).await;
        let Ok(Ok((mut stream, cid))) = accepted else {
            eprintln!("no loopback vsock here: skipped");
            return;
        };
        assert_eq!(cid, 1);
        let mut b = [0u8; 4];
        stream.read_exact(&mut b).await.unwrap();
        assert_eq!(&b, b"ping");
        stream.write_all(b"pong").await.unwrap();
        assert_eq!(&client.await.unwrap().unwrap(), b"pong");
    }
}
