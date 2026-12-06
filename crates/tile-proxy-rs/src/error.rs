use std::fmt;

/// Mirrors the PHP exception classes that decide the HTTP status in
/// `HttpResponse::sendRequest()`.
#[derive(Debug, Clone, PartialEq)]
pub enum ProxyError {
    /// `UserException` → `400 Bad Request` with the message as body.
    User(String),
    /// Any other `Throwable` → `500 Internal Server Error`, empty body.
    Runtime(String),
    /// Route PHP serves but this Rust companion deliberately does not (501).
    NotImplemented(String),
    /// Internal: the lock-free fast path hit something that needs a write
    /// (upstream fetch / cache checkpoint) and must re-run under the lock.
    NeedsLock,
}

impl ProxyError {
    pub fn user(msg: impl Into<String>) -> Self {
        ProxyError::User(msg.into())
    }
    pub fn runtime(msg: impl Into<String>) -> Self {
        ProxyError::Runtime(msg.into())
    }
    pub fn status(&self) -> u16 {
        match self {
            ProxyError::User(_) => 400,
            ProxyError::Runtime(_) | ProxyError::NeedsLock => 500,
            ProxyError::NotImplemented(_) => 501,
        }
    }
}

impl fmt::Display for ProxyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProxyError::User(m) | ProxyError::Runtime(m) | ProxyError::NotImplemented(m) => {
                f.write_str(m)
            }
            ProxyError::NeedsLock => f.write_str("lock-free fast path needs the per-tile lock"),
        }
    }
}

impl std::error::Error for ProxyError {}

impl From<std::io::Error> for ProxyError {
    fn from(e: std::io::Error) -> Self {
        ProxyError::Runtime(e.to_string())
    }
}

pub type ProxyResult<T> = Result<T, ProxyError>;
