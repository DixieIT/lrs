//! Against local `std::net` servers: no network, and every server thread ends
//! with its test.

use crate::proxy::{ProxyAddr, Proxies};
use crate::transport::{open_tunnel, tls_connector, Transport};
use crate::url::Target;
use crate::{build_request, establish, NetHttpClient};
use async_net::TcpStream;
use http_body_util::BodyExt;
use futures_lite::future::block_on;
use futures_lite::StreamExt;
use sdk::{Error, HttpClient, HttpMethod, HttpRequest, HttpResponse, Result};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream as StdStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

/// Serves connections one after another; `handle` gets each with its index.
/// Returns the base URL and how many connections have been accepted.
fn serve(mut handle: impl FnMut(StdStream, usize) + Send + 'static) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&accepted);
    std::thread::spawn(move || {
        for socket in listener.incoming() {
            let Ok(socket) = socket else { return };
            socket.set_read_timeout(Some(Duration::from_secs(5))).ok();
            let index = counter.fetch_add(1, Ordering::SeqCst);
            handle(socket, index);
        }
    });
    (format!("http://127.0.0.1:{port}"), accepted)
}

/// One request off the socket: its head, and its body by `Content-Length`.
/// `None` when the peer closed first.
fn read_request(socket: &mut StdStream) -> Option<(String, Vec<u8>)> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if socket.read(&mut byte).ok()? == 0 {
            return None;
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let length = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; length];
    socket.read_exact(&mut body).ok()?;
    Some((head, body))
}

fn get(url: &str) -> HttpRequest {
    HttpRequest { method: HttpMethod::Get, url: url.into(), headers: vec![], body: vec![], timeout: Some(Duration::from_secs(5)) }
}

fn post(url: &str) -> HttpRequest {
    HttpRequest { method: HttpMethod::Post, body: b"prompt".to_vec(), ..get(url) }
}

fn client() -> NetHttpClient {
    NetHttpClient::new(Proxies::default()).unwrap()
}

/// Status, headers and the whole body.
fn read_all(response: HttpResponse) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let HttpResponse { status, headers, mut body } = response;
    let body = block_on(async {
        let mut out = Vec::new();
        while let Some(part) = body.next().await {
            out.extend(part.unwrap());
        }
        out
    });
    (status, headers, body)
}

fn send(request: HttpRequest) -> Result<HttpResponse> {
    block_on(client().send(request))
}

const OK_HELLO: &str = "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nX-Test: yes\r\nConnection: close\r\n\r\nhello";

#[test]
fn get_returns_status_headers_and_body() {
    let (url, _) = serve(|mut s, _| {
        read_request(&mut s);
        s.write_all(OK_HELLO.as_bytes()).unwrap();
    });
    let (status, headers, body) = read_all(send(get(&format!("{url}/a"))).unwrap());
    assert_eq!(status, 200);
    assert!(headers.contains(&("x-test".into(), "yes".into())), "{headers:?}");
    assert_eq!(body, b"hello");
}

#[test]
fn post_sends_its_body_and_the_bytes_come_back() {
    let (seen_tx, seen_rx) = mpsc::channel();
    let (url, _) = serve(move |mut s, _| {
        let (head, body) = read_request(&mut s).unwrap();
        seen_tx.send((head, body.clone())).unwrap();
        let reply = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
        s.write_all(reply.as_bytes()).unwrap();
        s.write_all(&body).unwrap();
    });
    let request = HttpRequest {
        method: HttpMethod::Post,
        url: format!("{url}/submit"),
        headers: vec![("Content-Type".into(), "application/json".into())],
        body: b"{\"a\":1}".to_vec(),
        timeout: None,
    };
    let (status, _, body) = read_all(send(request).unwrap());
    assert_eq!((status, body.as_slice()), (200, b"{\"a\":1}".as_slice()));
    let (head, sent) = seen_rx.recv().unwrap();
    assert!(head.starts_with("POST /submit HTTP/1.1"), "{head}");
    assert!(head.to_ascii_lowercase().contains("content-type: application/json"), "{head}");
    assert_eq!(sent, b"{\"a\":1}");
}

#[test]
fn a_chunked_body_arrives_chunk_by_chunk() {
    let (gate_tx, gate_rx) = mpsc::channel::<()>();
    let (url, _) = serve(move |mut s, _| {
        read_request(&mut s);
        s.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n").unwrap();
        // The rest is only sent once the reader has the first chunk.
        gate_rx.recv_timeout(Duration::from_secs(5)).ok();
        s.write_all(b"5\r\nworld\r\n0\r\n\r\n").unwrap();
    });
    let HttpResponse { mut body, .. } = send(get(&format!("{url}/"))).unwrap();
    let (first, rest) = block_on(async {
        let first = body.next().await.unwrap().unwrap();
        gate_tx.send(()).unwrap();
        let mut rest = Vec::new();
        while let Some(part) = body.next().await {
            rest.extend(part.unwrap());
        }
        (first, rest)
    });
    assert_eq!(first, b"hello", "the first chunk came before the rest was sent");
    assert_eq!(rest, b"world");
}

#[test]
fn keep_alive_reuses_one_connection_for_two_requests() {
    let (url, accepted) = serve(|mut s, _| {
        while let Some((_, _)) = read_request(&mut s) {
            if s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").is_err() {
                return;
            }
        }
    });
    let client = client();
    for _ in 0..2 {
        let (status, _, body) = read_all(block_on(client.send(get(&format!("{url}/")))).unwrap());
        assert_eq!((status, body.as_slice()), (200, b"ok".as_slice()));
    }
    assert_eq!(accepted.load(Ordering::SeqCst), 1, "both requests used the pooled connection");
}

#[test]
fn a_pooled_connection_the_peer_closed_is_replaced() {
    let (url, accepted) = serve(|mut s, _| {
        read_request(&mut s);
        // One reply, then the peer goes away.
        s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").ok();
    });
    let client = client();
    let (_, _, first) = read_all(block_on(client.send(get(&format!("{url}/")))).unwrap());
    assert_eq!(first, b"ok");
    // The first connection is now idle in the pool and closed by the peer.
    std::thread::sleep(Duration::from_millis(100));
    let (status, _, second) = read_all(block_on(client.send(get(&format!("{url}/")))).unwrap());
    assert_eq!((status, second.as_slice()), (200, b"ok".as_slice()));
    assert_eq!(accepted.load(Ordering::SeqCst), 2, "a fresh connection replaced the dead one");
}

#[test]
fn a_post_on_a_pooled_connection_the_peer_closed_goes_out_on_a_fresh_one() {
    let (url, accepted) = serve(|mut s, _| {
        read_request(&mut s);
        s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").ok();
    });
    let client = client();
    read_all(block_on(client.send(get(&url))).unwrap());
    std::thread::sleep(Duration::from_millis(100));
    let (status, _, body) = read_all(block_on(client.send(post(&url))).unwrap());
    assert_eq!((status, body.as_slice()), (200, b"ok".as_slice()));
    assert_eq!(accepted.load(Ordering::SeqCst), 2);
}

/// Warms up a pooled connection, then sends `request` on it. The peer reads
/// that request whole and hangs up without a reply; any later connection gets
/// one. Returns the outcome and how many times the peer received `request`.
fn hang_up_after_reading(request: impl Fn(&str) -> HttpRequest) -> (Result<HttpResponse>, usize) {
    let received = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&received);
    let (url, _) = serve(move |mut s, index| {
        if index == 0 {
            read_request(&mut s);
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").unwrap();
        }
        if read_request(&mut s).is_some() {
            counter.fetch_add(1, Ordering::SeqCst);
        }
        if index > 0 {
            s.write_all(OK_HELLO.as_bytes()).ok();
        }
    });
    let client = client();
    read_all(block_on(client.send(get(&url))).unwrap());
    let outcome = block_on(client.send(request(&url)));
    (outcome, received.load(Ordering::SeqCst))
}

#[test]
fn a_post_the_peer_received_is_never_sent_twice() {
    let (outcome, received) = hang_up_after_reading(post);
    assert!(matches!(outcome, Err(Error::Unavailable(_))));
    assert_eq!(received, 1);
}

#[test]
fn a_get_the_peer_received_is_sent_again() {
    let (outcome, received) = hang_up_after_reading(get);
    assert_eq!(outcome.map(|r| r.status), Ok(200));
    assert_eq!(received, 2);
}

#[test]
fn dropping_the_body_closes_the_connection() {
    let (closed_tx, closed_rx) = mpsc::channel();
    let (url, _) = serve(move |mut s, _| {
        read_request(&mut s);
        s.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n").unwrap();
        // Reading returns 0 once the client has let go of the connection.
        let mut buf = [0u8; 16];
        closed_tx.send(s.read(&mut buf).map(|n| n == 0).unwrap_or(false)).unwrap();
    });
    let HttpResponse { mut body, .. } = send(get(&format!("{url}/"))).unwrap();
    let first = block_on(body.next()).unwrap().unwrap();
    assert_eq!(first, b"abc");
    drop(body);
    assert!(closed_rx.recv_timeout(Duration::from_secs(5)).unwrap(), "the connection was closed");
}

#[test]
fn a_reply_slower_than_the_timeout_is_a_timeout() {
    let (url, _) = serve(|mut s, _| {
        read_request(&mut s);
        std::thread::sleep(Duration::from_secs(3));
    });
    let request = HttpRequest { timeout: Some(Duration::from_millis(200)), ..get(&format!("{url}/")) };
    assert!(matches!(send(request), Err(Error::Timeout { limit_ms: 200 })));
}

#[test]
fn a_refused_connection_is_unavailable() {
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    assert!(matches!(send(get(&format!("http://127.0.0.1:{port}/"))), Err(Error::Unavailable(_))));
}

#[test]
fn a_bad_url_is_invalid_input() {
    assert!(matches!(send(get("gopher://x/")), Err(Error::InvalidInput(_))));
}

#[test]
fn the_tunnel_carries_plain_http_past_a_fake_proxy() {
    let (seen_tx, seen_rx) = mpsc::channel();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let (connect_head, _) = read_request(&mut s).unwrap();
        s.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").unwrap();
        // Past the tunnel the proxy is the target.
        let (target_head, _) = read_request(&mut s).unwrap();
        seen_tx.send((connect_head, target_head)).unwrap();
        s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").unwrap();
    });
    let target = Target::parse("http://example.test:8080/x").unwrap();
    let (status, body) = block_on(async {
        let mut tcp = TcpStream::connect(("127.0.0.1", proxy_port)).await.unwrap();
        open_tunnel(&mut tcp, &target.socket_authority(), Some("Basic dTpw")).await.unwrap();
        let mut live = establish(Transport::Plain(tcp)).await.unwrap();
        let request = build_request(&target, &get("http://example.test:8080/x"), None).unwrap();
        let response = live.exchange(request).await.unwrap();
        let status = response.status().as_u16();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, body.to_vec())
    });
    assert_eq!((status, body.as_slice()), (200, b"ok".as_slice()));
    let (connect_head, target_head) = seen_rx.recv().unwrap();
    assert!(connect_head.starts_with("CONNECT example.test:8080 HTTP/1.1"), "{connect_head}");
    assert!(connect_head.contains("Proxy-Authorization: Basic dTpw"), "{connect_head}");
    assert!(target_head.starts_with("GET /x HTTP/1.1"), "{target_head}");
}

#[test]
fn a_proxy_that_refuses_the_tunnel_is_unavailable() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        read_request(&mut s);
        s.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n").ok();
    });
    let result = block_on(async {
        let mut tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        open_tunnel(&mut tcp, "example.test:443", None).await
    });
    assert!(matches!(result, Err(Error::Unavailable(m)) if m.contains("403")));
}

#[test]
fn a_proxy_route_sends_plain_http_to_the_proxy_in_absolute_form() {
    let (seen_tx, seen_rx) = mpsc::channel();
    let (proxy, _) = serve(move |mut s, _| {
        let (head, _) = read_request(&mut s).unwrap();
        seen_tx.send(head).unwrap();
        s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").unwrap();
    });
    let proxy = ProxyAddr::parse(&proxy).unwrap();
    let client = NetHttpClient::new(Proxies { http: Some(proxy), ..Proxies::default() }).unwrap();
    let request = HttpRequest { timeout: Some(Duration::from_secs(5)), ..get("http://origin.test/a?b=1") };
    let (status, _, _) = read_all(block_on(client.send(request)).unwrap());
    assert_eq!(status, 200);
    let head = seen_rx.recv().unwrap();
    assert!(head.starts_with("GET http://origin.test/a?b=1 HTTP/1.1"), "{head}");
}

#[test]
fn the_default_client_builds_its_tls_setup_without_network() {
    assert!(tls_connector().is_ok());
    assert!(NetHttpClient::new(Proxies::default()).is_ok());
}
