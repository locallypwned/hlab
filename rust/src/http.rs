//! Plain http GET to 127.0.0.1, modelled as one explicit state machine with a
//! single deadline: Connect -> Send -> ReadHead -> ReadBody -> Done.
//! Outcomes are states (Ok/Client/Net), never loose flags.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------- deadline

/// One explicit deadline for the whole probe. Each socket operation gets the
/// time that is left, so no single call can outlive the budget.
pub struct Deadline {
    start: Instant,
    budget: Duration,
}

impl Deadline {
    pub fn new(timeout_s: f64) -> Deadline {
        Deadline {
            start: Instant::now(),
            budget: Duration::from_secs_f64(timeout_s),
        }
    }
    pub fn remaining(&self) -> Option<Duration> {
        self.budget
            .checked_sub(self.start.elapsed())
            .filter(|d| !d.is_zero())
    }
    pub fn elapsed_ms(&self) -> f64 {
        self.start.elapsed().as_secs_f64() * 1000.0
    }
}

// ---------------------------------------------------------------- outcomes

#[derive(Debug)]
pub enum NetError {
    /// socket-level failure, named for stable JSON error strings
    Socket(&'static str),
    /// response head never completed
    NoHead(&'static str),
    /// head was not `HTTP/x.y NNN ...`
    BadStatusLine,
    /// deadline expired before the head was complete
    Timeout,
}

impl NetError {
    pub fn name(&self) -> &'static str {
        match self {
            NetError::Socket(n) => n,
            NetError::NoHead(n) => n,
            NetError::BadStatusLine => "BadStatusLine",
            NetError::Timeout => "TimeoutError",
        }
    }
}

#[derive(Debug)]
pub enum Outcome {
    /// 2xx/3xx: body captured (decoded, capped at the caller's limit)
    Ok { code: u16, body: String },
    /// >= 400: body is not captured
    Client { code: u16 },
    Net(NetError),
}

pub struct Fetch {
    pub outcome: Outcome,
    pub ms: f64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Connect,
    Send,
    ReadHead,
    ReadBody,
    Done,
}

fn py_err_name(e: &std::io::Error) -> &'static str {
    match e.kind() {
        ErrorKind::ConnectionRefused => "ConnectionRefusedError",
        ErrorKind::ConnectionReset => "ConnectionResetError",
        ErrorKind::ConnectionAborted => "ConnectionAbortedError",
        ErrorKind::BrokenPipe => "BrokenPipeError",
        ErrorKind::TimedOut | ErrorKind::WouldBlock => "TimeoutError",
        ErrorKind::UnexpectedEof => "RemoteDisconnected",
        // std::io::ErrorKind is #[non_exhaustive], so a catch-all is the only
        // exhaustive option; the reference maps everything it does not name to
        // the same `URLError` bucket, so new kinds land there by design.
        _ => "URLError",
    }
}

/// Value of a header in an already-lowercased response head, as a number.
/// Only `content-length` is asked for; anything unparsable is treated as absent,
/// which leaves the body to be read until EOF exactly as before.
fn header_usize(lower_head: &str, name: &str) -> Option<usize> {
    let key = format!("{}:", name);
    for line in lower_head.lines() {
        let l = line.trim_start();
        if let Some(rest) = l.strip_prefix(key.as_str()) {
            return rest.trim().parse::<usize>().ok();
        }
    }
    None
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    let first = needle[0];
    let last = hay.len() - needle.len();
    let mut i = 0usize;
    while i <= last {
        if hay[i] == first && &hay[i..i + needle.len()] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Decode a chunked body (`Transfer-Encoding: chunked`).
fn dechunk(raw: &[u8], out: &mut Vec<u8>, cap: usize) {
    let mut i = 0usize;
    while i < raw.len() && out.len() < cap {
        let mut j = i;
        while j < raw.len() && raw[j] != b'\r' && raw[j] != b'\n' {
            j += 1;
        }
        let line = match std::str::from_utf8(&raw[i..j]) {
            Ok(l) => l,
            Err(_) => return,
        };
        let hex = line.split(';').next().unwrap_or("").trim();
        let size = match usize::from_str_radix(hex, 16) {
            Ok(v) => v,
            Err(_) => return,
        };
        let mut k = j;
        while k < raw.len() && (raw[k] == b'\r' || raw[k] == b'\n') {
            k += 1;
        }
        if size == 0 {
            return;
        }
        let end = (k + size).min(raw.len());
        let take = (cap - out.len()).min(end - k);
        out.extend_from_slice(&raw[k..k + take]);
        let mut m = end;
        while m < raw.len() && (raw[m] == b'\r' || raw[m] == b'\n') {
            m += 1;
        }
        if m <= i {
            return;
        }
        i = m;
    }
}

/// GET http://127.0.0.1:port/path, never panics.
pub fn fetch(port: u16, path: &str, timeout_s: f64, max_body: usize) -> Fetch {
    let dl = Deadline::new(timeout_s);
    let addr: SocketAddr = match format!("127.0.0.1:{}", port).parse() {
        Ok(a) => a,
        Err(_) => {
            return Fetch { outcome: Outcome::Net(NetError::Socket("URLError")), ms: 0.0 }
        }
    };

    // one raw buffer holds head + body; sliced once at the end
    let mut raw: Vec<u8> = Vec::with_capacity(4096 + max_body.min(262144));
    let mut tmp = [0u8; 8192];
    let mut stream: Option<TcpStream> = None;
    let mut head_end: Option<usize> = None;
    let mut code: u16 = 0;
    let mut chunked = false;
    // Content-Length of the body, when the response declared one.
    let mut content_length: Option<usize> = None;
    let mut failure: Option<NetError> = None;

    let mut phase = Phase::Connect;
    loop {
        phase = match phase {
            Phase::Connect => match dl.remaining() {
                None => {
                    failure = Some(NetError::Timeout);
                    Phase::Done
                }
                Some(rem) => match TcpStream::connect_timeout(&addr, rem) {
                    Ok(s) => {
                        stream = Some(s);
                        Phase::Send
                    }
                    Err(e) => {
                        failure = Some(NetError::Socket(py_err_name(&e)));
                        Phase::Done
                    }
                },
            },
            Phase::Send => {
                let req = format!(
                    "GET {} HTTP/1.1\r\nAccept-Encoding: identity\r\nHost: 127.0.0.1:{}\r\nUser-Agent: hlab/1.3\r\nConnection: close\r\n\r\n",
                    path, port
                );
                let s = match stream.as_mut() {
                    Some(s) => s,
                    None => {
                        return Fetch {
                            outcome: Outcome::Net(NetError::Socket("URLError")),
                            ms: dl.elapsed_ms(),
                        }
                    }
                };
                let res = match dl.remaining() {
                    None => Err(std::io::Error::new(ErrorKind::TimedOut, "deadline")),
                    Some(rem) => {
                        let _ = s.set_write_timeout(Some(rem));
                        let _ = s.set_read_timeout(Some(rem));
                        s.write_all(req.as_bytes()).and_then(|_| s.flush())
                    }
                };
                match res {
                    Ok(_) => Phase::ReadHead,
                    Err(e) => {
                        failure = Some(NetError::Socket(py_err_name(&e)));
                        Phase::Done
                    }
                }
            }
            Phase::ReadHead => {
                let s = match stream.as_mut() {
                    Some(s) => s,
                    None => {
                        return Fetch {
                            outcome: Outcome::Net(NetError::Socket("URLError")),
                            ms: dl.elapsed_ms(),
                        }
                    }
                };
                match dl.remaining() {
                    None => {
                        failure = Some(NetError::Timeout);
                        Phase::Done
                    }
                    Some(rem) => {
                        let _ = s.set_read_timeout(Some(rem));
                        match s.read(&mut tmp) {
                            Ok(0) => {
                                failure = Some(NetError::NoHead(if raw.is_empty() {
                                    "RemoteDisconnected"
                                } else {
                                    "BadStatusLine"
                                }));
                                Phase::Done
                            }
                            Ok(n) => {
                                raw.extend_from_slice(&tmp[..n]);
                                match find(&raw, b"\r\n\r\n") {
                                    None => Phase::ReadHead,
                                    Some(p) => {
                                        let he = p + 4;
                                        head_end = Some(he);
                                        let hd =
                                            String::from_utf8_lossy(&raw[..he]).into_owned();
                                        let status_line = hd.lines().next().unwrap_or("");
                                        let mut it = status_line.split_whitespace();
                                        let _ver = it.next();
                                        let code_s = it.next().unwrap_or("");
                                        match code_s.parse::<u16>() {
                                            Err(_) => {
                                                failure =
                                                    Some(NetError::BadStatusLine);
                                                Phase::Done
                                            }
                                            Ok(c) => {
                                                code = c;
                                                let lower = hd.to_ascii_lowercase();
                                                chunked = lower
                                                    .contains("transfer-encoding:")
                                                    && lower.contains("chunked");
                                                content_length = header_usize(&lower, "content-length");
                                                if code >= 400 {
                                                    Phase::Done
                                                } else {
                                                    Phase::ReadBody
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                failure = Some(NetError::NoHead(py_err_name(&e)));
                                Phase::Done
                            }
                        }
                    }
                }
            }
            Phase::ReadBody => {
                let he = head_end.unwrap_or(0);
                let have = raw.len().saturating_sub(he);
                // A declared Content-Length ends the body exactly where urllib
                // would stop reading it. Without this, a keep-alive server (the
                // A keep-alive login page answers `connection: keep-alive` and
                // never closes) burns the whole deadline and is reported as a
                // timeout instead of a 200.
                let declared_done = match content_length {
                    Some(cl) => have >= cl,
                    None => false,
                };
                if declared_done || have >= max_body {
                    Phase::Done
                } else {
                    let s = match stream.as_mut() {
                        Some(s) => s,
                        None => {
                            return Fetch {
                                outcome: Outcome::Net(NetError::Socket("URLError")),
                                ms: dl.elapsed_ms(),
                            }
                        }
                    };
                    match dl.remaining() {
                        None => Phase::Done, // keep what we have
                        Some(rem) => {
                            let _ = s.set_read_timeout(Some(rem));
                            match s.read(&mut tmp) {
                                Ok(0) => Phase::Done,
                                Ok(n) => {
                                    raw.extend_from_slice(&tmp[..n]);
                                    Phase::ReadBody
                                }
                                // urllib surfaces a mid-body reset as an error
                                Err(e) => {
                                    failure = Some(NetError::NoHead(py_err_name(&e)));
                                    Phase::Done
                                }
                            }
                        }
                    }
                }
            }
            Phase::Done => break,
        };
    }

    let ms = dl.elapsed_ms();
    if let Some(e) = failure {
        return Fetch { outcome: Outcome::Net(e), ms };
    }
    if code >= 400 {
        return Fetch { outcome: Outcome::Client { code }, ms };
    }
    let he = head_end.unwrap_or(raw.len());
    let body_raw = &raw[he.min(raw.len())..];
    let bytes: Vec<u8> = if chunked {
        let mut d: Vec<u8> = Vec::with_capacity(max_body.min(262144));
        dechunk(body_raw, &mut d, max_body);
        d
    } else {
        body_raw[..max_body.min(body_raw.len())].to_vec()
    };
    Fetch {
        outcome: Outcome::Ok {
            code,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        },
        ms,
    }
}

// ---------------------------------------------------------------- health

/// The result of a liveness probe, as a state.
#[derive(Debug)]
pub enum Health {
    Up {
        latency_ms: f64,
    },
    Down {
        latency_ms: f64,
        http_status: Option<u16>,
        error: Option<String>,
    },
}

impl Health {
    pub fn is_up(&self) -> bool {
        match self {
            Health::Up { .. } => true,
            Health::Down { .. } => false,
        }
    }
    pub fn http_status(&self) -> Option<u16> {
        match self {
            Health::Up { .. } => Some(200),
            Health::Down { http_status, .. } => *http_status,
        }
    }
    pub fn error(&self) -> Option<&str> {
        match self {
            Health::Up { .. } => None,
            Health::Down { error, .. } => error.as_deref(),
        }
    }
    pub fn latency_ms(&self) -> f64 {
        match self {
            Health::Up { latency_ms } => *latency_ms,
            Health::Down { latency_ms, .. } => *latency_ms,
        }
    }
}

/// hlab's _probe(): only HTTP 200 is up, an HTTP error is named `http N`.
pub fn probe(port: u16, path: &str, timeout_s: f64) -> Health {
    let f = fetch(port, path, timeout_s, 64);
    let ms = crate::util::py_round(f.ms, 2);
    match f.outcome {
        Outcome::Ok { code, body } => {
            let _ = body;
            if code == 200 {
                Health::Up { latency_ms: ms }
            } else {
                Health::Down {
                    latency_ms: ms,
                    http_status: Some(code),
                    error: None,
                }
            }
        }
        Outcome::Client { code } => Health::Down {
            latency_ms: ms,
            http_status: Some(code),
            error: Some(format!("http {}", code)),
        },
        Outcome::Net(e) => Health::Down {
            latency_ms: ms,
            http_status: None,
            error: Some(e.name().to_string()),
        },
    }
}
