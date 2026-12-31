use crate::exit;
use anyhow::{bail, Result};
use serde_json::{json, Value};

pub const APPROVAL_FIELDS: [&str; 14] = [
    "approval_id",
    "status",
    "policy_subject",
    "binary_path",
    "host",
    "port",
    "path",
    "method",
    "decision",
    "decision_reason",
    "decision_options",
    "reason",
    "requested_at_ms",
    "request_expires_at_ms",
];

pub fn compact_approval(entry: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for name in APPROVAL_FIELDS {
        if let Some(value) = entry.get(name) {
            out.insert(name.to_string(), value.clone());
        }
    }
    Value::Object(out)
}

pub const DECISIONS: [&str; 7] = [
    "allow_once",
    "allow_session",
    "allow_today",
    "allow_always",
    "auto_allow",
    "deny",
    "deny_always",
];

pub fn is_passive_decision(decision: &str) -> bool {
    matches!(decision, "allow_once" | "deny")
}

pub fn bulk_needs_confirm(decision: &str, subjects: &[String]) -> bool {
    !is_passive_decision(decision) || subjects.is_empty()
}

pub fn validate_decision(decision: &str) -> Result<()> {
    if DECISIONS.contains(&decision) {
        return Ok(());
    }
    bail!(
        "unknown decision `{decision}`; expected one of {}",
        DECISIONS.join(", ")
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BulkTarget {
    pub approval_id: String,
    pub policy_subject: String,
}

pub fn count_unusable_pending(snapshot: &Value) -> usize {
    let pending: Vec<Value> = ["pending", "pending_approvals"]
        .iter()
        .find_map(|key| snapshot.get(key).and_then(Value::as_array))
        .cloned()
        .unwrap_or_default();
    pending
        .iter()
        .filter(|entry| entry.get("approval_id").and_then(Value::as_str).is_none())
        .count()
}

pub fn select_pending(snapshot: &Value, subjects: &[String]) -> Vec<BulkTarget> {
    let pending: Vec<Value> = ["pending", "pending_approvals"]
        .iter()
        .find_map(|key| snapshot.get(key).and_then(Value::as_array))
        .cloned()
        .unwrap_or_default();
    pending
        .iter()
        .filter_map(|entry| {
            let approval_id = entry.get("approval_id").and_then(Value::as_str)?;
            let policy_subject = entry
                .get("policy_subject")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !subjects.is_empty() && !subjects.iter().any(|want| want == &policy_subject) {
                return None;
            }
            Some(BulkTarget {
                approval_id: approval_id.to_string(),
                policy_subject,
            })
        })
        .collect()
}

pub fn bulk_breakdown(targets: &[BulkTarget]) -> Value {
    let mut counts = serde_json::Map::new();
    for target in targets {
        let key = if target.policy_subject.is_empty() {
            "(none)".to_string()
        } else {
            target.policy_subject.clone()
        };
        let next = counts.get(&key).and_then(Value::as_u64).unwrap_or(0) + 1;
        counts.insert(key, json!(next));
    }
    Value::Object(counts)
}

pub fn bulk_decisions(targets: &[BulkTarget], decision: &str) -> Value {
    Value::Array(
        targets
            .iter()
            .map(|target| json!({ "approval_id": target.approval_id, "decision": decision }))
            .collect(),
    )
}

pub fn decide_summary(result: &Value) -> Value {
    let results = result
        .get("results")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let rows: Vec<Value> = results
        .iter()
        .map(|row| {
            json!({
                "approval_id": row.get("approval_id").cloned().unwrap_or(Value::Null),
                "success": row.get("success").cloned().unwrap_or(Value::Null),
                "error": row.get("error").cloned().unwrap_or(Value::Null),
                "decision": row
                    .get("approval")
                    .and_then(|approval| approval.get("decision"))
                    .cloned()
                    .unwrap_or(Value::Null),
                "decision_reason": row
                    .get("approval")
                    .and_then(|approval| approval.get("decision_reason"))
                    .cloned()
                    .unwrap_or(Value::Null),
            })
        })
        .collect();
    let succeeded = rows
        .iter()
        .filter(|row| row.get("success").and_then(Value::as_bool) == Some(true))
        .count();
    json!({
        "attempted": rows.len(),
        "decided": succeeded,
        "failed": rows.len() - succeeded,
        "results": rows,
    })
}

pub fn ensure_all_decided(summary: &Value) -> Result<()> {
    let failed = summary.get("failed").and_then(Value::as_u64).unwrap_or(0);
    if failed == 0 {
        return Ok(());
    }
    Err(exit::partial(format!(
        "{failed} of {} approvals were not decided; the summary above lists which, and \
         re-running would re-apply the ones that did succeed",
        summary
            .get("attempted")
            .and_then(Value::as_u64)
            .unwrap_or(0)
    )))
}
