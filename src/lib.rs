#![forbid(unsafe_code)]
// SPDX-License-Identifier: GPL-3.0-or-later
//! SigmaOS-layer-7 — OSI Layer 7 (Application) component.
//!
//! HTTP/1.1 message parsing: request line, status line, header block,
//! and Content-Length/Transfer-Encoding body splitting. Std-only.

use std::collections::BTreeMap;
use std::fmt;

/// Parsed HTTP request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub version: String,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

/// Parsed HTTP response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub version: String,
    pub status: u16,
    pub reason: String,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

fn parse_headers(lines: &[&str]) -> Result<BTreeMap<String, String>, HttpError> {
    let mut h = BTreeMap::new();
    for &line in lines.iter().take_while(|l| !l.is_empty()) {
        let (k, v) = line
            .split_once(':')
            .ok_or(HttpError::BadHeader(line.to_string()))?;
        let key = k.trim().to_ascii_lowercase();
        if key.is_empty() || key.contains(char::is_whitespace) {
            return Err(HttpError::BadHeader(line.to_string()));
        }
        h.insert(key, v.trim().to_string());
    }
    Ok(h)
}

/// Split a byte stream into (head, body) on the first blank line.
/// Returns (header_bytes_including_crlf, body_offset).
fn split_head(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

impl HttpRequest {
    /// Parse an HTTP/1.x request from a complete buffer.
    pub fn parse(buf: &[u8]) -> Result<Self, HttpError> {
        let head_end = split_head(buf).ok_or(HttpError::Incomplete)?;
        let head = std::str::from_utf8(&buf[..head_end]).map_err(|_| HttpError::BadUtf8)?;
        let mut lines = head.split("\r\n");
        let request_line = lines.next().ok_or(HttpError::Incomplete)?;
        let mut parts = request_line.split_whitespace();
        let (method, path, version) = match (parts.next(), parts.next(), parts.next()) {
            (Some(m), Some(p), Some(v)) if v.starts_with("HTTP/") => (m, p, v),
            _ => return Err(HttpError::BadRequestLine(request_line.to_string())),
        };
        let headers = parse_headers(&lines.collect::<Vec<_>>())?;
        let body = body_for(&headers, buf, head_end)?;
        Ok(Self {
            method: method.to_string(),
            path: path.to_string(),
            version: version.to_string(),
            headers,
            body,
        })
    }

    /// Serialize back to wire form.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = format!("{} {} {}\r\n", self.method, self.path, self.version).into_bytes();
        for (k, v) in &self.headers {
            out.extend_from_slice(format!("{}: {}\r\n", k, v).as_bytes());
        }
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(&self.body);
        out
    }
}

impl HttpResponse {
    pub fn parse(buf: &[u8]) -> Result<Self, HttpError> {
        let head_end = split_head(buf).ok_or(HttpError::Incomplete)?;
        let head = std::str::from_utf8(&buf[..head_end]).map_err(|_| HttpError::BadUtf8)?;
        let mut lines = head.split("\r\n");
        let status_line = lines.next().ok_or(HttpError::Incomplete)?;
        let mut parts = status_line.split_whitespace();
        let version = parts.next().unwrap_or("").to_string();
        let status: u16 = parts
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| HttpError::BadStatusLine(status_line.to_string()))?;
        let reason = parts.collect::<Vec<_>>().join(" ");
        let headers = parse_headers(&lines.collect::<Vec<_>>())?;
        let body = body_for(&headers, buf, head_end)?;
        Ok(Self {
            version,
            status,
            reason,
            headers,
            body,
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = format!("{} {} {}\r\n", self.version, self.status, self.reason).into_bytes();
        for (k, v) in &self.headers {
            out.extend_from_slice(format!("{}: {}\r\n", k, v).as_bytes());
        }
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(&self.body);
        out
    }
}

/// Extract body per Content-Length (chunked bodies returned raw with marker).
fn body_for(
    headers: &BTreeMap<String, String>,
    buf: &[u8],
    head_end: usize,
) -> Result<Vec<u8>, HttpError> {
    if headers.contains_key("transfer-encoding") {
        // Chunked: return remainder; caller decodes framing separately.
        return Ok(buf[head_end..].to_vec());
    }
    match headers.get("content-length") {
        Some(v) => {
            let len: usize = v
                .parse()
                .map_err(|_| HttpError::BadContentLength(v.clone()))?;
            if buf.len() < head_end + len {
                return Err(HttpError::IncompleteBody);
            }
            Ok(buf[head_end..head_end + len].to_vec())
        }
        None => Ok(Vec::new()),
    }
}

/// Application-layer errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpError {
    Incomplete,
    IncompleteBody,
    BadUtf8,
    BadRequestLine(String),
    BadStatusLine(String),
    BadHeader(String),
    BadContentLength(String),
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Incomplete => write!(f, "incomplete HTTP message"),
            Self::IncompleteBody => write!(f, "incomplete body per Content-Length"),
            Self::BadUtf8 => write!(f, "non-UTF-8 header block"),
            Self::BadRequestLine(l) => write!(f, "bad request line: {l}"),
            Self::BadStatusLine(l) => write!(f, "bad status line: {l}"),
            Self::BadHeader(l) => write!(f, "bad header: {l}"),
            Self::BadContentLength(v) => write!(f, "bad Content-Length: {v}"),
        }
    }
}

impl std::error::Error for HttpError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrange_act_assert_request_roundtrip() {
        // Arrange
        let req = HttpRequest {
            method: "POST".into(),
            path: "/api/v1/data".into(),
            version: "HTTP/1.1".into(),
            headers: BTreeMap::from([
                ("host".into(), "sigmaos.local".into()),
                ("content-length".into(), "4".into()),
            ]),
            body: b"ping".to_vec(),
        };
        // Act
        let parsed = HttpRequest::parse(&req.encode()).unwrap();
        // Assert
        assert_eq!(req, parsed);
        assert_eq!(parsed.method, "POST");
        assert_eq!(parsed.body, b"ping");
    }

    #[test]
    fn response_parse_status_and_body() {
        // Arrange / Act
        let wire = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello";
        let res = HttpResponse::parse(wire).unwrap();
        // Assert
        assert_eq!(res.status, 200);
        assert_eq!(res.reason, "OK");
        assert_eq!(res.body, b"hello");
    }

    #[test]
    fn incomplete_and_bad_inputs_rejected() {
        // Arrange / Act / Assert
        assert_eq!(
            HttpRequest::parse(b"GET / HTTP/1.1\r\n"),
            Err(HttpError::Incomplete)
        );
        assert!(matches!(
            HttpRequest::parse(b"GARBAGE\r\n\r\n"),
            Err(HttpError::BadRequestLine(_))
        ));
        assert!(matches!(
            HttpRequest::parse(b"GET / HTTP/1.1\r\nBadHeaderNoColon\r\n\r\n"),
            Err(HttpError::BadHeader(_))
        ));
        // Content-Length larger than buffer
        assert_eq!(
            HttpRequest::parse(b"POST / HTTP/1.1\r\nContent-Length: 10\r\n\r\nshort"),
            Err(HttpError::IncompleteBody)
        );
    }

    #[test]
    fn header_case_normalized() {
        // Arrange / Act
        let req = HttpRequest::parse(b"GET / HTTP/1.1\r\nHost: Example.COM\r\nX-Custom: v\r\n\r\n")
            .unwrap();
        // Assert
        assert_eq!(req.headers.get("host").unwrap(), "Example.COM");
        assert!(req.headers.contains_key("x-custom"));
    }
}
