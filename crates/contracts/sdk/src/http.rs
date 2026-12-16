//! Outbound HTTP as a port. Packages ask the host for a client through
//! `ctx.get(service_keys::HTTP_CLIENT)`; the transport itself lives outside.

use crate::{BoxFuture, BoxStream, Result};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpMethod {
    Get,
    Post,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: HttpMethod,
    /// Absolute `http://` or `https://` URL.
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// Time to response headers: connect, send and the wait for the status
    /// line. Past it the request fails with `Error::Timeout`. The body is not
    /// bounded by it.
    pub timeout: Option<Duration>,
}

pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    /// The body as it arrives. Dropping the stream cancels the rest of the read.
    pub body: BoxStream<'static, Result<Vec<u8>>>,
}

/// Sends one request. The future and the body own everything they need, so
/// they can outlive the call that made them.
pub trait HttpClient: Send + Sync {
    fn send(&self, request: HttpRequest) -> BoxFuture<'static, Result<HttpResponse>>;
}
