use serde_json::{json, Value};
use std::collections::BTreeMap;

pub const TOKENS_PER_CREDIT: i64 = 25;

pub const COUNTERS: &[&str] = &[
    "total_input_tokens",
    "total_output_tokens",
    "session_input_tokens",
    "session_output_tokens",
    "session_subagent_input_tokens",
    "session_subagent_output_tokens",
    "session_aggregate_input_tokens",
    "session_aggregate_output_tokens",
    "context_used_tokens",
    "context_window_tokens",
    "context_available_tokens",
    "context_used_percent",
    "context_available_percent",
];

#[derive(Default)]
pub struct Status {
    pub text: BTreeMap<String, String>,

    pub numbers: BTreeMap<String, i64>,
}

impl Status {
    pub fn get(&self, key: &str) -> Option<i64> {
        self.numbers.get(key).copied()
    }
}

pub fn parse_status(reply: &str) -> Status {
    let mut status = Status::default();
    let mut last_key: Option<String> = None;
    for token in reply.split_whitespace() {
        match token.split_once('=') {
            Some((key, value)) => {
                let key = key.trim();
                if key.is_empty() {
                    continue;
                }
                match value.trim().parse::<i64>() {
                    Ok(number) => {
                        status.numbers.insert(key.to_string(), number);
                    }
                    Err(_) => {
                        status
                            .text
                            .insert(key.to_string(), value.trim().to_string());
                    }
                }
                last_key = Some(key.to_string());
            }
            None => {
                if let Some(key) = &last_key {
                    if let Some(existing) = status.text.get_mut(key) {
                        existing.push(' ');
                        existing.push_str(token);
                    }
                }
            }
        }
    }
    status
}

pub struct Quota {
    pub percent_used: Option<i64>,
    pub quota_status: Option<String>,
    pub resets_at: Option<i64>,
    pub tier: Option<String>,
    pub topup_balance: Option<i64>,
    pub topup_total: Option<i64>,
}

impl Quota {
    pub fn from_subscription(value: &Value) -> Self {
        let text = |path: &[&str]| -> Option<String> {
            let mut current = value;
            for key in path {
                current = current.get(key)?;
            }
            current.as_str().map(str::to_string)
        };
        let number = |path: &[&str]| -> Option<i64> {
            let mut current = value;
            for key in path {
                current = current.get(key)?;
            }
            current.as_i64()
        };
        Self {
            percent_used: number(&["usage", "percent_used"]),
            quota_status: text(&["usage", "quota_status"]),
            resets_at: number(&["usage", "resets_at"]),
            tier: text(&["tier", "name"]),
            topup_balance: number(&["topup_balance"]),
            topup_total: number(&["topup_total"]),
        }
    }
}

fn grouped(value: i64) -> String {
    crate::quota::format_thousands(value)
}

pub fn credits_from_tokens(tokens: i64) -> String {
    let negative = tokens < 0;
    let absolute = tokens.unsigned_abs();
    let whole = absolute / TOKENS_PER_CREDIT as u64;

    let fraction = ((absolute % TOKENS_PER_CREDIT as u64) * 100) / TOKENS_PER_CREDIT as u64;
    let formatted = format!(
        "{}.{fraction:02}",
        crate::quota::format_thousands(whole as i64)
    );
    if negative {
        format!("-{formatted}")
    } else {
        formatted
    }
}

pub fn summarize(status: &Status, quota: &Quota) -> String {
    let model = status
        .text
        .get("model")
        .cloned()
        .unwrap_or_else(|| "-".into());
    let mut lines = Vec::new();
    lines.push(format!("model           {model}"));

    let total_in = status.get("total_input_tokens");
    let total_out = status.get("total_output_tokens");
    lines.push(format!(
        "lifetime        in {}  out {}  (account, all sessions)",
        total_in.map(grouped).unwrap_or_else(|| "-".into()),
        total_out.map(grouped).unwrap_or_else(|| "-".into())
    ));
    lines.push(format!(
        "  credits       in {}  out {}",
        total_in
            .map(credits_from_tokens)
            .unwrap_or_else(|| "-".into()),
        total_out
            .map(credits_from_tokens)
            .unwrap_or_else(|| "-".into())
    ));

    lines.push(format!(
        "session         in {}  out {}  (this conversation)",
        status
            .get("session_input_tokens")
            .map(grouped)
            .unwrap_or_else(|| "-".into()),
        status
            .get("session_output_tokens")
            .map(grouped)
            .unwrap_or_else(|| "-".into())
    ));
    lines.push(format!(
        "  credits       in {}  out {}",
        status
            .get("session_input_tokens")
            .map(credits_from_tokens)
            .unwrap_or_else(|| "-".into()),
        status
            .get("session_output_tokens")
            .map(credits_from_tokens)
            .unwrap_or_else(|| "-".into())
    ));

    let sub_in = status.get("session_subagent_input_tokens").unwrap_or(0);
    let sub_out = status.get("session_subagent_output_tokens").unwrap_or(0);
    lines.push(format!(
        "subagents       in {}  out {}",
        grouped(sub_in),
        grouped(sub_out)
    ));

    let agg_in = status.get("session_aggregate_input_tokens");
    let agg_out = status.get("session_aggregate_output_tokens");
    lines.push(format!(
        "aggregate       in {}  out {}  (session + subagents)",
        agg_in.map(grouped).unwrap_or_else(|| "-".into()),
        agg_out.map(grouped).unwrap_or_else(|| "-".into())
    ));

    let used = status.get("context_used_tokens");
    let window = status.get("context_window_tokens");
    let used_pct = status.get("context_used_percent");
    lines.push(format!(
        "context         used {} / {}  ({}%)",
        used.map(grouped).unwrap_or_else(|| "-".into()),
        window.map(grouped).unwrap_or_else(|| "-".into()),
        used_pct
            .map(|p| p.to_string())
            .unwrap_or_else(|| "-".into())
    ));
    lines.push(format!(
        "  credits       used {} of {}",
        used.map(credits_from_tokens).unwrap_or_else(|| "-".into()),
        window
            .map(credits_from_tokens)
            .unwrap_or_else(|| "-".into())
    ));

    let available = status.get("context_available_tokens");
    let available_pct = status.get("context_available_percent");
    lines.push(format!(
        "available       {}  ({}%)",
        available.map(grouped).unwrap_or_else(|| "-".into()),
        available_pct
            .map(|p| p.to_string())
            .unwrap_or_else(|| "-".into())
    ));

    let percent = quota
        .percent_used
        .map(|p| format!("{p}%"))
        .unwrap_or_else(|| "-".into());
    let reset = quota
        .resets_at
        .map(crate::quota::format_unix_seconds)
        .unwrap_or_else(|| "-".into());
    lines.push(format!(
        "quota           {} of {}  status {}  resets {}",
        percent,
        quota.tier.clone().unwrap_or_else(|| "-".into()),
        quota.quota_status.clone().unwrap_or_else(|| "-".into()),
        reset
    ));

    match (quota.topup_balance, quota.topup_total) {
        (Some(balance), Some(total)) => {
            let glide = TOKENS_PER_CREDIT;
            lines.push(format!(
                "topup           {} / {} credits  = {} / {} tokens ({glide}x)",
                grouped(balance),
                grouped(total),
                grouped(balance.saturating_mul(glide)),
                grouped(total.saturating_mul(glide))
            ));
        }
        _ => lines.push("topup           -".to_string()),
    }

    lines.push(format!(
        "note            counters are measured; credits are derived at {TOKENS_PER_CREDIT} \
         tokens/credit (the ratio the catalog packs use). The weekly cap is not \
         exposed, so the quota percentage has no token or credit equivalent"
    ));
    lines.join("\n")
}

pub fn to_json(status: &Status, quota: &Quota) -> Value {
    let mut counters = serde_json::Map::new();
    for key in COUNTERS {
        if let Some(value) = status.get(key) {
            counters.insert((*key).to_string(), json!(value));
        }
    }
    json!({
        "model": status.text.get("model").cloned(),
        "counters": counters,
        "quota": {
            "percent_used": quota.percent_used,
            "quota_status": quota.quota_status,
            "resets_at": quota.resets_at,
            "tier": quota.tier,
            "topup_balance_credits": quota.topup_balance,
            "topup_total_credits": quota.topup_total,
            "topup_balance_tokens": quota
                .topup_balance
                .map(|b| b.saturating_mul(TOKENS_PER_CREDIT)),
            "topup_total_tokens": quota
                .topup_total
                .map(|t| t.saturating_mul(TOKENS_PER_CREDIT)),
            "tokens_per_credit": TOKENS_PER_CREDIT,
        },
        "credits": {
            "per_credit": TOKENS_PER_CREDIT,
            "lifetime_input": status.get("total_input_tokens").map(credits_from_tokens),
            "lifetime_output": status.get("total_output_tokens").map(credits_from_tokens),
            "session_input": status.get("session_input_tokens").map(credits_from_tokens),
            "session_output": status.get("session_output_tokens").map(credits_from_tokens),
            "context_used": status.get("context_used_tokens").map(credits_from_tokens),
            "context_window": status.get("context_window_tokens").map(credits_from_tokens),
        },
        "derived": [
            "topup_balance_tokens",
            "topup_total_tokens",
            "credits.*",
        ],
        "not_available": "the tier's weekly token cap is not exposed by the API",
    })
}
