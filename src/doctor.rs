use crate::client::MuseClient;
use anyhow::Result;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Ok,
    Warn,
    Fail,
    Skip,
}

impl Status {
    fn label(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Warn => "warn",
            Status::Fail => "fail",
            Status::Skip => "skip",
        }
    }

    fn is_failure(self) -> bool {
        matches!(self, Status::Fail)
    }
}

pub struct Check {
    pub name: &'static str,
    pub status: Status,
    pub detail: String,
}

impl Check {
    fn new(name: &'static str, status: Status, detail: impl Into<String>) -> Self {
        Self {
            name,
            status,
            detail: detail.into(),
        }
    }
}

pub struct Report {
    pub checks: Vec<Check>,
}

impl Report {
    pub fn failed(&self) -> bool {
        self.checks.iter().any(|check| check.status.is_failure())
    }

    pub fn to_json(&self) -> Value {
        let checks: Vec<Value> = self
            .checks
            .iter()
            .map(|check| {
                json!({
                    "name": check.name,
                    "status": check.status.label(),
                    "detail": check.detail,
                })
            })
            .collect();

        let mut counts = json!({"ok": 0, "warn": 0, "fail": 0, "skip": 0});
        for check in &self.checks {
            let key = check.status.label();
            let next = counts[key].as_u64().unwrap_or(0) + 1;
            counts[key] = json!(next);
        }
        json!({
            "ok": !self.failed(),
            "counts": counts,
            "checks": checks,
        })
    }

    pub fn to_text(&self) -> String {
        let width = self
            .checks
            .iter()
            .map(|check| check.name.len())
            .max()
            .unwrap_or(0);
        self.checks
            .iter()
            .map(|check| {
                format!(
                    "{:<width$}  {:<4}  {}",
                    check.name,
                    check.status.label(),
                    check.detail,
                    width = width
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Origin {
    pub state_from_flag: bool,
}

pub async fn diagnose(client: &Arc<MuseClient>, live: bool, origin: Origin) -> Result<Report> {
    let mut checks = Vec::new();

    checks.push(check_state_file(client.state_path()));

    checks.push(check_state_source(
        client.state_path(),
        origin.state_from_flag,
    ));
    checks.push(check_device_id(client.state_path()));

    let auth = {
        let mut http = client.http_mut().await;
        http.auth_check().await
    };
    checks.push(match &auth {
        Ok(value) => {
            let signed_in = value.get("ok").and_then(Value::as_bool).unwrap_or(false);
            let outcome = value.get("outcome").and_then(Value::as_str).unwrap_or("-");
            let viewer = value
                .get("viewer_id")
                .and_then(Value::as_str)
                .unwrap_or("-");
            if signed_in {
                Check::new("auth", Status::Ok, format!("{outcome}, viewer {viewer}"))
            } else {
                Check::new(
                    "auth",
                    Status::Fail,
                    format!("not signed in ({outcome}); run `muse login`"),
                )
            }
        }
        Err(err) => Check::new(
            "auth",
            Status::Fail,
            format!("auth_check failed: {err}; run `muse login`"),
        ),
    });

    if !live {
        checks.push(Check::new(
            "gateway",
            Status::Skip,
            "not checked (pass --live)",
        ));
        return Ok(Report { checks });
    }

    checks.push(match client.ping().await {
        Ok(value) => {
            let ts = value
                .get("server_ts_ms")
                .and_then(Value::as_i64)
                .map(|ms| ms.to_string())
                .unwrap_or_else(|| "-".to_string());
            Check::new("gateway", Status::Ok, format!("ping ok, server_ts_ms {ts}"))
        }
        Err(err) => Check::new(
            "gateway",
            Status::Fail,
            format!("{err}  (every tool goes through this)"),
        ),
    });

    if client.ping().await.is_ok() {
        checks.push(match client.model().await {
            Ok(value) => {
                let name = value
                    .get("default_model")
                    .and_then(Value::as_str)
                    .or_else(|| value.get("model").and_then(Value::as_str))
                    .unwrap_or("unknown");
                let count = value
                    .get("available_models")
                    .and_then(Value::as_array)
                    .map(|rows| rows.len())
                    .unwrap_or(0);
                Check::new("model", Status::Ok, format!("{name} ({count} available)"))
            }
            Err(err) => Check::new("model", Status::Warn, format!("{err}")),
        });
        checks.push(match client.sessions().await {
            Ok(value) => {
                let count = value
                    .get("sessions")
                    .and_then(Value::as_array)
                    .map(|rows| rows.len())
                    .unwrap_or(0);
                Check::new(
                    "sessions",
                    Status::Ok,
                    format!("{count} conversations listed"),
                )
            }
            Err(err) => Check::new("sessions", Status::Warn, format!("{err}")),
        });
    } else {
        checks.push(Check::new(
            "model",
            Status::Skip,
            "skipped: the gateway is down",
        ));
        checks.push(Check::new(
            "sessions",
            Status::Skip,
            "skipped: the gateway is down",
        ));
    }

    Ok(Report { checks })
}

fn check_state_source(path: &Path, from_flag: bool) -> Check {
    check_state_source_with(path, from_flag, |name| std::env::var(name).ok())
}

fn check_state_source_with<F>(path: &Path, from_flag: bool, var: F) -> Check
where
    F: Fn(&str) -> Option<String>,
{
    if from_flag {
        return Check::new(
            "state from",
            Status::Ok,
            format!("--state={}", path.display()),
        );
    }

    for name in crate::http::STATE_ENV_VARS {
        if let Some(value) = var(name) {
            let detail = if value.trim().is_empty() {
                format!("{name} is set but empty")
            } else {
                format!("{name}={value}")
            };
            return Check::new("state from", Status::Ok, detail);
        }
    }
    Check::new(
        "state from",
        Status::Ok,
        format!(
            "default location ({} unset)",
            crate::http::STATE_ENV_VARS.join("/")
        ),
    )
}

fn check_state_file(path: &Path) -> Check {
    if !path.exists() {
        return Check::new(
            "state",
            Status::Fail,
            format!("{} does not exist; run `muse login`", path.display()),
        );
    }
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(err) => {
            return Check::new(
                "state",
                Status::Fail,
                format!("cannot stat {}: {err}", path.display()),
            )
        }
    };
    if metadata.len() == 0 {
        return Check::new(
            "state",
            Status::Fail,
            format!("{} is empty; run `muse login`", path.display()),
        );
    }
    let detail = format!("{} bytes at {}", metadata.len(), path.display());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = metadata.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Check::new(
                "state",
                Status::Warn,
                format!("{detail}, mode {mode:04o} is wider than 0600"),
            );
        }
        Check::new("state", Status::Ok, format!("{detail}, mode {mode:04o}"))
    }
    #[cfg(not(unix))]
    Check::new("state", Status::Ok, detail)
}

fn check_device_id(state_path: &Path) -> Check {
    let marker = state_path.with_file_name("device.json");
    match std::fs::read_to_string(&marker) {
        Ok(raw) => match serde_json::from_str::<Value>(&raw) {
            Ok(value) => {
                let id = value
                    .get("device_id")
                    .and_then(Value::as_str)
                    .unwrap_or("-");
                Check::new("device", Status::Ok, format!("present ({})", short(id)))
            }
            Err(err) => Check::new(
                "device",
                Status::Warn,
                format!("{} is not valid JSON: {err}", marker.display()),
            ),
        },
        Err(_) => Check::new(
            "device",
            Status::Warn,
            format!("{} missing; it is created on first use", marker.display()),
        ),
    }
}

fn short(id: &str) -> String {
    if id.len() > 12 {
        format!("{}…", &id[..8])
    } else {
        id.to_string()
    }
}
