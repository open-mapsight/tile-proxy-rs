//! A small blocking HTTP/1.1 client with keep-alive, Content-Length, chunked and
//! close-delimited bodies. One connection per load thread, no shared state, so
//! client overhead stays flat and identical for every server under test.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub struct Resp {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Resp {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

pub struct HttpConn {
    addr: String,
    host: String,
    stream: Option<TcpStream>,
    buf: Vec<u8>,
    pub connects: u64,
}

fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

impl HttpConn {
    /// `addr` is `host:port`.
    pub fn new(addr: &str) -> Self {
        HttpConn {
            addr: addr.to_string(),
            host: addr.to_string(),
            stream: None,
            buf: Vec::with_capacity(64 * 1024),
            connects: 0,
        }
    }

    fn connect(&mut self) -> io::Result<()> {
        let s = TcpStream::connect(&self.addr)?;
        s.set_nodelay(true)?;
        s.set_read_timeout(Some(Duration::from_secs(30)))?;
        s.set_write_timeout(Some(Duration::from_secs(30)))?;
        self.stream = Some(s);
        self.buf.clear();
        self.connects += 1;
        Ok(())
    }

    pub fn get(&mut self, target: &str, headers: &[(&str, &str)]) -> io::Result<Resp> {
        self.request("GET", target, headers)
    }

    pub fn request(
        &mut self,
        method: &str,
        target: &str,
        headers: &[(&str, &str)],
    ) -> io::Result<Resp> {
        let mut req = format!(
            "{method} {target} HTTP/1.1\r\nHost: {}\r\nUser-Agent: tile-bench/0.1\r\n",
            self.host
        );
        for (k, v) in headers {
            req.push_str(k);
            req.push_str(": ");
            req.push_str(v);
            req.push_str("\r\n");
        }
        req.push_str("\r\n");
        for attempt in 0..2 {
            let reused = self.stream.is_some();
            if !reused {
                self.connect()?;
            }
            match self.round_trip(method, req.as_bytes()) {
                Ok(r) => return Ok(r),
                // a keep-alive connection the server closed between requests
                Err(e) if reused && attempt == 0 && is_retryable(&e) => {
                    self.stream = None;
                    continue;
                }
                Err(e) => {
                    self.stream = None;
                    return Err(e);
                }
            }
        }
        Err(bad("unreachable"))
    }

    fn fill(&mut self) -> io::Result<usize> {
        let s = self.stream.as_mut().ok_or_else(|| bad("not connected"))?;
        let mut tmp = [0u8; 64 * 1024];
        let n = s.read(&mut tmp)?;
        self.buf.extend_from_slice(&tmp[..n]);
        Ok(n)
    }

    fn round_trip(&mut self, method: &str, req: &[u8]) -> io::Result<Resp> {
        self.buf.clear();
        self.stream.as_mut().unwrap().write_all(req)?;
        // headers
        let head_end = loop {
            if let Some(p) = find(&self.buf, b"\r\n\r\n") {
                break p;
            }
            if self.fill()? == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed before response",
                ));
            }
        };
        let head =
            std::str::from_utf8(&self.buf[..head_end]).map_err(|_| bad("non-UTF-8 header"))?;
        let mut lines = head.split("\r\n");
        let status_line = lines.next().unwrap_or("");
        let status: u16 = status_line
            .split(' ')
            .nth(1)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| bad(format!("bad status line {status_line:?}")))?;
        let headers: Vec<(String, String)> = lines
            .filter_map(|l| l.split_once(':'))
            .map(|(a, b)| (a.trim().to_string(), b.trim().to_string()))
            .collect();
        let hv = |n: &str| {
            headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(n))
                .map(|(_, v)| v.to_ascii_lowercase())
        };
        let close = hv("connection")
            .map(|v| v.contains("close"))
            .unwrap_or(false)
            || status_line.starts_with("HTTP/1.0");
        let start = head_end + 4;
        let no_body =
            method == "HEAD" || status == 304 || status == 204 || (100..200).contains(&status);
        let body = if no_body {
            self.buf.drain(..start);
            Vec::new()
        } else if hv("transfer-encoding")
            .map(|v| v.contains("chunked"))
            .unwrap_or(false)
        {
            self.buf.drain(..start);
            self.read_chunked()?
        } else if let Some(len) = hv("content-length") {
            let len: usize = len.parse().map_err(|_| bad("bad content-length"))?;
            while self.buf.len() < start + len {
                if self.fill()? == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated body",
                    ));
                }
            }
            let body = self.buf[start..start + len].to_vec();
            self.buf.drain(..start + len);
            body
        } else {
            while self.fill()? > 0 {}
            let body = self.buf[start..].to_vec();
            self.buf.clear();
            self.stream = None;
            body
        };
        if close {
            self.stream = None;
        }
        Ok(Resp {
            status,
            headers,
            body,
        })
    }

    fn read_line(&mut self) -> io::Result<String> {
        loop {
            if let Some(p) = find(&self.buf, b"\r\n") {
                let line = String::from_utf8_lossy(&self.buf[..p]).into_owned();
                self.buf.drain(..p + 2);
                return Ok(line);
            }
            if self.fill()? == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated chunk",
                ));
            }
        }
    }

    fn read_chunked(&mut self) -> io::Result<Vec<u8>> {
        let mut body = Vec::new();
        loop {
            let line = self.read_line()?;
            let size = usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16)
                .map_err(|_| bad("bad chunk size"))?;
            if size == 0 {
                while !self.read_line()?.is_empty() {}
                return Ok(body);
            }
            while self.buf.len() < size + 2 {
                if self.fill()? == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated chunk",
                    ));
                }
            }
            body.extend_from_slice(&self.buf[..size]);
            self.buf.drain(..size + 2);
        }
    }
}

fn is_retryable(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionAborted
    )
}

/// Split `http://host:port[/base]` into (`host:port`, base path without trailing slash).
pub fn parse_base_url(url: &str) -> Result<(String, String), String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("only http:// targets are supported: {url}"))?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].trim_end_matches('/')),
        None => (rest, ""),
    };
    if !hostport.contains(':') {
        return Err(format!("target needs an explicit port: {url}"));
    }
    Ok((hostport.to_string(), path.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn serve_once(responses: Vec<&'static [u8]>) -> String {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut buf = [0u8; 4096];
            for r in responses {
                let mut req = Vec::new();
                while find(&req, b"\r\n\r\n").is_none() {
                    let n = s.read(&mut buf).unwrap();
                    req.extend_from_slice(&buf[..n]);
                }
                s.write_all(r).unwrap();
            }
        });
        addr
    }

    #[test]
    fn keep_alive_content_length_chunked_and_304() {
        let addr = serve_once(vec![
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Type: image/png\r\n\r\nhello",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x=y\r\nde\r\n0\r\n\r\n",
            b"HTTP/1.1 304 Not Modified\r\nLast-Modified: x\r\n\r\n",
            b"HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\ntile not found",
        ]);
        let mut c = HttpConn::new(&addr);
        let r = c.get("/a", &[]).unwrap();
        assert_eq!(
            (r.status, r.body.as_slice(), r.header("content-type")),
            (200, &b"hello"[..], Some("image/png"))
        );
        assert_eq!(c.get("/b", &[]).unwrap().body, b"abcde");
        let r = c.get("/c", &[("If-Modified-Since", "x")]).unwrap();
        assert_eq!((r.status, r.body.len()), (304, 0));
        let r = c.get("/d", &[]).unwrap();
        assert_eq!((r.status, r.body.as_slice()), (404, &b"tile not found"[..]));
        assert_eq!(c.connects, 1);
    }

    #[test]
    fn base_url_parsing() {
        assert_eq!(
            parse_base_url("http://127.0.0.1:8080").unwrap(),
            ("127.0.0.1:8080".into(), "".into())
        );
        assert_eq!(
            parse_base_url("http://127.0.0.1:8080/proxy/").unwrap(),
            ("127.0.0.1:8080".into(), "/proxy".into())
        );
        assert!(parse_base_url("https://x:1").is_err());
        assert!(parse_base_url("http://x").is_err());
    }
}
