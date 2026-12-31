use crate::error::{ApiError, AuthError, TransportError};
use anyhow::Error;
use serde_json::{json, Value};
use std::fmt;

pub const EXIT_LOCAL: i32 = 1;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_AUTH: i32 = 3;
pub const EXIT_API: i32 = 4;
pub const EXIT_NETWORK: i32 = 5;
pub const EXIT_PARTIAL: i32 = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Local,
    Usage,
    Auth,
    Api,
    Network,
    Partial,
}

impl Kind {
    pub fn code(self) -> &'static str {
        match self {
            Kind::Local => "local",
            Kind::Usage => "usage",
            Kind::Auth => "auth",
            Kind::Api => "api",
            Kind::Network => "network",
            Kind::Partial => "partial",
        }
    }

    pub fn exit_code(self) -> i32 {
        match self {
            Kind::Local => EXIT_LOCAL,
            Kind::Usage => EXIT_USAGE,
            Kind::Auth => EXIT_AUTH,
            Kind::Api => EXIT_API,
            Kind::Network => EXIT_NETWORK,
            Kind::Partial => EXIT_PARTIAL,
        }
    }
}

#[derive(Debug)]
struct Classified {
    kind: Kind,
    message: String,
}

impl fmt::Display for Classified {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Classified {}

#[derive(Debug)]
pub struct Silent {
    pub code: i32,
}

impl fmt::Display for Silent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "exit status {}", self.code)
    }
}

impl std::error::Error for Silent {}

fn tagged(kind: Kind, message: impl Into<String>) -> Error {
    Error::new(Classified {
        kind,
        message: message.into(),
    })
}

pub fn local(message: impl Into<String>) -> Error {
    tagged(Kind::Local, message)
}

pub fn auth(message: impl Into<String>) -> Error {
    Error::new(AuthError::new(message))
}

pub fn api(message: impl Into<String>) -> Error {
    Error::new(ApiError::new(message))
}

pub fn network(message: impl Into<String>) -> Error {
    Error::new(TransportError::connection(message))
}

pub fn closed(message: impl Into<String>) -> Error {
    Error::new(TransportError::closed(message))
}

pub fn partial(message: impl Into<String>) -> Error {
    tagged(Kind::Partial, message)
}

pub fn http_status(status: u32, message: impl Into<String>) -> Error {
    if status == 401 {
        auth(message)
    } else {
        api(message)
    }
}

pub fn silent(code: i32) -> Error {
    Error::new(Silent { code })
}

pub fn silent_code(err: &Error) -> Option<i32> {
    err.downcast_ref::<Silent>().map(|silent| silent.code)
}

pub fn classify(err: &Error) -> Kind {
    for cause in err.chain() {
        if let Some(classified) = cause.downcast_ref::<Classified>() {
            return classified.kind;
        }
        if cause.downcast_ref::<AuthError>().is_some() {
            return Kind::Auth;
        }
        if cause.downcast_ref::<ApiError>().is_some() {
            return Kind::Api;
        }
        if cause.downcast_ref::<TransportError>().is_some() {
            return Kind::Network;
        }
    }
    for cause in err.chain() {
        if cause.downcast_ref::<reqwest::Error>().is_some() {
            return Kind::Network;
        }
        if cause.downcast_ref::<std::io::Error>().is_some() {
            return Kind::Local;
        }
    }
    Kind::Usage
}

pub fn error_json(kind: Kind, message: impl Into<String>) -> Value {
    json!({
        "ok": false,
        "error": {
            "code": kind.code(),
            "message": message.into(),
            "exit_code": kind.exit_code(),
        }
    })
}

pub fn wants_json(raw: &[String]) -> bool {
    for arg in raw {
        if arg == "--" {
            break;
        }
        if arg == "--json" || arg.starts_with("--json=") {
            return true;
        }
    }
    false
}
