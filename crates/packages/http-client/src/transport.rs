//! Sockets: plain TCP, TLS on top of it, and the CONNECT tunnel a proxy opens
//! for an HTTPS target. Nothing here spawns or blocks: `async-net` runs its
//! own reactor thread, and the futures are driven by whoever polls them.

use crate::proxy::ProxyAddr;
use crate::url::{Scheme, Target};
use async_net::TcpStream;
use futures_io::{AsyncRead, AsyncWrite};
use futures_lite::{AsyncReadExt, AsyncWriteExt};
use futures_rustls::{TlsConnector, client::TlsStream};
use hyper::rt::ReadBufCursor;
use rustls::pki_types::ServerName;
use sdk::{Error, Result};
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

/// A reply head bigger than this is not a proxy's.
const MAX_HEAD: usize = 8 * 1024;

pub enum Transport {
    Plain(TcpStream),
    /// Boxed: the TLS session state is much larger than a socket.
    Tls(Box<TlsStream<TcpStream>>),
}

impl AsyncRead for Transport {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Transport::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Transport::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Transport {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Transport::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Transport::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Transport::Plain(s) => Pin::new(s).poll_flush(cx),
            Transport::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Transport::Plain(s) => Pin::new(s).poll_close(cx),
            Transport::Tls(s) => Pin::new(s.as_mut()).poll_close(cx),
        }
    }
}

/// Gives hyper's `rt::Read` and `rt::Write` to a `futures_io` stream.
pub struct IoAdapter<T> {
    io: T,
    /// Reads land here first: `ReadBufCursor` only takes safe copies.
    scratch: Vec<u8>,
}

impl<T> IoAdapter<T> {
    pub fn new(io: T) -> Self {
        Self { io, scratch: Vec::new() }
    }
}

impl<T: AsyncRead + Unpin> hyper::rt::Read for IoAdapter<T> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, mut buf: ReadBufCursor<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let want = buf.remaining();
        if want == 0 {
            return Poll::Ready(Ok(()));
        }
        if this.scratch.len() < want {
            this.scratch.resize(want, 0);
        }
        match AsyncRead::poll_read(Pin::new(&mut this.io), cx, &mut this.scratch[..want]) {
            Poll::Ready(Ok(n)) => {
                buf.put_slice(&this.scratch[..n]);
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<T: AsyncWrite + Unpin> hyper::rt::Write for IoAdapter<T> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        AsyncWrite::poll_write(Pin::new(&mut self.get_mut().io), cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_flush(Pin::new(&mut self.get_mut().io), cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_close(Pin::new(&mut self.get_mut().io), cx)
    }
}

pub fn tls_connector() -> Result<TlsConnector> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::Internal(format!("TLS setup: {e}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

/// A socket to the origin of `target`: direct, through an HTTP proxy (the
/// request then names the whole URL), or through a CONNECT tunnel for HTTPS.
pub async fn dial(target: &Target, route: Option<&ProxyAddr>, tls: &TlsConnector) -> Result<Transport> {
    match (target.scheme, route) {
        (Scheme::Http, None) => Ok(Transport::Plain(connect(&target.host, target.port).await?)),
        (Scheme::Http, Some(proxy)) => Ok(Transport::Plain(connect(&proxy.host, proxy.port).await?)),
        (Scheme::Https, None) => {
            let tcp = connect(&target.host, target.port).await?;
            upgrade(tcp, target, tls).await
        }
        (Scheme::Https, Some(proxy)) => {
            let mut tcp = connect(&proxy.host, proxy.port).await?;
            open_tunnel(&mut tcp, &target.socket_authority(), proxy.authorization.as_deref()).await?;
            upgrade(tcp, target, tls).await
        }
    }
}

async fn connect(host: &str, port: u16) -> Result<TcpStream> {
    TcpStream::connect((host, port))
        .await
        .map_err(|e| Error::Unavailable(format!("connect to {host}:{port}: {e}")))
}

async fn upgrade(tcp: TcpStream, target: &Target, tls: &TlsConnector) -> Result<Transport> {
    let name = ServerName::try_from(target.host.clone())
        .map_err(|e| Error::InvalidInput(format!("bad host {}: {e}", target.host)))?;
    let stream = tls
        .connect(name, tcp)
        .await
        .map_err(|e| Error::Unavailable(format!("TLS with {}: {e}", target.host)))?;
    Ok(Transport::Tls(Box::new(stream)))
}

/// Asks the proxy on `stream` for a tunnel to `authority` (`host:port`). On a
/// `200` the stream is the tunnel; nothing past the reply head is read.
pub async fn open_tunnel<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    authority: &str,
    authorization: Option<&str>,
) -> Result<()> {
    let mut request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(auth) = authorization {
        request.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
    }
    request.push_str("\r\n");
    let io = |e: io::Error| Error::Unavailable(format!("proxy tunnel to {authority}: {e}"));
    stream.write_all(request.as_bytes()).await.map_err(io)?;
    stream.flush().await.map_err(io)?;
    let head = read_head(stream).await?;
    let status = head.lines().next().unwrap_or_default();
    if status.split_whitespace().nth(1) == Some("200") {
        Ok(())
    } else {
        Err(Error::Unavailable(format!("proxy refused the tunnel to {authority}: {status}")))
    }
}

/// Reads up to the blank line that ends a head, one byte at a time, so that
/// no byte of the tunnel is consumed with it.
async fn read_head<S: AsyncRead + Unpin>(stream: &mut S) -> Result<String> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > MAX_HEAD {
            return Err(Error::Unavailable("proxy reply head too long".into()));
        }
        let n = stream
            .read(&mut byte)
            .await
            .map_err(|e| Error::Unavailable(format!("proxy reply: {e}")))?;
        if n == 0 {
            return Err(Error::Unavailable("proxy closed the connection".into()));
        }
        head.push(byte[0]);
    }
    Ok(String::from_utf8_lossy(&head).into_owned())
}
