//! Correlation headers for DSH <-> Muse relay turns.
//!
//! A relay turn is an ordinary `/chat/stream` submission with three extra
//! headers on the wire, so both sides can stitch a request to the session pair
//! and the model that produced it:
//!
//! ```text
//! museSessionId  the Muse conversation the prompt is delivered to
//! dshSessionId   the DSH session that issued it
//! dshModel       the model the sending DSH turn is running on
//! ```
//!
//! There is deliberately no request id: a per-turn id had to be minted, carried
//! on the wire, and reused as the transport's `x-request-id`, which conflated
//! two different lifetimes (the transport correlates one socket exchange, the
//! relay attributes one session pair). The model name answers the question the
//! id was standing in for, and the transport keeps its own generated id.

use crate::wire::Header;
use anyhow::{anyhow, bail, Result};

/// Header names as sent on the wire.
pub const HEADER_MUSE_SESSION: &str = "museSessionId";
pub const HEADER_DSH_SESSION: &str = "dshSessionId";
pub const HEADER_DSH_MODEL: &str = "dshModel";

/// Environment variables that can supply the two sending-side values.
pub const ENV_DSH_SESSION: &str = "DSH_SESSION_ID";
pub const ENV_DSH_MODEL: &str = "DSH_MODEL";

/// Longest accepted value. Session ids are UUIDs and model names are short;
/// anything near this limit is a mistake, not a legitimate header value. The
/// check counts bytes, and the CLI help says so in the user's terms.
const MAX_ID_LEN: usize = 256;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RelayHeaders {
    pub muse_session_id: Option<String>,
    pub dsh_session_id: Option<String>,
    pub dsh_model: Option<String>,
}

impl RelayHeaders {
    /// Validate every present id and produce the wire headers.
    ///
    /// Header values must never contain CR, LF, or NUL: the gateway frames them
    /// into protobuf, but a newline here means the caller passed unvalidated
    /// input and would split the header list. Reject rather than sanitize, so a
    /// broken correlation id is never silently delivered under a different id.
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
        // `x-request-id` is not set here. The transport generates one per
        // socket exchange, and borrowing a relay identifier for it gave the
        // same string two different lifetimes.
        Ok(headers)
    }
}

/// Opening line of the block both directions agree on.
pub const RELAY_BLOCK_OPEN: &str = "[muse-relay]";

/// Whether a string is a canonical lower-case UUID.
///
/// A relay destination has to be an id the gateway will accept, so anything
/// else (a thread name, a nickname, a typo) is refused before delivery.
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

/// Wall-clock milliseconds since the epoch, for audit entries.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// Append one audit line per delivered relay turn.
///
/// Records the three header values and the delivery outcome only. The body is not stored:
/// the audit answers "which turn went where", not "what was said", and keeping
/// full bodies would widen the audit well past its existing scope.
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

/// One `[muse-relay]` block found inside a message body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BodyBlock {
    /// Byte range of the whole block, including its closing newline.
    start: usize,
    end: usize,
    muse_session_id: Option<String>,
    dsh_session_id: Option<String>,
    dsh_model: Option<String>,
}

/// A relay turn with its three header values resolved and its body prepared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayEnvelope {
    pub muse_session_id: String,
    pub dsh_session_id: String,
    pub dsh_model: String,
    /// The message to deliver: server header block, blank line, then body.
    pub body: String,
    /// How many duplicate blocks were stripped from the caller's body.
    pub stripped_blocks: usize,
}

impl RelayEnvelope {
    /// Resolve the triple, verify it, and build the delivered body.
    ///
    /// Every rule here is a refusal rather than a repair: a message that cannot
    /// be attributed is not sent at all, because the whole point of the header
    /// is that its presence means the server vouched for it.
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

    /// The same rule with the sending-side values supplied.
    ///
    /// Tests use this so the outcome depends on their own arguments rather than
    /// on whatever `DSH_SESSION_ID` / `DSH_MODEL` the test binary happens to
    /// inherit. Reading the ambient values inside `resolve` made the suite pass
    /// or fail depending on which session ran it, which is not a property of
    /// the code under test.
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

        // The two sending-side values follow one rule, so neither can be
        // attributed to something the caller did not mean: both have to
        // resolve, and an argument disagreeing with the environment is a
        // refusal rather than a silent preference.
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

    /// The wire headers that mirror the body block.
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

/// Render the header block. Format and order match the Muse -> dsh direction
/// exactly, so one reader parses both.
pub fn render_block(muse_session_id: &str, dsh_session_id: &str, dsh_model: &str) -> String {
    format!(
        "{RELAY_BLOCK_OPEN}\n  {HEADER_MUSE_SESSION}: {muse_session_id}\n  \
         {HEADER_DSH_SESSION}: {dsh_session_id}\n  {HEADER_DSH_MODEL}: {dsh_model}"
    )
}

/// Resolve one sending-side value: the caller's argument, the environment, or
/// a refusal.
///
/// The environment value is what this server was started for. When the caller
/// also supplies one it has to agree, otherwise the header would attribute the
/// message to something that is not the sender. Taking the environment
/// parameter rather than reading it keeps the rule testable without mutating
/// process-wide state, which races against every other test in the binary.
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

/// Find every `[muse-relay]` block in a body.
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
            // A blank line ends the block; it stays inside the range.
            block.end = offset;
            blocks.push(open.take().expect("block is open"));
            continue;
        }
        let Some((key, value)) = content.split_once(':') else {
            // Anything else is body text again.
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

/// Reject a body that contradicts the server, and drop exact duplicates.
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

    // Every block agreed with the server, so they are duplicates of the header
    // the server is about to add. Remove them, right to left so the byte ranges
    // stay valid.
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

#[cfg(test)]
mod tests {
    use super::*;

    fn headers_of(relay: &RelayHeaders) -> Vec<(String, String)> {
        relay
            .to_headers()
            .expect("headers")
            .into_iter()
            .map(|header| (header.key, header.value))
            .collect()
    }

    #[test]
    fn emits_the_three_named_headers() {
        let relay = RelayHeaders {
            muse_session_id: Some("eeb1c4d1-8927-84dd-8037-9a23d2e2b2f0".into()),
            dsh_session_id: Some("ac5f1193-2a35-4be1-9b1c-485620007002".into()),
            dsh_model: Some("deepseek/v4.1-flash-eco".into()),
        };
        let headers = headers_of(&relay);
        assert!(headers.contains(&(
            "museSessionId".to_string(),
            "eeb1c4d1-8927-84dd-8037-9a23d2e2b2f0".to_string()
        )));
        assert!(headers.contains(&(
            "dshSessionId".to_string(),
            "ac5f1193-2a35-4be1-9b1c-485620007002".to_string()
        )));
        assert!(headers.contains(&(
            "dshModel".to_string(),
            "deepseek/v4.1-flash-eco".to_string()
        )));
    }

    // The transport owns `x-request-id`. Borrowing a relay identifier for it
    // gave one string two different lifetimes, and a per-turn id is no longer
    // sent at all, so this header must not appear here.
    #[test]
    fn the_transport_correlation_header_is_not_set_here() {
        let relay = RelayHeaders {
            muse_session_id: Some(MUSE_A.into()),
            dsh_session_id: Some(DSH_A.into()),
            dsh_model: Some("m".into()),
        };
        let headers = headers_of(&relay);
        assert!(
            !headers
                .iter()
                .any(|(key, _)| key.eq_ignore_ascii_case("x-request-id")),
            "relay headers must not name the transport's correlation id"
        );
    }

    #[test]
    fn no_request_id_is_emitted_anywhere() {
        let relay = RelayHeaders {
            muse_session_id: Some(MUSE_A.into()),
            dsh_session_id: Some(DSH_A.into()),
            dsh_model: Some("m".into()),
        };
        for (key, _) in headers_of(&relay) {
            assert!(
                !key.eq_ignore_ascii_case("requestId") && !key.eq_ignore_ascii_case("request_id"),
                "requestId is retired; found {key}"
            );
        }
    }

    #[test]
    fn empty_relay_sends_nothing() {
        assert!(headers_of(&RelayHeaders::default()).is_empty());
    }

    #[test]
    fn partial_relay_sends_only_what_is_set() {
        let relay = RelayHeaders {
            dsh_session_id: Some("only-dsh".into()),
            ..Default::default()
        };
        let headers = headers_of(&relay);
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].0, "dshSessionId");
    }

    #[test]
    fn rejects_header_injection() {
        for bad in ["a\r\nInjected: x", "a\nb", "a\rb", "a\0b"] {
            let relay = RelayHeaders {
                dsh_model: Some(bad.to_string()),
                ..Default::default()
            };
            assert!(relay.to_headers().is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn rejects_empty_and_overlong_ids() {
        let empty = RelayHeaders {
            muse_session_id: Some(String::new()),
            ..Default::default()
        };
        assert!(empty.to_headers().is_err());

        let long = RelayHeaders {
            dsh_model: Some("x".repeat(MAX_ID_LEN + 1)),
            ..Default::default()
        };
        assert!(long.to_headers().is_err());
    }

    #[test]
    fn accepts_multibyte_ids() {
        let relay = RelayHeaders {
            dsh_model: Some("要求-42".into()),
            ..Default::default()
        };
        assert!(relay.to_headers().is_ok());
    }

    const MODEL_A: &str = "deepseek/v4.1-flash-eco";

    fn envelope(muse: &str, dsh: &str, model: &str, body: &str) -> RelayEnvelope {
        // The env arguments are what this test claims to be, so the assertions
        // never depend on the ambient DSH_SESSION_ID / DSH_MODEL.
        RelayEnvelope::resolve_with_env(
            Some(muse),
            Some(dsh),
            Some(model),
            body,
            Some(dsh),
            Some(model),
        )
        .expect("envelope")
    }

    const MUSE_A: &str = "002486c1-6c8e-4228-a5f9-35005acf9a17";
    const DSH_A: &str = "b206576f-1f21-45af-b0e4-92166f76a2c7";

    #[test]
    fn uuid_check_accepts_only_canonical_lowercase() {
        assert!(is_uuid(MUSE_A));
        assert!(!is_uuid("MUSE-A"));
        assert!(!is_uuid("002486c1-6c8e-4228-a5f9-35005acf9a1"));
        assert!(!is_uuid("002486c1-6c8e-4228-a5f9-35005acf9a17x"));
        assert!(!is_uuid("002486c1_6c8e_4228_a5f9_35005acf9a17"));
        assert!(!is_uuid(""));
    }

    // AC-1: the delivered body starts with the server block and the caller's
    // text follows unchanged.
    #[test]
    fn body_is_header_then_the_caller_text() {
        let env = envelope(
            MUSE_A,
            DSH_A,
            MODEL_A,
            "本文です
二行目",
        );
        let expected = format!(
            "[muse-relay]\n  museSessionId: {MUSE_A}\n  dshSessionId: {DSH_A}\n  dshModel: {MODEL_A}\n\n本文です\n二行目"
        );
        assert_eq!(env.body, expected);
        assert_eq!(env.stripped_blocks, 0);
    }

    #[test]
    fn header_block_matches_the_muse_to_dsh_format() {
        let block = render_block(MUSE_A, DSH_A, MODEL_A);
        let lines: Vec<&str> = block.lines().collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0], "[muse-relay]");
        assert!(lines[1].starts_with("  museSessionId: "));
        assert!(lines[2].starts_with("  dshSessionId: "));
        assert!(
            lines[3].starts_with("  dshModel: "),
            "the third line is the model, not a request id: {}",
            lines[3]
        );
    }

    // AC-2: no destination or a malformed one is refused.
    #[test]
    fn missing_or_malformed_muse_session_is_refused() {
        let args = (Some(DSH_A), Some(MODEL_A), "x", Some(DSH_A), Some(MODEL_A));
        assert!(
            RelayEnvelope::resolve_with_env(None, args.0, args.1, args.2, args.3, args.4).is_err()
        );
        assert!(RelayEnvelope::resolve_with_env(
            Some(""),
            Some(DSH_A),
            Some(MODEL_A),
            "x",
            Some(DSH_A),
            Some(MODEL_A)
        )
        .is_err());
        assert!(RelayEnvelope::resolve_with_env(
            Some("thread-name"),
            Some(DSH_A),
            Some(MODEL_A),
            "x",
            Some(DSH_A),
            Some(MODEL_A)
        )
        .is_err());
        assert!(RelayEnvelope::resolve_with_env(
            Some("002486C1-6C8E-4228-A5F9-35005ACF9A17"),
            Some(DSH_A),
            Some(MODEL_A),
            "x",
            Some(DSH_A),
            Some(MODEL_A)
        )
        .is_err());
    }

    // AC-3: the sender is what the server was started for. These call the pure
    // resolver rather than mutating DSH_SESSION_ID / DSH_MODEL, which are
    // process-wide and would race with every other test in the binary.
    #[test]
    fn an_argument_that_disagrees_with_the_environment_is_refused() {
        for (name, env_name, env_value) in [
            ("dshSessionId", ENV_DSH_SESSION, DSH_A),
            ("dshModel", ENV_DSH_MODEL, MODEL_A),
        ] {
            let err = resolve_attributed(name, Some("other"), Some(env_value), env_name)
                .expect_err("a disagreement must be refused")
                .to_string();
            assert!(err.contains(name), "the refusal must name the field: {err}");
            assert!(
                err.contains(env_value),
                "the refusal should show what the sender is: {err}"
            );
        }
    }

    #[test]
    fn an_argument_that_matches_the_environment_is_accepted() {
        for (name, env_name, value) in [
            ("dshSessionId", ENV_DSH_SESSION, DSH_A),
            ("dshModel", ENV_DSH_MODEL, MODEL_A),
        ] {
            assert_eq!(
                resolve_attributed(name, Some(value), Some(value), env_name).expect("matches"),
                value
            );
        }
    }

    #[test]
    fn the_environment_fills_in_a_missing_argument() {
        for (name, env_name) in [
            ("dshSessionId", ENV_DSH_SESSION),
            ("dshModel", ENV_DSH_MODEL),
        ] {
            assert_eq!(
                resolve_attributed(name, None, Some(DSH_A), env_name).expect("env fills in"),
                DSH_A
            );
            // Whitespace around the value is not a mismatch.
            assert_eq!(
                resolve_attributed(name, Some(DSH_A), Some(&format!("  {DSH_A}  ")), env_name)
                    .expect("trimmed"),
                DSH_A
            );
        }
    }

    #[test]
    fn a_value_that_resolves_from_nowhere_is_refused() {
        for (name, env_name) in [
            ("dshSessionId", ENV_DSH_SESSION),
            ("dshModel", ENV_DSH_MODEL),
        ] {
            assert!(
                resolve_attributed(name, None, None, env_name).is_err(),
                "{name} absent"
            );
            assert!(
                resolve_attributed(name, None, Some("   "), env_name).is_err(),
                "{name} blank env"
            );
            assert!(
                resolve_attributed(name, Some(""), Some(""), env_name).is_err(),
                "{name} blank both"
            );
        }
    }

    #[test]
    fn a_standalone_argument_is_used_when_the_environment_is_absent() {
        for (name, env_name) in [
            ("dshSessionId", ENV_DSH_SESSION),
            ("dshModel", ENV_DSH_MODEL),
        ] {
            assert_eq!(
                resolve_attributed(name, Some(DSH_A), None, env_name).expect("argument alone"),
                DSH_A
            );
        }
    }

    // The two sending-side values share one rule, control-character checks
    // included: a model name is caller input just like a session id.
    #[test]
    fn a_model_containing_control_characters_is_refused() {
        for bad in ["a\r\nb", "a\nb", "a\0b", &"x".repeat(MAX_ID_LEN + 1)] {
            assert!(
                resolve_attributed("dshModel", Some(bad), None, ENV_DSH_MODEL).is_err(),
                "should reject {bad:?}"
            );
        }
    }

    #[test]
    fn a_provider_qualified_model_name_is_accepted() {
        assert_eq!(
            resolve_attributed(
                "dshModel",
                Some("deepseek/v4.1-flash-eco"),
                None,
                ENV_DSH_MODEL
            )
            .expect("provider/model"),
            "deepseek/v4.1-flash-eco"
        );
        assert_eq!(
            resolve_attributed("dshModel", Some("v4.1-flash-eco"), None, ENV_DSH_MODEL)
                .expect("bare model"),
            "v4.1-flash-eco"
        );
    }

    // AC-4: a body block that contradicts the server stops the send.
    #[test]
    fn a_contradicting_body_block_is_refused() {
        let body = "[muse-relay]\n  museSessionId: 11111111-1111-4111-8111-111111111111\n  \
                    dshSessionId: b206576f-1f21-45af-b0e4-92166f76a2c7\n  dshModel: deepseek/v4.1-flash-eco\n\n本文";
        let outcome = RelayEnvelope::resolve_with_env(
            Some(MUSE_A),
            Some(DSH_A),
            Some(MODEL_A),
            body,
            Some(DSH_A),
            Some(MODEL_A),
        );
        assert!(
            outcome.is_err(),
            "contradicting block must not be delivered"
        );
    }

    // A block written before the format changed carries `requestId` and no
    // `dshModel`. Unknown keys are skipped, so this is not a parse failure but
    // a missing field: it is refused, because a block the server cannot
    // corroborate must not be delivered. Pinned so the "accept legacy blocks"
    // idea cannot be introduced silently.
    #[test]
    fn a_legacy_block_carrying_request_id_is_refused() {
        let body = "[muse-relay]\n  museSessionId: 002486c1-6c8e-4228-a5f9-35005acf9a17\n  \
                    dshSessionId: b206576f-1f21-45af-b0e4-92166f76a2c7\n  \
                    requestId: old-id\n\n本文";
        let outcome = RelayEnvelope::resolve_with_env(
            Some(MUSE_A),
            Some(DSH_A),
            Some(MODEL_A),
            body,
            Some(DSH_A),
            Some(MODEL_A),
        );
        let err = match outcome {
            Ok(envelope) => panic!("a legacy block must not be delivered: {envelope:?}"),
            Err(err) => err.to_string(),
        };
        assert!(
            err.contains("does not state dshModel"),
            "the refusal must name the missing field: {err}"
        );
    }

    #[test]
    fn an_incomplete_body_block_is_refused() {
        let body = "[muse-relay]\n  dshModel: deepseek/v4.1-flash-eco\n\n本文";
        assert!(RelayEnvelope::resolve_with_env(
            Some(MUSE_A),
            Some(DSH_A),
            Some(MODEL_A),
            body,
            Some(DSH_A),
            Some(MODEL_A),
        )
        .is_err());
    }

    // A duplicate of the server's own block is redundant, not contradictory.
    #[test]
    fn identical_body_blocks_are_stripped() {
        let body = "[muse-relay]\n  museSessionId: 002486c1-6c8e-4228-a5f9-35005acf9a17\n  \
                    dshSessionId: b206576f-1f21-45af-b0e4-92166f76a2c7\n  dshModel: deepseek/v4.1-flash-eco\n\n本文";
        let env = envelope(MUSE_A, DSH_A, MODEL_A, body);
        assert_eq!(env.stripped_blocks, 1);
        assert!(env.body.ends_with("\n\n本文"));
        // Exactly one block survives: the server's.
        assert_eq!(env.body.matches("[muse-relay]").count(), 1);
    }

    #[test]
    fn two_identical_blocks_are_both_stripped() {
        let one = "[muse-relay]\n  museSessionId: 002486c1-6c8e-4228-a5f9-35005acf9a17\n  \
                   dshSessionId: b206576f-1f21-45af-b0e4-92166f76a2c7\n  dshModel: deepseek/v4.1-flash-eco\n\n";
        let body = format!("{one}{one}本文");
        let env = envelope(MUSE_A, DSH_A, MODEL_A, &body);
        assert_eq!(env.stripped_blocks, 2);
        assert_eq!(env.body.matches("[muse-relay]").count(), 1);
    }

    // The model is attributed, never invented: there is no equivalent of the
    // old generated `dsh-<uuid>` id, because a made-up model name would be a
    // false statement about what produced the turn.
    #[test]
    fn the_model_is_kept_verbatim() {
        let env = envelope(MUSE_A, DSH_A, "deepseek/v4.1-flash-eco", "x");
        assert_eq!(env.dsh_model, "deepseek/v4.1-flash-eco");
    }

    #[test]
    fn a_missing_model_is_refused_rather_than_generated() {
        let outcome = RelayEnvelope::resolve_with_env(
            Some(MUSE_A),
            Some(DSH_A),
            None,
            "x",
            Some(DSH_A),
            None,
        );
        let err = match outcome {
            Ok(envelope) => panic!("a missing dshModel must be refused: {envelope:?}"),
            Err(err) => err.to_string(),
        };
        assert!(err.contains("dshModel"), "{err}");
        assert!(
            err.contains(ENV_DSH_MODEL),
            "the error must name the variable to set: {err}"
        );
    }

    // Blank means "not supplied", the same as for dshSessionId, so the
    // environment still fills it in. The refusal only applies when neither
    // source has a value, which is covered by the missing-model test.
    #[test]
    fn a_blank_model_argument_defers_to_the_environment() {
        for blank in [Some(""), Some("   ")] {
            let env = RelayEnvelope::resolve_with_env(
                Some(MUSE_A),
                Some(DSH_A),
                blank,
                "x",
                Some(DSH_A),
                Some(MODEL_A),
            )
            .expect("the environment supplies the model");
            assert_eq!(env.dsh_model, MODEL_A);
        }
        // With no environment value either, a blank argument is a refusal.
        for blank in [Some(""), Some("   ")] {
            assert!(RelayEnvelope::resolve_with_env(
                Some(MUSE_A),
                Some(DSH_A),
                blank,
                "x",
                Some(DSH_A),
                None,
            )
            .is_err());
        }
    }

    #[test]
    fn headers_mirror_the_body_block() {
        let env = envelope(MUSE_A, DSH_A, MODEL_A, "x");
        let headers: Vec<(String, String)> = env
            .to_headers()
            .expect("headers")
            .into_iter()
            .map(|header| (header.key, header.value))
            .collect();
        assert!(headers.contains(&("museSessionId".to_string(), MUSE_A.to_string())));
        assert!(headers.contains(&("dshSessionId".to_string(), DSH_A.to_string())));
        assert!(headers.contains(&("dshModel".to_string(), MODEL_A.to_string())));
    }

    #[test]
    fn an_empty_body_still_carries_the_block() {
        let env = envelope(MUSE_A, DSH_A, MODEL_A, "   ");
        assert!(env.body.starts_with("[muse-relay]"));
        assert!(
            !env.body.contains("\n\n"),
            "no trailing blank line for an empty body"
        );
    }

    #[test]
    fn block_discovery_ignores_plain_text() {
        assert!(find_blocks("本文だけ").is_empty(), "no marker, no block");
        assert!(
            find_blocks("[muse-relay] はこのメッセージの形式名").is_empty(),
            "a marker on a line with other text is prose, not a block header"
        );
        // The marker alone does start a block; it simply has no fields, which
        // the duplicate check then refuses.
        let blocks = find_blocks("  [muse-relay]  ");
        assert_eq!(blocks.len(), 1, "a lone marker opens a block");
        assert!(blocks[0].muse_session_id.is_none(), "with no fields");
    }

    #[test]
    fn envelope_json_echoes_the_three_wire_names() {
        let env = envelope(MUSE_A, DSH_A, MODEL_A, "x");
        let json = env.to_json();
        assert_eq!(json["museSessionId"], MUSE_A);
        assert_eq!(json["dshSessionId"], DSH_A);
        assert_eq!(json["dshModel"], MODEL_A);
        assert_eq!(json["stripped_blocks"], 0);
        assert!(
            json.get("requestId").is_none(),
            "requestId is retired; found it in {json}"
        );
    }
}
