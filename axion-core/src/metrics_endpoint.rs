//! Loopback-only HTTP endpoint for in-memory metrics and health snapshots.
//!
//! The endpoint deliberately implements only the small subset of HTTP/1.1
//! needed by `GET /metrics` and `GET /health`. Requests and responses are
//! bounded, connections are closed after one request, and the server thread
//! exits when the shared lifecycle reaches `Stopped`.

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use axion_protocol::crypto::constant_time_eq;

use crate::state::{LifecycleState, SharedState};

/// Maximum bytes accepted for one request line.
pub(crate) const MAX_REQUEST_LINE: usize = 8 * 1024;
/// Maximum bytes accepted for one request, including headers.
pub(crate) const MAX_REQUEST_BYTES: usize = 16 * 1024;
/// Maximum bytes written in one response.
pub(crate) const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
/// Time spent waiting for a request or write before closing the connection.
const IO_TIMEOUT: Duration = Duration::from_secs(2);
/// Accept-loop sleep when no connection is pending.
const ACCEPT_POLL: Duration = Duration::from_millis(50);

/// Starts the endpoint when `metrics-port` is nonzero.
pub(crate) fn spawn(shared: Arc<SharedState>) -> Option<JoinHandle<()>> {
    let port = shared.config().metrics_port;
    if port == 0 {
        return None;
    }
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = match TcpListener::bind(address) {
        Ok(listener) => listener,
        Err(error) => {
            shared
                .log_sink()
                .warn("metrics", &format!("could not bind {address}: {error}"));
            return None;
        }
    };
    if let Err(error) = listener.set_nonblocking(true) {
        shared.log_sink().warn(
            "metrics",
            &format!("could not configure {address}: {error}"),
        );
        return None;
    }
    let token = shared.config().metrics_token.clone();
    let thread_shared = Arc::clone(&shared);
    match thread::Builder::new()
        .name("axion-metrics".to_owned())
        .spawn(move || run(listener, thread_shared, token))
    {
        Ok(handle) => {
            shared.log_sink().info(
                "metrics",
                &format!("loopback metrics endpoint listening on {address}"),
            );
            Some(handle)
        }
        Err(error) => {
            shared.log_sink().warn(
                "metrics",
                &format!("could not start axion-metrics thread: {error}"),
            );
            None
        }
    }
}

fn run(listener: TcpListener, shared: Arc<SharedState>, token: String) {
    while shared.lifecycle_state() != LifecycleState::Stopped {
        match listener.accept() {
            Ok((mut stream, peer)) => {
                if !peer.ip().is_loopback() {
                    continue;
                }
                let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
                let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
                handle_client(&mut stream, &shared, &token);
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(ACCEPT_POLL);
            }
            Err(error) => {
                shared
                    .log_sink()
                    .warn("metrics", &format!("metrics accept failed: {error}"));
                thread::sleep(ACCEPT_POLL);
            }
        }
    }
}

fn handle_client(stream: &mut TcpStream, shared: &SharedState, token: &str) {
    let request = match read_request(stream) {
        Ok(request) => request,
        Err(status) => {
            let _ = stream.shutdown(Shutdown::Read);
            let _ = respond(stream, status.0, status.1, "text/plain", status.2);
            return;
        }
    };
    let _ = stream.shutdown(Shutdown::Read);
    let text = String::from_utf8_lossy(&request);
    let Some(first_line) = text.lines().next() else {
        let _ = respond(stream, 400, "Bad Request", "text/plain", "bad request\n");
        return;
    };
    if first_line.len() > MAX_REQUEST_LINE {
        let _ = respond(
            stream,
            431,
            "Request Header Fields Too Large",
            "text/plain",
            "request line too large\n",
        );
        return;
    }
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    let version = parts.next().unwrap_or_default();
    if method != "GET" {
        let _ = respond(
            stream,
            405,
            "Method Not Allowed",
            "text/plain",
            "GET required\n",
        );
        return;
    }
    if !version.starts_with("HTTP/1.") {
        let _ = respond(stream, 400, "Bad Request", "text/plain", "bad version\n");
        return;
    }
    let path = target.split('?').next().unwrap_or_default();
    if path != "/metrics" && path != "/health" {
        let _ = respond(stream, 404, "Not Found", "text/plain", "not found\n");
        return;
    }
    if !authorized(&request, token) {
        let _ = respond(stream, 401, "Unauthorized", "text/plain", "unauthorized\n");
        return;
    }
    let body = if path == "/metrics" {
        shared.metrics_text()
    } else {
        format!("{}\n", shared.health().snapshot().health_line())
    };
    let content_type = if path == "/metrics" {
        "text/plain; version=0.0.4; charset=utf-8"
    } else {
        "text/plain; charset=utf-8"
    };
    let _ = respond(stream, 200, "OK", content_type, &body);
}

fn read_request(stream: &mut TcpStream) -> Result<Vec<u8>, (u16, &'static str, &'static str)> {
    let mut buffer = Vec::with_capacity(512);
    let mut chunk = [0u8; 1024];
    while buffer.len() < MAX_REQUEST_BYTES {
        let read = match stream.read(&mut chunk) {
            Ok(read) => read,
            Err(_) => return Err((400, "Bad Request", "bad request\n")),
        };
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if find_header_end(&buffer).is_some() {
            break;
        }
    }
    if find_header_end(&buffer).is_none() {
        return Err((
            431,
            "Request Header Fields Too Large",
            "request headers too large\n",
        ));
    }
    Ok(buffer)
}

fn find_header_end(bytes: &[u8]) -> Option<usize> {
    bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|offset| offset + 4)
        .or_else(|| {
            bytes
                .windows(2)
                .position(|window| window == b"\n\n")
                .map(|offset| offset + 2)
        })
}

fn authorized(request: &[u8], token: &str) -> bool {
    if token.is_empty() {
        return true;
    }
    let end = find_header_end(request).unwrap_or(request.len());
    let text = String::from_utf8_lossy(&request[..end]);
    for line in text.lines().skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        let candidate = if name.eq_ignore_ascii_case("x-axion-token") {
            Some(value)
        } else if name.eq_ignore_ascii_case("authorization")
            && value.len() >= 7
            && value[..7].eq_ignore_ascii_case("bearer ")
        {
            Some(&value[7..])
        } else {
            None
        };
        if let Some(candidate) = candidate {
            if constant_time_eq(candidate.as_bytes(), token.as_bytes()) {
                return true;
            }
        }
    }
    false
}

fn respond(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &str,
) -> io::Result<()> {
    let body = body.as_bytes();
    let len = body.len().min(MAX_RESPONSE_BYTES);
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {len}\r\n\
         Connection: close\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         \r\n"
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(&body[..len])?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ServerConfig;
    use std::net::TcpListener;

    fn shared(token: &str, metrics: &str) -> Arc<SharedState> {
        let mut config = ServerConfig::default();
        config.data_root = std::env::temp_dir().join(format!(
            "axion-metrics-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        config.audit_log = false;
        config.metrics_token = token.to_owned();
        let shared = SharedState::new(config);
        shared.set_metrics_text(metrics);
        shared
    }

    fn tcp_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let client = TcpStream::connect(address).unwrap();
        let (server, _) = listener.accept().unwrap();
        (client, server)
    }

    fn request(text: &str, shared: &SharedState, token: &str) -> String {
        let (mut client, mut server) = tcp_pair();
        client.write_all(text.as_bytes()).unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        handle_client(&mut server, shared, token);
        drop(server);
        let mut response = String::new();
        match client.read_to_string(&mut response) {
            Ok(_) => {}
            Err(error)
                if error.kind() == io::ErrorKind::ConnectionReset && !response.is_empty() =>
            {
                // Oversized requests may be reset after the bounded error
                // response has already been delivered.
            }
            Err(error) => panic!("metrics response read failed: {error}"),
        }
        response
    }

    #[test]
    fn disabled_endpoint_does_not_spawn() {
        let state = shared("", "axion_metric 1\n");
        assert!(spawn(state).is_none());
    }

    #[test]
    fn metrics_request_uses_shared_text_and_accepts_bearer_token() {
        let state = shared("local-token", "axion_test_metric 7\n");
        let response = request(
            "GET /metrics HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer local-token\r\n\r\n",
            &state,
            "local-token",
        );
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(response.contains("axion_test_metric 7\n"));
        assert!(response.contains("Content-Type: text/plain; version=0.0.4"));
    }

    #[test]
    fn health_request_uses_live_snapshot() {
        let state = shared("", "");
        let response = request("GET /health HTTP/1.1\r\n\r\n", &state, "");
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(response.ends_with("ok\n"));
    }

    #[test]
    fn endpoint_rejects_wrong_token_methods_paths_and_oversized_requests() {
        let state = shared("local-token", "axion_test_metric 7\n");
        let unauthorized = request("GET /metrics HTTP/1.1\r\n\r\n", &state, "local-token");
        assert!(unauthorized.starts_with("HTTP/1.1 401 Unauthorized\r\n"));

        let wrong_method = request("POST /metrics HTTP/1.1\r\n\r\n", &state, "");
        assert!(wrong_method.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"));

        let missing = request("GET /nope HTTP/1.1\r\n\r\n", &state, "");
        assert!(missing.starts_with("HTTP/1.1 404 Not Found\r\n"));

        let oversized = format!(
            "GET /metrics HTTP/1.1\r\nX: {}\r\n\r\n",
            "a".repeat(MAX_REQUEST_BYTES)
        );
        let rejected = request(&oversized, &state, "");
        assert!(rejected.starts_with("HTTP/1.1 431 Request Header Fields Too Large\r\n"));
    }

    #[test]
    fn response_body_is_bounded() {
        let (mut client, mut server) = tcp_pair();
        respond(
            &mut server,
            200,
            "OK",
            "text/plain",
            &"x".repeat(MAX_RESPONSE_BYTES + 512),
        )
        .unwrap();
        drop(server);
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        let payload = response.split_once("\r\n\r\n").unwrap().1;
        assert_eq!(payload.len(), MAX_RESPONSE_BYTES);
    }
}
