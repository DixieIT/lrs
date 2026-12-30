//! The `HttpClient` port over hyper, HTTP/1.1 only, with no runtime of its own.
//!
//! Nothing is spawned: a connection's driver future is polled by whoever waits
//! on the connection, i.e. the request while it waits for the reply head, and
//! the body stream while the body is read. Connections that end cleanly are
//! kept per origin for reuse; proxies come from the environment.

mod proxy;
mod transport;
mod url;

pub use proxy::{ProxyAddr, Proxies};

use crate::transport::{dial, IoAdapter, Transport};
use crate::url::{Scheme, Target};
use futures_rustls::TlsConnector;
use http_body_util::Full;
use hyper::body::{Body as _, Bytes, Incoming};
use hyper::client::conn::TrySendError;
use hyper::client::conn::http1::SendRequest;
use hyper::header::{HOST, PROXY_AUTHORIZATION};
use hyper::{Method, Request, Response};
use sdk::{BoxFuture, Error, HttpClient, HttpMethod, HttpRequest, HttpResponse, Result};
use std::collections::HashMap;
use std::future::{poll_fn, Future};
use std::pin::Pin;
use locks::lock;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

/// Idle connections kept per origin; the oldest is closed beyond that.
const MAX_IDLE_PER_ORIGIN: usize = 4;
/// An idle connection older than this is closed rather than reused.
const IDLE_TTL: Duration = Duration::from_secs(60);

type Origin = (Scheme, String, u16);
type Driver = Pin<Box<dyn Future<Output = std::result::Result<(), hyper::Error>> + Send>>;
type Sent = std::result::Result<Response<Incoming>, TrySendError<Request<Full<Bytes>>>>;
type Sending = Pin<Box<dyn Future<Output = Sent> + Send>>;

/// The default client: hyper over TCP or rustls, with a keep-alive pool and
/// the proxies of the environment. Cheap to clone-by-`Arc`; share one.
pub struct NetHttpClient {
    inner: Arc<Inner>,
}

struct Inner {
    pool: Pool,
    proxies: Proxies,
    tls: TlsConnector,
}

impl NetHttpClient {
    /// Proxies from `HTTP_PROXY`, `HTTPS_PROXY` and `NO_PROXY` (or lowercase).
    pub fn from_env() -> Result<Self> {
        Self::new(Proxies::from_env(|key| std::env::var(key).ok()))
    }

    pub fn new(proxies: Proxies) -> Result<Self> {
        Ok(Self {
            inner: Arc::new(Inner {
                pool: Pool::default(),
                proxies,
                tls: transport::tls_connector()?,
            }),
        })
    }
}

impl HttpClient for NetHttpClient {
    fn send(&self, request: HttpRequest) -> BoxFuture<'static, Result<HttpResponse>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.send(request).await })
    }
}

impl Inner {
    /// `request.timeout` bounds connect and the reply head. The body is not
    /// bounded: its reads are whatever the caller makes of the stream.
    async fn send(self: Arc<Self>, request: HttpRequest) -> Result<HttpResponse> {
        let Some(limit) = request.timeout else {
            return self.round_trip(request).await;
        };
        let limit_ms = u64::try_from(limit.as_millis()).unwrap_or(u64::MAX);
        futures_lite::future::or(self.round_trip(request), async move {
            futures_timer::Delay::new(limit).await;
            Err(Error::Timeout { limit_ms })
        })
        .await
    }

    async fn round_trip(self: &Arc<Self>, request: HttpRequest) -> Result<HttpResponse> {
        let target = Target::parse(&request.url)?;
        let route = self.proxies.route(&target).cloned();
        let origin: Origin = (target.scheme, target.host.clone(), target.port);
        // A pooled connection the peer has closed since its last use fails
        // before any reply: the next one is tried, and at last a fresh one.
        // A request the peer may already be acting on is not sent again,
        // unless repeating it is harmless.
        while let Some(mut live) = self.pool.take(&origin) {
            match live.exchange(build_request(&target, &request, route.as_ref())?).await {
                Ok(response) => return Ok(self.reply(origin, live, response)),
                Err(broken) if broken.unsent || repeatable(request.method) => {}
                Err(broken) => return Err(unavailable(broken.why)),
            }
        }
        let transport = dial(&target, route.as_ref(), &self.tls).await?;
        let mut live = establish(transport).await?;
        let response = live
            .exchange(build_request(&target, &request, route.as_ref())?)
            .await
            .map_err(|broken| unavailable(broken.why))?;
        Ok(self.reply(origin, live, response))
    }

    fn reply(self: &Arc<Self>, origin: Origin, live: Live, response: Response<Incoming>) -> HttpResponse {
        let (parts, body) = response.into_parts();
        let headers = parts
            .headers
            .iter()
            .map(|(name, value)| (name.as_str().to_string(), String::from_utf8_lossy(value.as_bytes()).into_owned()))
            .collect();
        HttpResponse {
            status: parts.status.as_u16(),
            headers,
            body: Box::pin(Reply {
                live: Some(live),
                body,
                origin,
                inner: Arc::clone(self),
                done: false,
            }),
        }
    }
}

/// One HTTP/1 connection. Its driver must be polled for anything to move.
struct Live {
    send: SendRequest<Full<Bytes>>,
    /// `None` once the connection has ended: it is then never pooled.
    driver: Option<Driver>,
}

/// Why a connection ended before the reply head.
#[derive(Debug)]
struct Broken {
    why: String,
    /// No byte of the request was written, so the peer cannot have acted on it.
    unsent: bool,
}

/// Whether sending a request twice has the same effect as sending it once.
fn repeatable(method: HttpMethod) -> bool {
    match method {
        HttpMethod::Get => true,
        HttpMethod::Post => false,
    }
}

async fn establish(transport: Transport) -> Result<Live> {
    let (send, conn) = hyper::client::conn::http1::handshake(IoAdapter::new(transport))
        .await
        .map_err(unavailable)?;
    Ok(Live { send, driver: Some(Box::pin(conn)) })
}

impl Live {
    fn poll_driver(&mut self, cx: &mut Context<'_>) {
        if let Some(driver) = self.driver.as_mut()
            && driver.as_mut().poll(cx).is_ready()
        {
            self.driver = None;
        }
    }

    /// Sends `request` and waits for the reply head. Whatever ends the
    /// connection before that is a `Broken`, which says if a retry is safe.
    async fn exchange(&mut self, request: Request<Full<Bytes>>) -> std::result::Result<Response<Incoming>, Broken> {
        let mut request = Some(request);
        let mut sending: Option<Sending> = None;
        poll_fn(|cx| {
            // A connection that ends right after it delivered the head (e.g.
            // `Connection: close`) is not a failure: the head is checked first.
            let mut ended = None;
            if let Some(driver) = self.driver.as_mut()
                && let Poll::Ready(outcome) = driver.as_mut().poll(cx)
            {
                self.driver = None;
                ended = Some(match outcome {
                    Ok(()) => "connection closed before the reply".to_string(),
                    Err(e) => e.to_string(),
                });
            }
            loop {
                if let Some(fut) = sending.as_mut() {
                    return match fut.as_mut().poll(cx) {
                        Poll::Ready(reply) => Poll::Ready(reply.map_err(|e| Broken {
                            // hyper hands the request back only if it never began to write it.
                            unsent: e.message().is_some(),
                            why: e.into_error().to_string(),
                        })),
                        Poll::Pending => match ended.take() {
                            Some(why) => Poll::Ready(Err(Broken { why, unsent: false })),
                            None => Poll::Pending,
                        },
                    };
                }
                if let Some(why) = ended.take() {
                    return Poll::Ready(Err(Broken { why, unsent: true }));
                }
                match self.send.poll_ready(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(Broken { why: e.to_string(), unsent: true })),
                    Poll::Ready(Ok(())) => {
                        let Some(request) = request.take() else {
                            return Poll::Ready(Err(Broken { why: "request sent twice".to_string(), unsent: false }));
                        };
                        sending = Some(Box::pin(self.send.try_send_request(request)));
                    }
                }
            }
        })
        .await
    }
}

/// The body of a reply. It keeps the connection's driver polled while it is
/// read. Read to its end, the connection goes back to the pool; dropped
/// earlier, the connection is closed, which cancels the rest of the reply.
struct Reply {
    live: Option<Live>,
    body: Incoming,
    origin: Origin,
    inner: Arc<Inner>,
    done: bool,
}

impl futures_core::Stream for Reply {
    type Item = Result<Vec<u8>>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.done {
            return Poll::Ready(None);
        }
        if let Some(live) = this.live.as_mut() {
            live.poll_driver(cx);
        }
        loop {
            match Pin::new(&mut this.body).poll_frame(cx) {
                Poll::Ready(Some(Ok(frame))) => match frame.into_data() {
                    Ok(data) => return Poll::Ready(Some(Ok(data.to_vec()))),
                    // Trailers carry no body bytes.
                    Err(_trailers) => {}
                },
                Poll::Ready(Some(Err(e))) => {
                    this.done = true;
                    this.live = None;
                    return Poll::Ready(Some(Err(Error::Unavailable(format!("reading the reply: {e}")))));
                }
                Poll::Ready(None) => {
                    this.done = true;
                    if let Some(live) = this.live.take()
                        && live.driver.is_some()
                        && !live.send.is_closed()
                    {
                        this.inner.pool.put(this.origin.clone(), live);
                    }
                    return Poll::Ready(None);
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

#[derive(Default)]
struct Pool {
    idle: Mutex<HashMap<Origin, Vec<(Instant, Live)>>>,
}

impl Pool {
    fn take(&self, origin: &Origin) -> Option<Live> {
        let mut idle = lock(&self.idle);
        let list = idle.get_mut(origin)?;
        list.retain(|(since, _)| since.elapsed() < IDLE_TTL);
        let live = list.pop().map(|(_, live)| live);
        if list.is_empty() {
            idle.remove(origin);
        }
        live
    }

    fn put(&self, origin: Origin, live: Live) {
        let mut idle = lock(&self.idle);
        idle.retain(|_, list| {
            list.retain(|(since, _)| since.elapsed() < IDLE_TTL);
            !list.is_empty()
        });
        let list = idle.entry(origin).or_default();
        if list.len() >= MAX_IDLE_PER_ORIGIN {
            drop(list.remove(0));
        }
        list.push((Instant::now(), live));
    }
}

fn build_request(target: &Target, request: &HttpRequest, route: Option<&ProxyAddr>) -> Result<Request<Full<Bytes>>> {
    let method = match request.method {
        HttpMethod::Get => Method::GET,
        HttpMethod::Post => Method::POST,
    };
    // Through an HTTP proxy the request line names the whole URL.
    let uri = match route {
        Some(_) if target.scheme == Scheme::Http => target.absolute(),
        _ => target.path.clone(),
    };
    let mut builder = Request::builder().method(method).uri(uri);
    if !request.headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("host")) {
        builder = builder.header(HOST, target.authority());
    }
    if let (Some(proxy), Scheme::Http) = (route, target.scheme)
        && let Some(auth) = &proxy.authorization
    {
        builder = builder.header(PROXY_AUTHORIZATION, auth);
    }
    for (name, value) in &request.headers {
        builder = builder.header(name, value);
    }
    builder
        .body(Full::new(Bytes::from(request.body.clone())))
        .map_err(|e| Error::InvalidInput(format!("bad request: {e}")))
}

fn unavailable(e: impl std::fmt::Display) -> Error {
    Error::Unavailable(e.to_string())
}

#[cfg(test)]
mod tests;
