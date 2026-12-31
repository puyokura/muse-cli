//! `muse peers` — the other Muses this one is connected to.
//!
//! `/api/peers` answers the network view: each entry carries a relationship
//! status, a trust preset, a display name and a last-activity snippet. The CLI
//! had no way to see it, so the only place the network was visible was the app.

use serde_json::Value;

/// Keys that may hold the array of peers, in the order worth trying.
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

/// Terminal columns a string occupies. East Asian characters are two wide, so
/// counting code points misaligns a row that contains a Japanese name.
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

/// One block per peer: a padded header row, then the last activity verbatim.
///
/// Nothing is dropped for being unknown and nothing is truncated: a snippet is
/// the peer's own sentence, so it goes on its own line in full.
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

#[cfg(test)]
mod extra_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn invites_report_their_state() {
        let value = json!({ "invites": [
            { "kind": "connection", "offered_preset": "restricted", "recipient_name": "Ann" },
            { "kind": "connection", "offered_preset": "restricted", "revoked_at_ms": 5 },
            { "kind": "connection", "offered_preset": "restricted", "claimed_at_ms": 7 }
        ]});
        let text = render_invites(&value);
        assert!(text.contains("open"), "{text}");
        assert!(text.contains("revoked"), "{text}");
        assert!(text.contains("claimed"), "{text}");
    }

    #[test]
    fn an_empty_inbox_says_so() {
        assert_eq!(render_inbox(&json!({"items": []})), "no pending requests");
    }

    #[test]
    fn inbox_falls_back_to_json_when_it_is_not_a_list() {
        let text = render_inbox(&json!({"ok": true}));
        assert!(text.contains("\"ok\""), "{text}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn renders_the_items_envelope() {
        let value = json!({ "items": [
            { "display_name": "muh lee", "agent_name": "Clio", "status": "verified",
              "trust_preset": "restricted",
              "last_activity": { "snippet": "ありがとう" } },
            { "display_name": "Muse", "status": "pending" }
        ]});
        let table = render_table(&value);
        assert!(table.contains("muh lee (Clio)"), "{table}");
        assert!(table.contains("verified"), "{table}");
        // header + one row per peer + one snippet line for the peer that has one
        assert_eq!(table.lines().count(), 4, "{table}");
        assert!(table.contains("ありがとう"), "{table}");
    }

    #[test]
    fn a_peer_without_a_status_still_prints() {
        let value = json!([{ "agent_name": "Only" }]);
        let table = render_table(&value);
        assert!(table.contains("Only"), "{table}");
        assert!(table.contains("-"), "{table}");
    }

    #[test]
    fn an_empty_list_says_so() {
        assert_eq!(render_table(&json!({ "items": [] })), "no peers");
    }

    #[test]
    fn a_non_list_payload_falls_back_to_json() {
        let value = json!({ "ok": true });
        let rendered = render_table(&value);
        assert!(rendered.contains("\"ok\""), "{rendered}");
    }
}

/// Invites this Muse has issued: who was offered, which preset, and whether it
/// is still open. Revoked and expired invites stay in the list, so the state is
/// printed rather than filtered.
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

/// Requests waiting for an answer. The envelope is `items`, and each entry
/// carries the asking Muse and what it wants.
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
