//! Minimal HTTP/1.1 request/response codec plus a loopback round-trip helper.
//!
//! BaramOS has no NIC driver or TCP/IP stack yet; this module exists so the
//! `sk_buff` / `net_device` skeleton can be validated with real protocol
//! bytes and so a future wired/WiFi driver has a tested HTTP client codec.
//! HTTPS needs a TLS implementation which the shim does not provide — see
//! `https_get`, which reports `HttpError::TlsUnsupported` honestly.

use crate::net::{self, NetDevice, SkBuff};
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use alloc::vec;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HttpError {
    EmptyInput,
    Incomplete,
    MalformedRequestLine,
    MalformedStatusLine,
    MalformedHeader,
    BodyLengthMismatch,
    TlsUnsupported,
    NoDevice,
    Transport(i32),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: String,
    pub target: String,
    pub host: String,
    pub version: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpResponse {
    pub version: String,
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpRequest {
    pub fn get(host: &str, path: &str) -> Self {
        Self {
            method: "GET".to_string(),
            target: if path.is_empty() { "/".to_string() } else { path.to_string() },
            host: host.to_string(),
            version: "HTTP/1.1".to_string(),
            headers: vec![
                ("Host".to_string(), host.to_string()),
                ("User-Agent".to_string(), "baram-lkpi/0.1".to_string()),
                ("Connection".to_string(), "close".to_string()),
            ],
            body: Vec::new(),
        }
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(self.method.as_bytes());
        out.push(b' ');
        out.extend_from_slice(self.target.as_bytes());
        out.push(b' ');
        out.extend_from_slice(self.version.as_bytes());
        out.extend_from_slice(b"\r\n");
        for (k, v) in &self.headers {
            out.extend_from_slice(k.as_bytes());
            out.extend_from_slice(b": ");
            out.extend_from_slice(v.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        if !self.body.is_empty() {
            if self.header("Content-Length").is_none() {
                out.extend_from_slice(b"Content-Length: ");
                out.extend_from_slice(self.body.len().to_string().as_bytes());
                out.extend_from_slice(b"\r\n");
            }
        }
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(&self.body);
        out
    }
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn content_length(&self) -> Option<usize> {
        self.header("Content-Length")?.trim().parse().ok()
    }

    pub fn text(&self) -> Result<&str, HttpError> {
        core::str::from_utf8(&self.body).map_err(|_| HttpError::BodyLengthMismatch)
    }
}

fn find_header_end(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_headers<'a>(lines: impl Iterator<Item = &'a [u8]>) -> Result<Vec<(String, String)>, HttpError> {
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let colon = line.iter().position(|b| *b == b':').ok_or(HttpError::MalformedHeader)?;
        let name = core::str::from_utf8(&line[..colon]).map_err(|_| HttpError::MalformedHeader)?;
        let value = core::str::from_utf8(&line[colon + 1..]).map_err(|_| HttpError::MalformedHeader)?;
        headers.push((name.trim().to_string(), value.trim().to_string()));
    }
    Ok(headers)
}

/// Parse a complete HTTP/1.1 request (headers + body).
pub fn parse_request(bytes: &[u8]) -> Result<HttpRequest, HttpError> {
    if bytes.is_empty() {
        return Err(HttpError::EmptyInput);
    }
    let head_end = find_header_end(bytes).ok_or(HttpError::Incomplete)?;
    let head = core::str::from_utf8(&bytes[..head_end]).map_err(|_| HttpError::MalformedRequestLine)?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next().ok_or(HttpError::MalformedRequestLine)?;
    let mut parts = request_line.split(' ');
    let method = parts.next().ok_or(HttpError::MalformedRequestLine)?;
    let target = parts.next().ok_or(HttpError::MalformedRequestLine)?;
    let version = parts.next().ok_or(HttpError::MalformedRequestLine)?;
    if method.is_empty() || target.is_empty() || !version.starts_with("HTTP/") {
        return Err(HttpError::MalformedRequestLine);
    }
    let headers = parse_headers(lines.map(|l| l.as_bytes()))?;
    let mut body = bytes[head_end + 4..].to_vec();
    if let Some((_, cl)) = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("Content-Length"))
    {
        let len: usize = cl.trim().parse().map_err(|_| HttpError::MalformedHeader)?;
        if body.len() < len {
            return Err(HttpError::Incomplete);
        }
        body.truncate(len);
    }
    let host = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("Host"))
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    Ok(HttpRequest {
        method: method.to_string(),
        target: target.to_string(),
        host,
        version: version.to_string(),
        headers,
        body,
    })
}

/// Build a complete HTTP/1.1 response with `Content-Length`.
pub fn build_response(status: u16, content_type: &str, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"HTTP/1.1 ");
    out.extend_from_slice(status.to_string().as_bytes());
    out.push(b' ');
    out.extend_from_slice(reason_phrase(status).as_bytes());
    out.extend_from_slice(b"\r\nContent-Type: ");
    out.extend_from_slice(content_type.as_bytes());
    out.extend_from_slice(b"\r\nContent-Length: ");
    out.extend_from_slice(body.len().to_string().as_bytes());
    out.extend_from_slice(b"\r\nConnection: close\r\n\r\n");
    out.extend_from_slice(body);
    out
}

/// Parse a complete HTTP/1.1 response.
pub fn parse_response(bytes: &[u8]) -> Result<HttpResponse, HttpError> {
    if bytes.is_empty() {
        return Err(HttpError::EmptyInput);
    }
    let head_end = find_header_end(bytes).ok_or(HttpError::Incomplete)?;
    let head = core::str::from_utf8(&bytes[..head_end]).map_err(|_| HttpError::MalformedStatusLine)?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().ok_or(HttpError::MalformedStatusLine)?;
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().ok_or(HttpError::MalformedStatusLine)?;
    let status_str = parts.next().ok_or(HttpError::MalformedStatusLine)?;
    let reason = parts.next().unwrap_or("");
    let status: u16 = status_str.parse().map_err(|_| HttpError::MalformedStatusLine)?;
    if !version.starts_with("HTTP/") || !(100..600).contains(&status) {
        return Err(HttpError::MalformedStatusLine);
    }
    let headers = parse_headers(lines.map(|l| l.as_bytes()))?;
    let mut body = bytes[head_end + 4..].to_vec();
    if let Some((_, cl)) = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("Content-Length"))
    {
        let len: usize = cl.trim().parse().map_err(|_| HttpError::MalformedHeader)?;
        if body.len() < len {
            return Err(HttpError::Incomplete);
        }
        body.truncate(len);
    }
    Ok(HttpResponse {
        version: version.to_string(),
        status,
        reason: reason.to_string(),
        headers,
        body,
    })
}

pub fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        _ => "Unknown",
    }
}

/// Send an HTTP request through `dev` (typically the loopback device), let
/// `handler` produce the response bytes for the parsed request, and parse
/// the response that comes back through the receive queue.
///
/// This is transport-agnostic: for a real NIC the same request bytes would
/// travel over TCP rather than the loopback device.
pub fn http_roundtrip<F>(
    dev: *mut NetDevice,
    request: &HttpRequest,
    handler: F,
) -> Result<HttpResponse, HttpError>
where
    F: FnOnce(&HttpRequest) -> Vec<u8>,
{
    if dev.is_null() {
        return Err(HttpError::NoDevice);
    }
    let request_bytes = request.to_bytes();
    let skb = SkBuff::from_bytes(&request_bytes).ok_or(HttpError::EmptyInput)?;
    let rc = net::dev_queue_xmit(dev, skb);
    if rc != 0 {
        return Err(HttpError::Transport(rc));
    }
    let (_, received) = net::net_rx_pop().ok_or(HttpError::Incomplete)?;
    let parsed = parse_request(received.data())?;
    let response_bytes = handler(&parsed);

    let skb = SkBuff::from_bytes(&response_bytes).ok_or(HttpError::EmptyInput)?;
    let rc = net::dev_queue_xmit(dev, skb);
    if rc != 0 {
        return Err(HttpError::Transport(rc));
    }
    let (_, received) = net::net_rx_pop().ok_or(HttpError::Incomplete)?;
    parse_response(received.data())
}

/// Convenience GET over the loopback device.
pub fn http_loopback_get<F>(
    dev: *mut NetDevice,
    host: &str,
    path: &str,
    handler: F,
) -> Result<HttpResponse, HttpError>
where
    F: FnOnce(&HttpRequest) -> Vec<u8>,
{
    http_roundtrip(dev, &HttpRequest::get(host, path), handler)
}

/// HTTPS is **not implemented**: there is no TLS stack in baram-lkpi yet.
/// Kept as an explicit error so callers can branch instead of assuming a
/// plaintext connection is acceptable.
pub fn https_get(_host: &str, _path: &str) -> Result<HttpResponse, HttpError> {
    Err(HttpError::TlsUnsupported)
}

/// Human-readable status of TLS support for diagnostics/reporting.
pub fn tls_status() -> &'static str {
    "not implemented: baram-lkpi provides no TLS record layer or crypto backend"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_builds_and_round_trips() {
        let req = HttpRequest::get("example.test", "/hello?x=1");
        let bytes = req.to_bytes();
        assert!(bytes.starts_with(b"GET /hello?x=1 HTTP/1.1\r\n"));
        assert!(bytes.windows(18).any(|w| w == b"Host: example.test"));
        let parsed = parse_request(&bytes).unwrap();
        assert_eq!(parsed.method, "GET");
        assert_eq!(parsed.target, "/hello?x=1");
        assert_eq!(parsed.host, "example.test");
        assert_eq!(parsed.header("user-agent"), Some("baram-lkpi/0.1"));
    }

    #[test]
    fn response_round_trips_with_body() {
        let raw = build_response(200, "text/plain", b"hello baram");
        let resp = parse_response(&raw).unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.reason, "OK");
        assert_eq!(resp.header("content-type"), Some("text/plain"));
        assert_eq!(resp.content_length(), Some(11));
        assert_eq!(resp.body, b"hello baram");
        assert_eq!(resp.text().unwrap(), "hello baram");
    }

    #[test]
    fn malformed_and_truncated_inputs_are_rejected() {
        assert_eq!(parse_response(b""), Err(HttpError::EmptyInput));
        assert_eq!(parse_response(b"HTTP/1.1 200 OK\r\n"), Err(HttpError::Incomplete));
        assert_eq!(
            parse_response(b"HTTP/1.1 abc OK\r\n\r\n"),
            Err(HttpError::MalformedStatusLine)
        );
        assert_eq!(
            parse_response(b"HTTP/1.1 200 OK\r\nBadHeader\r\n\r\n"),
            Err(HttpError::MalformedHeader)
        );
        let mut cut = build_response(200, "text/plain", b"12345");
        cut.truncate(cut.len() - 2);
        assert_eq!(parse_response(&cut), Err(HttpError::Incomplete));
    }

    #[test]
    fn https_reports_unsupported() {
        assert_eq!(https_get("example.test", "/"), Err(HttpError::TlsUnsupported));
        assert!(tls_status().contains("not implemented"));
    }

    #[test]
    fn loopback_http_get_end_to_end() {
        let _guard = crate::TEST_LOCK.lock();
        net::reset_for_tests();
        let lo = net::create_loopback().unwrap();
        let resp = http_loopback_get(lo, "baram.test", "/status", |req| {
            assert_eq!(req.method, "GET");
            assert_eq!(req.target, "/status");
            build_response(200, "text/plain", b"baram-os lkpi http ok")
        })
        .unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.text().unwrap(), "baram-os lkpi http ok");
        let stats = unsafe { (*lo).stats };
        assert_eq!(stats.tx_packets, 2);
        assert_eq!(stats.rx_packets, 2);
        net::reset_for_tests();
    }

    #[test]
    fn loopback_http_404() {
        let _guard = crate::TEST_LOCK.lock();
        net::reset_for_tests();
        let lo = net::create_loopback().unwrap();
        let resp = http_loopback_get(lo, "baram.test", "/missing", |_| {
            build_response(404, "text/plain", b"not found")
        })
        .unwrap();
        assert_eq!(resp.status, 404);
        assert_eq!(resp.reason, "Not Found");
        assert_eq!(resp.body, b"not found");
        net::reset_for_tests();
    }
}
