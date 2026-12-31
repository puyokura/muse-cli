use crate::client::{AttachmentKind, MuseClient};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;

const THREAD_NAMESPACE: [u8; 16] = [
    0x6d, 0x75, 0x73, 0x65, 0x2d, 0x74, 0x68, 0x72, 0x65, 0x61, 0x64, 0x2d, 0x6e, 0x73, 0x00, 0x01,
];

pub fn thread_id(name: &str) -> String {
    use sha2::{Digest, Sha256};

    let trimmed = name.trim();
    let mut hasher = Sha256::new();
    hasher.update(THREAD_NAMESPACE);
    hasher.update(trimmed.as_bytes());
    let digest = hasher.finalize();

    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);

    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;

    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3],
        bytes[4], bytes[5],
        bytes[6], bytes[7],
        bytes[8], bytes[9],
        bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    )
}

#[derive(Debug, Clone)]
pub struct ThreadSummary {
    pub session_id: String,
    pub title: String,
    pub is_primary: bool,
    pub is_thread: bool,
    pub archived: bool,
    pub pinned: bool,
    pub updated_at_ms: i64,
    pub snippet: String,
}

fn opt_str(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn opt_bool(value: &Value, key: &str) -> bool {
    value.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn opt_i64(value: &Value, key: &str) -> i64 {
    value.get(key).and_then(Value::as_i64).unwrap_or_default()
}

pub fn parse_sessions(payload: &Value) -> Vec<ThreadSummary> {
    let array = payload
        .get("sessions")
        .and_then(Value::as_array)
        .or_else(|| payload.get("result")?.get("sessions")?.as_array());
    let Some(array) = array else {
        return Vec::new();
    };
    let mut rows: Vec<ThreadSummary> = array
        .iter()
        .map(|entry| ThreadSummary {
            session_id: opt_str(entry, "session_id"),
            title: opt_str(entry, "title"),
            is_primary: opt_bool(entry, "is_primary"),
            is_thread: opt_bool(entry, "is_thread"),
            archived: opt_bool(entry, "archived"),
            pinned: opt_bool(entry, "pinned"),
            updated_at_ms: opt_i64(entry, "updated_at_ms"),
            snippet: opt_str(entry, "snippet"),
        })
        .collect();
    rows.sort_by_key(|row| std::cmp::Reverse(row.updated_at_ms));
    rows
}

pub async fn find_by_name(client: &MuseClient, name: &str) -> Result<Option<ThreadSummary>> {
    let wanted = thread_id(name);
    let sessions = parse_sessions(&client.sessions().await?);
    Ok(sessions.into_iter().find(|row| row.session_id == wanted))
}

pub struct ResolvedThread {
    pub session_id: Option<String>,
    pub exists: bool,
    pub row: Option<ThreadSummary>,
}

pub fn clean_title(title: &str) -> String {
    let trimmed = title.trim();
    if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() > 2 {
        return trimmed[1..trimmed.len() - 1].to_string();
    }
    trimmed.to_string()
}

impl ResolvedThread {
    pub fn label(&self) -> String {
        if let Some(row) = &self.row {
            return clean_title(&row.title);
        }
        match &self.session_id {
            Some(id) => id[..id.len().min(8)].to_string(),
            None => "primary".to_string(),
        }
    }
}

pub async fn resolve(client: &MuseClient, name: Option<&str>) -> Result<ResolvedThread> {
    let Some(name) = name else {
        return Ok(ResolvedThread {
            session_id: None,
            exists: true,
            row: None,
        });
    };
    if name.trim().is_empty() {
        bail!("thread name must not be empty");
    }
    let id = thread_id(name);
    let sessions = parse_sessions(&client.sessions().await?);
    let row = sessions.into_iter().find(|entry| entry.session_id == id);

    let archived = if row.is_none() {
        parse_sessions(&client.archived_sessions().await?)
            .into_iter()
            .find(|entry| entry.session_id == id)
    } else {
        None
    };
    let exists = row.is_some() || archived.is_some();
    Ok(ResolvedThread {
        exists,
        row: row.or(archived),
        session_id: Some(id),
    })
}

pub async fn ensure(
    client: &MuseClient,
    name: &str,
    opening_prompt: Option<&str>,
    timeout: std::time::Duration,
) -> Result<ThreadSummary> {
    if let Some(existing) = find_by_name(client, name).await? {
        return Ok(existing);
    }
    let id = thread_id(name);
    let prompt = opening_prompt.map(str::to_string).unwrap_or_else(|| {
        format!("このスレッドは「{name}」専用です。以降はこのスレッドで作業します。")
    });

    let outcome = client
        .ask_and_wait(
            &prompt,
            Some(&id),
            &[],
            AttachmentKind::File,
            timeout,
            std::time::Duration::from_secs(2),
        )
        .await?;

    let _ = client
        .raw_rpc(
            "POST",
            "/api/session/rename",
            Some(json!({ "session_id": id, "title": format!("[{name}]") })),
        )
        .await;

    Ok(ThreadSummary {
        session_id: id,
        title: name.to_string(),
        is_primary: false,
        is_thread: true,
        archived: false,
        pinned: false,
        updated_at_ms: 0,
        snippet: outcome
            .reply
            .get("display_text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    })
}

pub fn summarise(rows: &[ThreadSummary]) -> Value {
    let primary: Vec<&ThreadSummary> = rows.iter().filter(|row| row.is_primary).collect();
    let threads: Vec<&ThreadSummary> = rows
        .iter()
        .filter(|row| !row.is_primary && row.is_thread)
        .collect();
    let other: Vec<&ThreadSummary> = rows
        .iter()
        .filter(|row| !row.is_primary && !row.is_thread)
        .collect();

    let render = |row: &ThreadSummary| {
        json!({
            "session_id": row.session_id,
            "title": row.title,
            "archived": row.archived,
            "pinned": row.pinned,
            "updated_at_ms": row.updated_at_ms,
            "snippet": row.snippet,
        })
    };

    json!({
        "primary": primary.iter().map(|row| render(row)).collect::<Vec<_>>(),
        "threads": threads.iter().map(|row| render(row)).collect::<Vec<_>>(),
        "other": other.iter().map(|row| render(row)).collect::<Vec<_>>(),
        "counts": {
            "primary": primary.len(),
            "threads": threads.len(),
            "other": other.len(),
        },
    })
}

pub fn name_index(rows: &[ThreadSummary]) -> BTreeMap<String, String> {
    rows.iter()
        .filter(|row| row.is_thread && !row.title.is_empty())
        .map(|row| (row.session_id.clone(), row.title.clone()))
        .collect()
}

pub fn validate_name(name: &str) -> Result<()> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        bail!("thread name must not be empty");
    }
    if trimmed.chars().count() > 64 {
        bail!("thread name is limited to 64 characters");
    }
    if trimmed.chars().any(|ch| ch == '\n' || ch == '\r') {
        bail!("thread name must be a single line");
    }
    Ok(())
}

pub fn normalise(name: Option<&str>) -> Result<Option<String>> {
    match name {
        None => Ok(None),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            validate_name(trimmed)?;
            Ok(Some(trimmed.to_string()))
        }
    }
}

pub fn missing_error(name: &str) -> anyhow::Error {
    anyhow!(
        "thread `{name}` has not been created yet; run `muse thread new {name}` first \
         (implicit creation is disabled so experiments never land in an unexpected place)"
    )
}
