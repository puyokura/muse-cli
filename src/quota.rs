use serde_json::Value;

pub fn summarize(value: &Value) -> String {
    let get = |path: &[&str]| -> Option<&Value> {
        let mut current = value;
        for key in path {
            current = current.get(key)?;
        }
        Some(current)
    };
    let text = |path: &[&str]| -> String {
        match get(path) {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::Bool(b)) => b.to_string(),
            Some(Value::Null) | None => "-".to_string(),
            Some(other) => other.to_string(),
        }
    };

    let mut lines = Vec::new();
    lines.push(format!(
        "tier            {} ({})",
        text(&["tier", "name"]),
        text(&["tier", "tier_code"])
    ));
    lines.push(format!(
        "subscription    {} paid={} status={}",
        text(&["subscription_type"]),
        get(&["tier", "is_paid"])
            .and_then(Value::as_bool)
            .map(|b| b.to_string())
            .unwrap_or_else(|| "-".to_string()),
        text(&["status_subtitle"])
    ));

    let percent = get(&["usage", "percent_used"])
        .and_then(Value::as_i64)
        .map(|p| format!("{p}%"))
        .unwrap_or_else(|| "-".to_string());
    lines.push(format!(
        "usage           {} of {}  state={} status={}",
        percent,
        text(&["usage_row_label"]),
        text(&["usage", "state"]),
        text(&["usage", "quota_status"])
    ));

    let reset = get(&["usage", "resets_at"])
        .and_then(Value::as_i64)
        .map(format_unix_seconds)
        .unwrap_or_else(|| "-".to_string());
    lines.push(format!("resets_at       {reset}"));

    if let Some(bp) = get(&["usage", "overspend_basis_points"]).and_then(Value::as_i64) {
        lines.push(format!("overspend       {bp} basis points"));
    }

    let topup = get(&["topup_balance"])
        .and_then(Value::as_i64)
        .map(format_thousands)
        .unwrap_or_else(|| "-".to_string());
    let total = get(&["topup_total"])
        .and_then(Value::as_i64)
        .map(format_thousands)
        .unwrap_or_else(|| "-".to_string());
    lines.push(format!(
        "topup           {topup} / {total}  {}  eligible={}",
        text(&["topup_row_value_label"]),
        text(&["topup_eligible"])
    ));

    lines.push(format!(
        "catalog         upgrade_eligible={} invite_reward={} cta={}",
        text(&["upgrade_eligible"]),
        text(&["invite_reward_eligible"]),
        text(&["entry_point_cta_label"])
    ));

    lines.join("\n")
}

pub fn format_unix_seconds(seconds: i64) -> String {
    if seconds <= 0 {
        return "-".to_string();
    }

    let days = seconds / 86_400;
    let mut remaining_year = days;
    let mut year = 1970i64;
    loop {
        let leap = is_leap(year);
        let length = if leap { 366 } else { 365 };
        if remaining_year < length {
            break;
        }
        remaining_year -= length;
        year += 1;
    }
    let month_lengths = if is_leap(year) {
        [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    } else {
        [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    };
    let mut month = 0usize;
    while month < 12 && remaining_year >= month_lengths[month] {
        remaining_year -= month_lengths[month];
        month += 1;
    }
    let day = remaining_year + 1;
    let second_of_day = seconds % 86_400;
    format!(
        "{year}-{:02}-{:02} {:02}:{:02}:{:02}Z",
        month + 1,
        day,
        second_of_day / 3600,
        (second_of_day % 3600) / 60,
        second_of_day % 60
    )
}

fn is_leap(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

pub fn format_thousands(value: i64) -> String {
    let negative = value < 0;
    let digits = value.abs().to_string();
    let mut out = String::new();
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    if negative {
        format!("-{out}")
    } else {
        out
    }
}
