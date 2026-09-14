//! Shared test support for the integration tests in this directory: a tiny
//! raw HTTP/1.1 mock server, always bound to 127.0.0.1 - these tests never
//! talk to chatgpt.com or any real network, only a loopback server this
//! same test process starts and tears down.

use std::io::{Read, Write};
use std::net::TcpListener;

/// Starts a background thread serving exactly one HTTP request on an
/// OS-assigned localhost port, and returns that port. `respond` receives
/// the raw request text (headers + body) and returns the raw bytes to
/// write back (status line, headers, and body all included).
pub fn spawn_mock_server(respond: impl FnOnce(String) -> Vec<u8> + Send + 'static) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut buf = [0u8; 65536];
        let mut received = Vec::new();
        loop {
            let n = socket.read(&mut buf).unwrap();
            received.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&received);
            if let Some(header_end) = text.find("\r\n\r\n") {
                let content_length = text
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().to_string())
                    })
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(0);
                if received.len() >= header_end + 4 + content_length {
                    break;
                }
            }
            if n == 0 {
                break;
            }
        }
        let request = String::from_utf8_lossy(&received).into_owned();
        let response = respond(request);
        socket.write_all(&response).unwrap();
        socket.flush().ok();
    });
    port
}

/// Like spawn_mock_server, but serves `count` sequential requests on the
/// same port, one connection at a time, calling `respond(index, request)`
/// for each (0-based). Needed for -e/--exec's own-thread priming turn,
/// which sends a throwaway "Hello" request before the real one.
pub fn spawn_mock_server_multi(
    count: usize,
    respond: impl Fn(usize, String) -> Vec<u8> + Send + 'static,
) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for index in 0..count {
            let (mut socket, _) = listener.accept().unwrap();
            let mut buf = [0u8; 65536];
            let mut received = Vec::new();
            loop {
                let n = socket.read(&mut buf).unwrap();
                received.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&received);
                if let Some(header_end) = text.find("\r\n\r\n") {
                    let content_length = text
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().to_string())
                        })
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(0);
                    if received.len() >= header_end + 4 + content_length {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&received).into_owned();
            let response = respond(index, request);
            socket.write_all(&response).unwrap();
            socket.flush().ok();
        }
    });
    port
}

pub fn json_response(body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
        body.len(),
        body
    )
    .into_bytes()
}

pub fn request_body(raw_request: &str) -> serde_json::Value {
    let body = raw_request.split("\r\n\r\n").nth(1).unwrap_or("");
    serde_json::from_str(body).unwrap()
}
