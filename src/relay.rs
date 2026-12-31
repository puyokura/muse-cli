use crate::wire::Header;
use anyhow::{anyhow, bail, Result};

pub const HEADER_MUSE_SESSION: &str = "museSessionId";
pub const HEADER_DSH_SESSION: &str = "dshSessionId";
pub const HEADER_DSH_MODEL: &str = "dshModel";

pub const ENV_DSH_SESSION: &str = "DSH_SESSION_ID";
pub const ENV_DSH_MODEL: &str = "DSH_MODEL";

const MAX_ID_LEN: usize = 256;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RelayHeaders {
    pub muse_session_id: Option<String>,
    pub dsh_session_id: Option<String>,
    pub dsh_model: Option<String>,
}

impl RelayHeaders {
    pub fn to_headers(&self) -> Result<Vec<Header>> {
        let mut headers = Vec::new();
        for (name, value) in [
            (HEADER_MUSE_SESSION, &self.muse_session_id),
            (HEADER_DSH_SESSION, &self.dsh_session_id),
            (HEADER_DSH_MODEL, &self.dsh_model),
        ] {
            let Some(value) = value else { continue };
            validate_id(name, value)?;
            headers.push(Header::new(name, value));
        }

        Ok(headers)
    }
}

pub const RELAY_BLOCK_OPEN: &str = "[muse-relay]";

pub fn is_uuid(value: &str) -> bool {
    if value.len() != 36 {
        return false;
    }
    let bytes = value.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        match index {
            8 | 13 | 18 | 23 => {
                if *byte != b'-' {
                    return false;
                }
            }
            _ => {
                if !byte.is_ascii_hexdigit() || byte.is_ascii_uppercase() {
                    return false;
                }
            }
        }
    }
    true
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

pub fn write_audit(state_path: &std::path::Path, entry: &serde_json::Value) {
    let path = state_path.with_file_name("relay-audit.jsonl");
    let line = match serde_json::to_string(entry) {
        Ok(line) => line,
        Err(_) => return,
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    use std::io::Write;
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(file, "{line}");
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BodyBlock {
    start: usize,
    end: usize,
    muse_session_id: Option<String>,
    dsh_session_id: Option<String>,
    dsh_model: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayEnvelope {
    pub muse_session_id: String,
    pub dsh_session_id: String,
    pub dsh_model: String,

    pub body: String,

    pub stripped_blocks: usize,
}

impl RelayEnvelope {
    pub fn resolve(
        muse_session_id: Option<&str>,
        dsh_session_id: Option<&str>,
        dsh_model: Option<&str>,
        body: &str,
    ) -> Result<Self> {
        let env_session = std::env::var(ENV_DSH_SESSION).ok();
        let env_model = std::env::var(ENV_DSH_MODEL).ok();
        Self::resolve_with_env(
            muse_session_id,
            dsh_session_id,
            dsh_model,
            body,
            env_session.as_deref(),
            env_model.as_deref(),
        )
    }

    pub fn resolve_with_env(
        muse_session_id: Option<&str>,
        dsh_session_id: Option<&str>,
        dsh_model: Option<&str>,
        body: &str,
        env_dsh_session: Option<&str>,
        env_dsh_model: Option<&str>,
    ) -> Result<Self> {
        let muse_session_id = muse_session_id.map(str::trim).unwrap_or_default();
        if muse_session_id.is_empty() {
            bail!("museSessionId is required: a relay turn names the Muse conversation it goes to");
        }
        if !is_uuid(muse_session_id) {
            bail!("museSessionId must be a lower-case UUID; got `{muse_session_id}`");
        }

        let dsh_session_id = resolve_attributed(
            "dshSessionId",
            dsh_session_id,
            env_dsh_session,
            ENV_DSH_SESSION,
        )?;
        let dsh_model = resolve_attributed("dshModel", dsh_model, env_dsh_model, ENV_DSH_MODEL)?;

        let (clean_body, stripped_blocks) =
            strip_duplicate_blocks(body, muse_session_id, &dsh_session_id, &dsh_model)?;

        let header = render_block(muse_session_id, &dsh_session_id, &dsh_model);
        let body = if clean_body.trim().is_empty() {
            header
        } else {
            format!("{header}\n\n{clean_body}")
        };

        Ok(Self {
            muse_session_id: muse_session_id.to_string(),
            dsh_session_id,
            dsh_model,
            body,
            stripped_blocks,
        })
    }

    pub fn to_headers(&self) -> Result<Vec<Header>> {
        RelayHeaders {
            muse_session_id: Some(self.muse_session_id.clone()),
            dsh_session_id: Some(self.dsh_session_id.clone()),
            dsh_model: Some(self.dsh_model.clone()),
        }
        .to_headers()
    }

    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "museSessionId": self.muse_session_id,
            "dshSessionId": self.dsh_session_id,
            "dshModel": self.dsh_model,
            "stripped_blocks": self.stripped_blocks,
        })
    }
}

pub fn render_block(muse_session_id: &str, dsh_session_id: &str, dsh_model: &str) -> String {
    format!(
        "{RELAY_BLOCK_OPEN}\n  {HEADER_MUSE_SESSION}: {muse_session_id}\n  \
         {HEADER_DSH_SESSION}: {dsh_session_id}\n  {HEADER_DSH_MODEL}: {dsh_model}"
    )
}

fn resolve_attributed(
    name: &str,
    argument: Option<&str>,
    env: Option<&str>,
    env_name: &str,
) -> Result<String> {
    let from_env = env
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let from_arg = argument
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);

    let value = match (from_arg, from_env) {
        (Some(arg), Some(env)) => {
            if arg != env {
                bail!(
                    "{name} `{arg}` does not match the sending value `{env}`; \
                     refusing to attribute the message to something else"
                );
            }
            arg
        }
        (Some(arg), None) => arg,
        (None, Some(env)) => env,
        (None, None) => bail!(
            "{name} is unknown: pass it explicitly, or start the server with {env_name} set \
             to the value that is sending"
        ),
    };
    validate_id(name, &value)?;
    Ok(value)
}

pub fn find_blocks(body: &str) -> Vec<BodyBlock> {
    let mut blocks = Vec::new();
    let mut offset = 0usize;
    let mut open: Option<BodyBlock> = None;

    for line in body.split_inclusive('\n') {
        let line_start = offset;
        offset += line.len();
        let trimmed = line.trim_end_matches(['\r', '\n']);

        if trimmed.trim() == RELAY_BLOCK_OPEN {
            if let Some(block) = open.take() {
                blocks.push(block);
            }
            open = Some(BodyBlock {
                start: line_start,
                end: offset,
                muse_session_id: None,
                dsh_session_id: None,
                dsh_model: None,
            });
            continue;
        }

        let Some(block) = open.as_mut() else { continue };
        let content = trimmed.trim();
        if content.is_empty() {
            block.end = offset;
            blocks.push(open.take().expect("block is open"));
            continue;
        }
        let Some((key, value)) = content.split_once(':') else {
            blocks.push(open.take().expect("block is open"));
            continue;
        };
        let value = value.trim().trim_matches('"').to_string();
        match key.trim() {
            HEADER_MUSE_SESSION => block.muse_session_id = Some(value),
            HEADER_DSH_SESSION => block.dsh_session_id = Some(value),
            HEADER_DSH_MODEL => block.dsh_model = Some(value),
            _ => {}
        }
        block.end = offset;
    }

    if let Some(block) = open {
        blocks.push(block);
    }
    blocks
}

fn strip_duplicate_blocks(
    body: &str,
    muse_session_id: &str,
    dsh_session_id: &str,
    dsh_model: &str,
) -> Result<(String, usize)> {
    let blocks = find_blocks(body);
    if blocks.is_empty() {
        return Ok((body.to_string(), 0));
    }

    for block in &blocks {
        for (name, found, expected) in [
            (HEADER_MUSE_SESSION, &block.muse_session_id, muse_session_id),
            (HEADER_DSH_SESSION, &block.dsh_session_id, dsh_session_id),
            (HEADER_DSH_MODEL, &block.dsh_model, dsh_model),
        ] {
            match found {
                Some(value) if value == expected => {}
                Some(value) => bail!(
                    "the body carries a {RELAY_BLOCK_OPEN} block with {name} `{value}` but the \
                     server resolved `{expected}`; refusing to deliver a message whose text \
                     contradicts its header"
                ),
                None => bail!(
                    "the body carries a {RELAY_BLOCK_OPEN} block that does not state {name}; \
                     refusing to deliver it"
                ),
            }
        }
    }

    let mut clean = body.to_string();
    let mut removed = 0usize;
    for block in blocks.iter().rev() {
        clean.replace_range(block.start..block.end, "");
        removed += 1;
    }
    let trimmed_start = clean.trim_start_matches(['\r', '\n']).to_string();
    Ok((trimmed_start, removed))
}

fn validate_id(name: &str, value: &str) -> Result<()> {
    if value.is_empty() {
        bail!("{name} must not be empty");
    }
    if value.len() > MAX_ID_LEN {
        bail!("{name} is longer than {MAX_ID_LEN} characters");
    }
    if let Some(bad) = value
        .chars()
        .find(|ch| matches!(ch, '\r' | '\n' | '\0') || ch.is_control())
    {
        return Err(anyhow!(
            "{name} contains an invalid character (U+{:04X}); header values must not contain CR, LF, NUL, or other control characters",
            bad as u32
        ));
    }
    Ok(())
}
