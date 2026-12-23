//! Hand-written error enum for `agent-shim-net`.

use std::fmt;
use std::io;

use crate::dns::DnsError;

/// Errors raised across X.509 issuance, TLS setup, DNS lookup, TCP/TLS dial,
/// HTTP transport, and CONNECT proxy setup.
#[derive(Debug)]
pub enum NetError {
    X509(String),
    Tls(String),
    Io(io::Error),
    Dns(String),
    Dial(String),
    /// A connect that failed with the error code Node reports for it, which the reasons the probes hand to `doctor` and `check` lead with.
    Connect {
        code: &'static str,
        message: String,
    },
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
            Self::Dial(msg) | Self::Connect { message: msg, .. } => write!(f, "{msg}"),
            Self::Http(msg) => write!(f, "{msg}"),
            Self::InvalidInput(msg) => write!(f, "{msg}"),
        }
    }
}

impl NetError {
    /// The reason a probe reports for this failure: the error code, then the message, as Node's error is described when it has a code.
    #[must_use]
    pub fn probe_reason(&self) -> String {
        match self {
            Self::Connect { code, message } => format!("{code}: {message}"),
            other => other.to_string(),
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

impl From<DnsError> for NetError {
    fn from(err: DnsError) -> Self {
        match err.code() {
            Some(code) => Self::Connect {
                code,
                message: err.to_string(),
            },
            None => Self::Dns(err.to_string()),
        }
    }
}

impl From<io::Error> for NetError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}
