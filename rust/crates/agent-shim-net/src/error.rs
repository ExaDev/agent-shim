//! Hand-written error enum for `agent-shim-net`.

use std::fmt;
use std::io;

/// Errors raised across X.509 issuance, TLS setup, DNS lookup, TCP/TLS dial,
/// HTTP transport, and CONNECT proxy setup.
#[derive(Debug)]
pub enum NetError {
    X509(String),
    Tls(String),
    Io(io::Error),
    Dns(String),
    Dial(String),
    Http(String),
    InvalidInput(String),
}

impl fmt::Display for NetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::X509(msg) => write!(f, "{msg}"),
            Self::Tls(msg) => write!(f, "{msg}"),
            Self::Io(err) => write!(f, "{err}"),
            Self::Dns(msg) => write!(f, "{msg}"),
            Self::Dial(msg) => write!(f, "{msg}"),
            Self::Http(msg) => write!(f, "{msg}"),
            Self::InvalidInput(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for NetError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for NetError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}
