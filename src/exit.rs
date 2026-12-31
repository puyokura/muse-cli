//! Exit-code classes and the machine-readable error envelope.
//!
//! Every command accepts `--json`. A successful run writes one JSON value to
//! stdout; a failed run with `--json` writes one error object to stderr and
//! exits with the class below. Without `--json`, errors keep the human
//! `Error: ...` form on stderr.
//!
//! Untagged errors are treated as usage/validation errors, because that is what
//! most error sites in this CLI are. The remote, transport, authentication,
//! local-I/O, and partial-outcome sites tag themselves explicitly, and errors
//! that carry an I/O or reqwest source are recognised even when untagged.

use anyhow::Error;
use serde_json::{json, Value};
use std::fmt;

pub const EXIT_OK: i32 = 0;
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

/// A failure that only changes the exit status, without adding an error line.
///
/// `muse doctor` already wrote its report (including `ok: false`) to stdout;
/// printing a second error object would duplicate the diagnosis.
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
    tagged(Kind::Auth, message)
}

pub fn api(message: impl Into<String>) -> Error {
    tagged(Kind::Api, message)
}

pub fn network(message: impl Into<String>) -> Error {
    tagged(Kind::Network, message)
}

pub fn partial(message: impl Into<String>) -> Error {
    tagged(Kind::Partial, message)
}

/// Classify an HTTP error response. Only 401 means the caller needs to
/// authenticate again; 403 is a permission/route refusal that logging in will
/// not fix, so it stays in the API class.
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

/// Decide the exit class for an error.
///
/// Walk the whole context chain so `.context("...")` around a classified error
/// keeps the inner class. Transport and I/O sources are recognised even when
/// the construction site did not tag them; anything else is a usage error.
pub fn classify(err: &Error) -> Kind {
    for cause in err.chain() {
        if let Some(classified) = cause.downcast_ref::<Classified>() {
            return classified.kind;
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

/// Whether the raw arguments asked for JSON output.
///
/// Checked before parsing so a parse failure can still produce the JSON error
/// envelope the caller asked for.
pub fn wants_json(raw: &[String]) -> bool {
    raw.iter()
        .any(|arg| arg == "--json" || arg.starts_with("--json="))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_match_the_documented_table() {
        assert_eq!(Kind::Local.exit_code(), 1);
        assert_eq!(Kind::Usage.exit_code(), 2);
        assert_eq!(Kind::Auth.exit_code(), 3);
        assert_eq!(Kind::Api.exit_code(), 4);
        assert_eq!(Kind::Network.exit_code(), 5);
        assert_eq!(Kind::Partial.exit_code(), 6);
    }

    #[test]
    fn a_tagged_error_keeps_its_class_through_context() {
        let err = api("remote failed").context("while fetching");
        assert_eq!(classify(&err), Kind::Api);
    }

    #[test]
    fn an_io_error_is_local_without_a_tag() {
        let err: Error = std::io::Error::new(std::io::ErrorKind::NotFound, "missing").into();
        assert_eq!(classify(&err), Kind::Local);
    }

    #[test]
    fn http_401_is_auth_and_other_statuses_are_api() {
        assert_eq!(classify(&http_status(401, "unauthorized")), Kind::Auth);
        assert_eq!(classify(&http_status(404, "not found")), Kind::Api);
        assert_eq!(classify(&http_status(403, "forbidden")), Kind::Api);
    }

    #[test]
    fn error_json_carries_code_message_and_exit_status() {
        let value = error_json(Kind::Partial, "one row failed");
        assert_eq!(value["ok"], json!(false));
        assert_eq!(value["error"]["code"], json!("partial"));
        assert_eq!(value["error"]["message"], json!("one row failed"));
        assert_eq!(value["error"]["exit_code"], json!(6));
    }

    #[test]
    fn a_silent_exit_reports_its_code() {
        let err = silent(EXIT_LOCAL);
        assert_eq!(silent_code(&err), Some(EXIT_LOCAL));
    }

    #[test]
    fn json_mode_is_detected_before_parsing() {
        let args = vec![
            "muse".to_string(),
            "status".to_string(),
            "--json".to_string(),
        ];
        assert!(wants_json(&args));
        let args = vec!["muse".to_string(), "--json=1".to_string()];
        assert!(wants_json(&args));
        let args = vec!["muse".to_string(), "status".to_string()];
        assert!(!wants_json(&args));
    }
}
