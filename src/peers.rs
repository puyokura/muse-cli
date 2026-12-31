use serde_json::Value;

const LIST_KEYS: [&str; 3] = ["items", "peers", "data"];

pub fn entries(value: &Value) -> Option<&Vec<Value>> {
    if let Some(array) = value.as_array() {
        return Some(array);
    }
    let object = value.as_object()?;
    for key in LIST_KEYS {
        if let Some(array) = object.get(key).and_then(Value::as_array) {
            return Some(array);
        }
    }
    object.values().find_map(|inner| {
        inner
            .as_array()
            .filter(|array| array.iter().any(Value::is_object) || array.is_empty())
    })
}

fn text<'a>(entry: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| entry.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn label(entry: &Value) -> String {
    let display = text(entry, &["display_name", "displayName", "name"]);
    let agent = text(entry, &["agent_name", "agentName"]);
    match (display, agent) {
        (Some(display), Some(agent)) => format!("{display} ({agent})"),
        (Some(display), None) => display.to_string(),
        (None, Some(agent)) => agent.to_string(),
        (None, None) => "-".to_string(),
    }
}

fn display_width(text: &str) -> usize {
    text.chars()
        .map(|ch| match ch as u32 {
            0x1100..=0x115F
            | 0x2E80..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1F64F
            | 0x1F900..=0x1F9FF
            | 0x20000..=0x3FFFD => 2,
            _ => 1,
        })
        .sum()
}

fn pad(text: &str, width: usize) -> String {
    let used = display_width(text);
    let mut out = text.to_string();
    for _ in used..width {
        out.push(' ');
    }
    out
}

fn last_activity(entry: &Value) -> Option<String> {
    let snippet = entry
        .get("last_activity")
        .and_then(|value| value.get("snippet"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())?;
    Some(snippet.to_string())
}

pub fn render_table(value: &Value) -> String {
    let Some(peers) = entries(value) else {
        return crate::cli::render(value);
    };
    if peers.is_empty() {
        return "no peers".to_string();
    }

    let rows: Vec<(String, String, String, Option<String>)> = peers
        .iter()
        .filter(|entry| entry.is_object())
        .map(|entry| {
            let status = text(entry, &["status"]).unwrap_or("-").to_string();
            let trust = text(entry, &["trust_preset", "trustPreset"])
                .unwrap_or("-")
                .to_string();
            (label(entry), status, trust, last_activity(entry))
        })
        .collect();

    if rows.is_empty() {
        return crate::cli::render(value);
    }

    let w_name = rows.iter().map(|r| display_width(&r.0)).max().unwrap_or(4);
    let w_status = rows.iter().map(|r| display_width(&r.1)).max().unwrap_or(6);
    let w_trust = rows.iter().map(|r| display_width(&r.2)).max().unwrap_or(5);

    let mut out = format!(
        "{}  {}  {}\n",
        pad("peer", w_name),
        pad("status", w_status),
        pad("trust", w_trust)
    );
    for (name, status, trust, last) in &rows {
        out.push_str(&format!(
            "{}  {}  {}\n",
            pad(name, w_name),
            pad(status, w_status),
            pad(trust, w_trust)
        ));
        if let Some(snippet) = last {
            out.push_str(&format!("  {snippet}\n"));
        }
    }
    out.trim_end().to_string()
}

pub fn render_invites(value: &Value) -> String {
    let Some(invites) = value
        .get("invites")
        .and_then(Value::as_array)
        .or_else(|| entries(value))
    else {
        return crate::cli::render(value);
    };
    if invites.is_empty() {
        return "no invites".to_string();
    }
    let mut out = format!(
        "{:<20}  {:<12}  {:<10}  {}\n",
        "kind", "preset", "state", "recipient"
    );
    for entry in invites.iter().filter(|entry| entry.is_object()) {
        let kind = text(entry, &["kind"]).unwrap_or("-");
        let preset = text(entry, &["offered_preset", "offeredPreset"]).unwrap_or("-");
        let recipient = text(
            entry,
            &["recipient_name", "recipient_account", "recipient_ref"],
        )
        .unwrap_or("-");
        let state = if entry.get("revoked_at_ms").and_then(Value::as_i64).is_some() {
            "revoked"
        } else if entry.get("claimed_at_ms").and_then(Value::as_i64).is_some() {
            "claimed"
        } else {
            "open"
        };
        out.push_str(&format!(
            "{}  {}  {}  {}\n",
            pad(kind, 20),
            pad(preset, 12),
            pad(state, 10),
            recipient
        ));
    }
    out.trim_end().to_string()
}

pub fn render_inbox(value: &Value) -> String {
    let Some(items) = entries(value) else {
        return crate::cli::render(value);
    };
    if items.is_empty() {
        return "no pending requests".to_string();
    }
    let mut out = format!("{:<28}  {:<12}  {}\n", "peer", "kind", "detail");
    for entry in items.iter().filter(|entry| entry.is_object()) {
        let who = label(entry);
        let kind = text(entry, &["kind", "type"]).unwrap_or("-");
        let detail = text(entry, &["message", "snippet", "label"]).unwrap_or("");
        out.push_str(&format!(
            "{}  {}  {}\n",
            pad(&who, 28),
            pad(kind, 12),
            detail
        ));
    }
    out.trim_end().to_string()
}
