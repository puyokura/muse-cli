use anyhow::{anyhow, bail, Result};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Read;

pub const GLOBAL_FLAGS: &[&str] = &["json", "state"];

pub const FLAG_SPECS: &[(&str, bool)] = &[
    ("json", false),
    ("state", true),
    ("thread", true),
    ("session", true),
    ("help", false),
    ("json-stdin", false),
    ("confirm", false),
    ("csrf", false),
    ("follow", false),
    ("no-wait", false),
    ("recursive", false),
    ("all", false),
    ("base64", false),
    ("stdin", false),
    ("verbose", false),
    ("pending-only", false),
    ("dry-run", false),
    ("live", false),
    ("list", false),
    ("start", true),
    ("finish", true),
    ("region", true),
    ("image", true),
    ("file", true),
    ("timeout", true),
    ("muse-session", true),
    ("dsh-session", true),
    ("dsh-model", true),
    ("poll", true),
    ("limit", true),
    ("interval", true),
    ("until-idle", true),
    ("count", true),
    ("offset", true),
    ("len", true),
    ("ext", true),
    ("preset", true),
    ("title", true),
    ("summary", true),
    ("description", true),
    ("status", true),
    ("emoji", true),
    ("momentum", true),
    ("method", true),
    ("out", true),
    ("body", true),
    ("json-file", true),
    ("set", true),
    ("subject", true),
];

pub const COMMAND_FLAGS: &[(&str, &[&str])] = &[
    ("status", &[]),
    ("ping", &[]),
    ("model", &[]),
    ("avatar", &[]),
    ("logout", &[]),
    ("tools", &[]),
    ("peers", &["confirm"]),
    ("experiences", &[]),
    ("login", &["start", "finish", "region"]),
    ("threads", &["all"]),
    ("thread", &["confirm"]),
    (
        "chat",
        &[
            "no-wait", "image", "file", "timeout", "stdin", "thread", "session",
        ],
    ),
    (
        "ask",
        &[
            "no-wait", "image", "file", "timeout", "stdin", "thread", "session",
        ],
    ),
    ("doctor", &["live"]),
    ("wake", &[]),
    ("quota", &[]),
    ("slash", &["list", "timeout", "thread", "session"]),
    ("usage", &["timeout", "thread", "session"]),
    (
        "relay",
        &[
            "muse-session",
            "dsh-session",
            "dsh-model",
            "image",
            "file",
            "timeout",
            "poll",
            "stdin",
            "thread",
            "session",
        ],
    ),
    (
        "history",
        &[
            "limit",
            "follow",
            "interval",
            "until-idle",
            "count",
            "thread",
            "session",
        ],
    ),
    ("cancel", &["thread", "session"]),
    (
        "fs",
        &[
            "recursive",
            "confirm",
            "offset",
            "len",
            "base64",
            "ext",
            "preset",
        ],
    ),
    (
        "goals",
        &[
            "all",
            "title",
            "summary",
            "description",
            "status",
            "emoji",
            "momentum",
            "confirm",
        ],
    ),
    ("settings", &[]),
    (
        "raw",
        &["method", "out", "timeout", "body", "json-file", "set"],
    ),
    ("rpc", &["body", "json-file", "set", "confirm"]),
    ("service", &["body", "json-file", "set", "confirm"]),
    (
        "approvals",
        &[
            "confirm",
            "limit",
            "verbose",
            "pending-only",
            "all",
            "subject",
            "dry-run",
        ],
    ),
    ("web", &["body", "csrf", "json-file", "set"]),
    ("call", &["body", "json-file", "set"]),
];

pub fn flag_takes_value(name: &str) -> bool {
    FLAG_SPECS
        .iter()
        .any(|(flag, takes_value)| *flag == name && *takes_value)
}

pub fn known_flags(command: &str) -> Option<Vec<&'static str>> {
    let (_, flags) = COMMAND_FLAGS.iter().find(|(name, _)| *name == command)?;
    let mut known: Vec<&'static str> = GLOBAL_FLAGS.to_vec();
    known.extend_from_slice(flags);
    known.sort_unstable();
    known.dedup();
    Some(known)
}

pub struct Args {
    pub positionals: Vec<String>,
    flags: BTreeMap<String, Vec<String>>,
    switches: Vec<String>,
}

impl Args {
    pub fn parse(raw: &[String]) -> Result<Self> {
        let mut positionals = Vec::new();
        let mut flags: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut switches = Vec::new();
        let mut index = 0usize;

        while index < raw.len() {
            let token = &raw[index];
            if token == "--" {
                positionals.extend(raw[index + 1..].iter().cloned());
                break;
            }
            if let Some(rest) = token.strip_prefix("--") {
                if let Some((name, value)) = rest.split_once('=') {
                    if name == "json" {
                        bail!(
                            "`--json` is an output switch and takes no value; use `--body` \
                             for a JSON request body"
                        );
                    }
                    flags
                        .entry(name.to_string())
                        .or_default()
                        .push(value.to_string());
                    index += 1;
                    continue;
                }

                let takes_value = if flag_takes_value(rest) {
                    raw.get(index + 1)
                        .is_some_and(|next| !next.starts_with("--"))
                } else {
                    false
                };
                if takes_value {
                    flags
                        .entry(rest.to_string())
                        .or_default()
                        .push(raw[index + 1].clone());
                    index += 2;
                } else {
                    switches.push(rest.to_string());
                    index += 1;
                }
                continue;
            }
            if let Some(rest) = token.strip_prefix('-') {
                if rest.len() == 1 {
                    switches.push(rest.to_string());
                    index += 1;
                    continue;
                }
            }
            positionals.push(token.clone());
            index += 1;
        }

        Ok(Self {
            positionals,
            flags,
            switches,
        })
    }

    pub fn supplied(&self) -> Vec<String> {
        let mut names: Vec<String> = self.flags.keys().cloned().collect();
        names.extend(self.switches.iter().cloned());
        names.sort();
        names.dedup();
        names
    }

    pub fn has(&self, name: &str) -> bool {
        self.switches.iter().any(|flag| flag == name) || self.flags.contains_key(name)
    }

    pub fn flag(&self, name: &str) -> Option<&str> {
        self.flags
            .get(name)
            .and_then(|values| values.last())
            .map(String::as_str)
    }

    pub fn flag_all(&self, name: &str) -> Vec<String> {
        self.flags.get(name).cloned().unwrap_or_default()
    }

    pub fn flag_u64(&self, name: &str) -> Result<Option<u64>> {
        match self.flag(name) {
            None => Ok(None),
            Some(raw) => raw.parse::<u64>().map(Some).map_err(|_| {
                anyhow::anyhow!("--{name} expects a non-negative integer, got `{raw}`")
            }),
        }
    }

    pub fn positional(&self, index: usize, label: &str) -> Result<String> {
        self.positionals
            .get(index)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("missing required argument <{label}>"))
    }

    pub fn positional_opt(&self, index: usize) -> Option<String> {
        self.positionals.get(index).cloned()
    }

    pub fn rest_joined(&self, index: usize) -> Option<String> {
        if self.positionals.len() <= index {
            return None;
        }
        Some(self.positionals[index..].join(" "))
    }
}

pub fn prompt_from_args(args: &Args, command: &str) -> Result<String> {
    let mut stdin = std::io::stdin().lock();
    prompt_from_reader(args, command, &mut stdin)
}

pub(crate) fn prompt_from_reader<R: Read>(
    args: &Args,
    command: &str,
    reader: &mut R,
) -> Result<String> {
    let positional = args.rest_joined(1).filter(|text| !text.trim().is_empty());
    if !args.has("stdin") {
        return positional.ok_or_else(|| anyhow!("muse {command} needs a prompt"));
    }
    if positional.is_some() {
        bail!("use either a prompt argument or --stdin, not both");
    }
    let mut buffer = String::new();
    reader.read_to_string(&mut buffer)?;
    let text = buffer.trim_end_matches(['\r', '\n']).to_string();
    if text.trim().is_empty() {
        bail!("muse {command} needs a prompt");
    }
    Ok(text)
}

pub fn render(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

pub fn ellipsis(text: &str, width: usize) -> String {
    let flattened: String = text
        .chars()
        .map(|ch| if ch == '\n' || ch == '\r' { ' ' } else { ch })
        .collect();
    let trimmed = flattened.trim();
    let count = trimmed.chars().count();
    if count <= width {
        return trimmed.to_string();
    }
    let head: String = trimmed.chars().take(width.saturating_sub(1)).collect();
    format!("{head}…")
}
